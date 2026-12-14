//! Durable, version-bound membership for explicit copy and offline operations.
//! The existing nodes/uploads tables remain authoritative for writes.
use crate::{db, engine::Engine, model::*, traffic::Lane};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::atomic::Ordering, time::Duration};

fn receipt(c: &Connection, id: &str) -> Result<Option<Value>> {
    let saved: Option<String> = c
        .query_row(
            "SELECT result FROM transfer_receipts WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(saved.map(|s| serde_json::from_str(&s)).transpose()?)
}
fn remember(c: &Connection, id: &str, result: &Value) -> Result<()> {
    c.execute(
        "INSERT INTO transfer_receipts VALUES(?,?)",
        params![id, result.to_string()],
    )?;
    // Only retain a bounded deduplication window. No paths or activity history.
    c.execute("DELETE FROM transfer_receipts WHERE rowid IN (SELECT rowid FROM transfer_receipts ORDER BY rowid DESC LIMIT -1 OFFSET 256)",[])?;
    Ok(())
}
pub(super) fn operation(args: &Value) -> Result<&str> {
    let id = args["operation"]
        .as_str()
        .context("operation id required")?;
    ensure!(!id.is_empty() && id.len() <= 128, "invalid operation id");
    Ok(id)
}

impl Engine {
    pub(crate) fn transfer_result(&self, id: &str) -> Result<Value> {
        Ok(receipt(&self.db.lock(), id)?.unwrap_or(Value::Null))
    }
    pub(crate) fn attach_batch(&self, method: &str, args: &Value) -> Result<Value> {
        let op = operation(args)?;
        let config = self.config();
        ensure!(args["pool"] == config.pool, "pool changed");
        let pin = method == "pin.enqueue";
        let registered = args["batch"].as_str().filter(|_| !pin);
        let batch = registered.unwrap_or(op);
        ensure!(
            pin || registered.is_some() || config.demo,
            "copy registration required"
        );
        let kind = if pin { "pin" } else { "upload" };
        let paths = args["paths"].as_array().context("expected paths")?;
        ensure!(!paths.is_empty(), "empty selection");
        let mut files = BTreeMap::new();
        let mut title = String::new();
        let mut skipped = 0;
        {
            let c = self.db.lock();
            if let Some(done) = receipt(&c, op)? {
                return Ok(done);
            }
            if let Some(id) = registered {
                title = self.copies.title(id)?;
            }
            for path in paths {
                let key = config.path(path.as_str().context("invalid path")?)?;
                let Some(n) = db::lookup(&c, &key)? else {
                    if pin {
                        return Err(db::missing());
                    }
                    skipped += 1;
                    continue;
                };
                if title.is_empty() {
                    title = n.name().to_owned();
                }
                if n.dir {
                    // Only explicit destinations of a copy are attached. Don't sweep
                    // unrelated existing files in a merged destination directory.
                    if pin {
                        for child in db::descendants(&c, &n.path)? {
                            files.insert(child.id.clone(), child);
                        }
                    }
                }
                files.insert(n.id.clone(), n);
            }
        }
        if pin {
            let mut need = 0u64;
            for n in files
                .values()
                .filter(|n| !n.dir && !n.virtual_doc() && n.state == "clean")
            {
                need = need.saturating_add(n.size.saturating_sub(self.cache_bytes(n)?));
            }
            self.space(need)?;
        }
        let mut accepted = 0;
        let created = now();
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        if let Some(done) = receipt(&tx, op)? {
            return Ok(done);
        }
        for (id, original) in &files {
            let Some(mut n) = db::get(&tx, id)? else {
                skipped += 1;
                continue;
            };
            if n.deleted
                || n.generation != original.generation
                || n.version != original.version
                || n.virtual_doc()
            {
                skipped += 1;
                continue;
            }
            if pin {
                if !n.pinned {
                    n.pinned = true;
                    db::save(&tx, &n)?;
                }
                if n.dir || n.state != "clean" {
                    continue;
                }
            } else if n.dir
                || registered.is_some_and(|b| !self.copies.confirm(b, &n))
                || args["targets"]
                    .get(&n.path)
                    .is_some_and(|t| t["id"] != n.id || t["generation"] != n.generation)
            {
                skipped += 1;
                continue;
            }
            let done = if pin {
                let cached: u64 = tx.query_row(
                    "SELECT COALESCE(sum(bytes),0) FROM blocks WHERE node=? AND version=?",
                    params![id, n.version],
                    |r| r.get::<_, i64>(0).map(|v| v as u64),
                )?;
                cached >= n.size
            } else {
                n.state == "clean"
            };
            let state = if done { "done" } else { "queued" };
            let count=tx.execute("INSERT INTO transfer_members(batch,title,node,kind,generation,version,state,created)
                VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(node,kind) DO UPDATE SET
                state='queued',error='' WHERE transfer_members.state='failed' AND excluded.kind='pin'",
                params![batch,title,id,kind,n.generation as i64,n.version,state,created])?;
            accepted += count;
            skipped += 1 - count;
        }
        let result = json!({"batch":batch,"accepted":accepted,"skipped":skipped});
        remember(&tx, op, &result)?;
        tx.commit()?;
        drop(c);
        self.pin_wake.notify_all();
        self.events.publish("transfer.batch", result.clone());
        Ok(result)
    }
    pub fn prune_batches(&self) -> Result<()> {
        self.db.lock().execute(
            "DELETE FROM transfer_members WHERE batch IN (
            SELECT batch FROM transfer_members WHERE batch NOT IN (SELECT value FROM json_each(?)) GROUP BY batch HAVING sum(state!='done')=0
        )",
            [serde_json::to_string(&self.copies.open_batches())?],
        )?;
        Ok(())
    }
    pub fn pin_worker(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.pin_next() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => eprintln!("offline batch: {e:#}"),
            }
            self.pin_wake
                .wait_for(&mut self.db.lock(), Duration::from_millis(750));
        }
    }
    pub(crate) fn pin_next(&self) -> Result<bool> {
        if !self.online() {
            return Ok(false);
        }
        let (batch, n) = {
            let db = self.db.lock();
            let pending: Option<(String, String)> = db
                .query_row(
                    "SELECT batch,node FROM transfer_members
                WHERE kind='pin' AND state='queued' ORDER BY created,rowid LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((batch, id)) = pending else {
                return Ok(false);
            };
            let n = db::node(&db, &id)?;
            db.execute(
                "UPDATE transfer_members SET state='running' WHERE kind='pin' AND node=?",
                [&id],
            )?;
            (batch, n)
        };
        let result = self.traffic.run(Lane::Manual, &n, || -> Result<bool> {
            for part in 0..n.size.div_ceil(BLOCK) {
                if !self.online() || self.stop.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                let _store = self.storage.read();
                let current = self.get(&n.id)?;
                if !current.pinned
                    || current.deleted
                    || current.version != n.version
                    || current.state != "clean"
                {
                    return Ok(true);
                }
                self.block(&n, part, 0, &mut [])?;
            }
            Ok(true)
        });
        let (state, error) = match result {
            Ok(true) => ("done", String::new()),
            Ok(false) => ("queued", String::new()),
            Err(_) if !self.online() || self.stop.load(Ordering::Relaxed) => {
                ("queued", String::new())
            }
            Err(e) => ("failed", format!("{e:#}")),
        };
        let changed = self.db.lock().execute(
            "UPDATE transfer_members SET state=?,error=? WHERE
            node=? AND kind='pin' AND version=? AND batch=? AND state='running'",
            params![state, error, n.id, n.version, batch],
        )?;
        if changed != 0 {
            self.notify(&n.path);
        }
        Ok(true)
    }
    pub(crate) fn retry_items(&self, args: &Value) -> Result<Value> {
        let op = operation(args)?;
        ensure!(args["pool"] == self.config().pool, "pool changed");
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        if let Some(done) = receipt(&tx, op)? {
            return Ok(done);
        }
        let mut accepted = 0;
        let mut skipped = 0;
        let mut ids = vec![];
        if let Some(items) = args["items"].as_array() {
            for item in items {
                ids.push((
                    item["id"].as_str().context("missing task id")?.to_owned(),
                    item["generation"].as_u64().context("missing generation")?,
                    item["kind"] == "pin",
                    item["batch"].as_str().unwrap_or_default().to_string(),
                ));
            }
        } else {
            let batch = args["batch"].as_str().context("select a batch or task")?;
            ensure!(!batch.is_empty(), "empty batch id");
            let mut st=tx.prepare("SELECT m.node,m.generation,m.kind FROM transfer_members m JOIN nodes n ON n.id=m.node
                WHERE m.batch=? AND ((m.kind='pin' AND m.state='failed') OR (m.kind='upload' AND n.state IN ('retry','blocked')))")?;
            let mut rows = st.query([batch])?;
            while let Some(row) = rows.next()? {
                ids.push((
                    row.get(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, String>(2)? == "pin",
                    batch.to_owned(),
                ));
            }
        }
        for (id, generation, pin, batch) in ids {
            if pin {
                let count=tx.execute("UPDATE transfer_members SET state='queued',error='' WHERE node=? AND generation=? AND kind='pin' AND batch=? AND state='failed'",params![id,generation as i64,batch])?;
                accepted += count;
                skipped += 1 - count;
            } else if let Some(n) = db::get(&tx, &id)?
                && n.generation == generation
                && matches!(n.state.as_str(), "retry" | "blocked")
            {
                Self::retry_on(&tx, &id)?;
                accepted += 1;
            } else {
                skipped += 1;
            }
        }
        let result = json!({"accepted":accepted,"skipped":skipped});
        remember(&tx, op, &result)?;
        tx.commit()?;
        self.pin_wake.notify_all();
        self.events.publish("transfer.retry", result.clone());
        Ok(result)
    }
}
