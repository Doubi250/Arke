//! Mark only the instances that have actually been displayed. A retry that
//! fails again is the same incident until success or a different generation.
use super::{arg, page};
use crate::{db, engine::Engine, model::*};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashSet;

struct Incident {
    key: String,
    subject: String,
    kind: &'static str,
    state: String,
    detail: Value,
    seen: bool,
}
impl Engine {
    fn incidents(&self, c: &Connection, details: bool) -> Result<Vec<Incident>> {
        let cfg = self.config();
        let mut out = vec![];
        let mut add = |kind: &'static str,
                       subject: String,
                       generation: &str,
                       state: String,
                       detail: Value| {
            let key = stable(&format!("{}:{kind}:{subject}:{generation}", cfg.pool));
            out.push(Incident {
                subject,
                kind,
                state,
                detail,
                key,
                seen: false,
            });
        };
        let mount = self.mount_error();
        if !mount.is_empty() {
            add(
                "mount",
                cfg.pool.clone(),
                &mount,
                "error".into(),
                json!({"message":mount}),
            );
        } else {
            c.execute(
                "DELETE FROM transfer_seen WHERE kind='mount' AND subject=?",
                [&cfg.pool],
            )?;
        }
        for a in db::accounts(c)? {
            if matches!(a.mode(), "offline" | "auth" | "limited" | "full" | "low") {
                add(
                    "account",
                    a.alias.clone(),
                    a.mode(),
                    a.mode().to_string(),
                    json!({"account":a.alias,"message":a.message}),
                );
            }
        }
        let mut query=c.prepare_cached("SELECT id, state, json_extract(data,'$.generation'), '', data, '' FROM nodes
             WHERE state IN ('retry','blocked','conflict')
             UNION ALL SELECT n.id, m.state, m.generation, m.batch, n.data, m.error FROM transfer_members m
             JOIN nodes n ON n.id=m.node WHERE m.kind='pin' AND m.state='failed' ORDER BY 1")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let subject = row.get(0)?;
            let state: String = row.get(1)?;
            let generation: i64 = row.get(2)?;
            let batch: String = row.get(3)?;
            let kind = if batch.is_empty() { "upload" } else { "pin" };
            let detail = if details {
                let n: Node = serde_json::from_str(&row.get::<_, String>(4)?)?;
                let message = if kind == "pin" {
                    row.get(5)?
                } else {
                    n.message
                };
                json!({"path":cfg.windows_path(&n.path),"message":message,"generation":generation,"batch":batch,"account":n.account})
            } else {
                Value::Null
            };
            add(
                kind,
                subject,
                &format!("{generation}:{batch}:{}", state == "conflict"),
                state,
                detail,
            );
        }
        if !out.is_empty() {
            let mut query = c.prepare_cached("SELECT id FROM transfer_seen")?;
            let seen = query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?;
            for problem in &mut out {
                problem.seen = seen.contains(&problem.key);
            }
        }
        Ok(out)
    }
    pub(crate) fn transfer_summary(&self) -> Result<Value> {
        // Take the cursor first. A concurrent update is then either in this
        // snapshot or replayed by events.wait, including progress-only changes.
        let (epoch, cursor) = self.events.cursor();
        let mut data = self.traffic.summary();
        let c = self.db.lock();
        let issues = self.incidents(&c, false)?;
        let writes:i64=c.query_row("SELECT count(*) FROM nodes INDEXED BY outstanding WHERE state NOT IN ('clean','trashed','removed','replaced')",[],|r|r.get(0))?;
        let pins: i64 = c.query_row(
            "SELECT count(*) FROM transfer_members WHERE kind='pin' AND state!='done'",
            [],
            |r| r.get(0),
        )?;
        let refill:i64=c.query_row("SELECT count(*) FROM nodes n INDEXED BY pins WHERE n.pinned=1 AND n.dir=0 AND n.deleted=0 AND n.state='clean'
            AND NOT EXISTS(SELECT 1 FROM transfer_members WHERE node=n.id AND kind='pin')
            AND json_extract(n.data,'$.mime') NOT LIKE 'application/vnd.google-apps.%'
            AND n.size>(SELECT coalesce(sum(bytes),0) FROM blocks WHERE node=n.id AND version=json_extract(n.data,'$.version'))",[],|r|r.get(0))?;
        let conflicts = issues.iter().filter(|i| i.state == "conflict").count();
        data["bindings"] = json!(crate::bindings::summaries(self, &c)?);
        data["epoch"] = json!(epoch);
        data["cursor"] = json!(cursor);
        data["pool"] = json!(self.config().pool);
        data["online"] = json!(self.online());
        data["pending"] = json!(writes + pins + refill);
        data["writes"] = json!(writes);
        data["pins"] = json!(pins);
        data["refill"] = json!(refill);
        data["issues"] = json!(issues.len());
        data["unseen"] = json!(issues.iter().filter(|i| !i.seen).count());
        data["conflicts"] = json!(conflicts);
        data["failed"] = json!(
            issues
                .iter()
                .filter(|i| matches!(i.state.as_str(), "retry" | "blocked" | "failed"))
                .count()
        );
        Ok(data)
    }
    pub(crate) fn transfer_issues(&self, args: &Value) -> Result<Value> {
        let mut items = self.incidents(&self.db.lock(), true)?;
        if arg(args, "status") == "unseen" {
            items.retain(|i| !i.seen);
        }
        items.sort_by_key(|i| i.seen);
        Ok(page(
            args,
            items.len(),
            items.iter().map(|i| i.key.as_str()),
            |index| {
                let item = &items[index];
                let mut detail = item.detail.clone();
                detail["issue"] = json!(item.key);
                detail["id"] = json!(item.subject);
                detail["kind"] = json!(item.kind);
                detail["state"] = json!(item.state);
                detail["seen"] = json!(item.seen);
                detail
            },
        ))
    }
    pub(crate) fn seen_issues(&self, args: &Value) -> Result<Value> {
        ensure!(args["pool"] == self.config().pool, "pool changed");
        let requested = args["issues"]
            .as_array()
            .context("missing issue ids")?
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>();
        let db = self.db.lock();
        let tx = db.unchecked_transaction()?;
        let mut changed = 0;
        for item in self.incidents(&tx, false)? {
            if requested.contains(item.key.as_str()) && !item.seen {
                changed += tx.execute(
                    "INSERT OR IGNORE INTO transfer_seen VALUES(?,?,?)",
                    params![item.key, item.subject, item.kind],
                )?;
            }
        }
        tx.commit()?;
        Ok(json!({"seen":changed}))
    }
}
