//! User-facing account aliases are never keys for credentials, files or queues.
use crate::{api::identity, db, engine::Engine, model::*};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

pub fn preference(c: &Connection, folder: &Node, mode: &str) -> Result<String> {
    use rusqlite::OptionalExtension;
    let explicit: Option<String> = c
        .prepare_cached("SELECT account FROM folder_preferences WHERE node=?")?
        .query_row([&folder.id], |r| r.get(0))
        .optional()?;
    Ok(explicit.unwrap_or_else(|| {
        if mode == "primary" {
            folder.account.clone()
        } else {
            String::new()
        }
    }))
}

fn select_primary(c: &Connection, alias: &str) -> Result<()> {
    for mut a in db::accounts(c)? {
        let on = a.alias == alias;
        if on != a.primary {
            a.primary = on;
            db::put_account(c, &a)?;
        }
    }
    Ok(())
}
fn files(c: &Connection, alias: &str) -> Result<Vec<Node>> {
    db::many(
        c,
        "SELECT data FROM nodes WHERE deleted=0 AND dir=0 AND account=? AND key NOT GLOB '/@accounts/*' ORDER BY size DESC,id",
        [alias],
    )
}
fn plan(c: &Connection, alias: &str) -> Result<Value> {
    let a = db::account(c, alias)?;
    let files = files(c, &a.alias)?;
    let mut state = format!("{}:{}", a.sub, a.primary);
    let mut bytes = 0u64;
    let mut unsupported = 0;
    for n in &files {
        use std::fmt::Write;
        write!(state, "/{}/{}/{}", n.id, n.version, n.generation)?;
        bytes = bytes.saturating_add(n.size);
        if n.virtual_doc() || n.readonly {
            unsupported += 1
        }
    }
    let pending:i64=c.query_row("SELECT count(*) FROM nodes n WHERE (n.account=?1 OR n.id IN (SELECT node FROM bindings WHERE account=?1 UNION SELECT node FROM uploads WHERE account=?1))
        AND (n.state NOT IN ('clean','removed','trashed','replaced') OR n.state='trashed' AND n.remote='')",[&a.alias],|r|r.get(0))?;
    let mut folders = 0;
    for n in db::many::<Node>(
        c,
        "SELECT data FROM nodes WHERE deleted=0 AND dir=1 AND id IN (SELECT node FROM bindings WHERE account=?) ORDER BY id",
        [&a.alias],
    )? {
        state.push_str(&n.id);
        if n.id != ROOT {
            folders += 1
        }
    }
    let mut applications = vec![];
    let mut q=c.prepare("SELECT r.id,r.mode,json_extract(n.data,'$.path') FROM app_roots r JOIN nodes n ON n.id=r.node ORDER BY r.id")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(2)?;
        let count = files.iter().filter(|n| under(&n.path, &path)).count();
        let id: String = row.get(0)?;
        state.push_str(&id);
        applications
            .push(json!({"id":id,"mode":row.get::<_,String>(1)?,"cloud":path,"files":count}));
    }
    Ok(
        json!({"id":stable(&state),"alias":a.alias,"display_alias":a.label(),"bytes":bytes,"files":files.len(),"folders":folders,"pending":pending,"unsupported":unsupported,"primary":a.primary,"applications":applications}),
    )
}
impl Engine {
    pub(crate) fn edit_member(&self, alias: &str, method: &str, args: &Value) -> Result<Value> {
        let _serial = self.registration.lock();
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut a = db::account(&tx, alias)?;
        match method {
            "account.rename" => {
                let label = args["display_alias"]
                    .as_str()
                    .context("missing display alias")?
                    .trim();
                ensure!(
                    valid(label) && label.encode_utf16().count() <= 32,
                    "invalid display alias"
                );
                ensure!(
                    !db::accounts(&tx)?
                        .iter()
                        .any(|b| a.alias != b.alias && lower(b.label()) == lower(label)),
                    "alias already taken"
                );
                a.display_alias = label.into();
                db::put_account(&tx, &a)?;
            }
            "account.setPrimary" => {
                ensure!(a.policy.is_empty(), "choose a writable primary member");
                select_primary(&tx, &a.alias)?;
                a.primary = true;
            }
            "account.reserve" => {
                a.reserve_bytes = None;
                a.reserve_percent = None;
                match args["unit"].as_str() {
                    Some("auto") => {}
                    Some("percent") => {
                        let value = args["value"]
                            .as_u64()
                            .filter(|n| *n <= 100)
                            .context("reserve must be 0..100 percent")?;
                        a.reserve_percent = Some(value as u8);
                    }
                    Some("gib") => {
                        let bytes = args["value"]
                            .as_u64()
                            .and_then(|n| n.checked_mul(GIB))
                            .filter(|n| *n <= a.capacity)
                            .context("reserve exceeds capacity")?;
                        a.reserve_bytes = Some(bytes);
                    }
                    _ => anyhow::bail!("choose auto, gib or percent"),
                }
                if matches!(a.status.as_str(), "ready" | "low" | "full") {
                    a.status = if a.available() == 0 {
                        "full"
                    } else if a.available() < a.capacity / 20 {
                        "low"
                    } else {
                        "ready"
                    }
                    .into();
                }
                db::put_account(&tx, &a)?;
            }
            _ => anyhow::bail!("unknown account operation"),
        }
        tx.commit()?;
        self.save_members(&c)?;
        self.events.publish("account", identity(&a));
        Ok(identity(&a))
    }
    pub(crate) fn remove_plan(&self, alias: &str) -> Result<Value> {
        plan(&self.db.lock(), alias)
    }

    pub(crate) fn remove_member(
        &self,
        alias: &str,
        args: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let _serial = self.registration.lock();
        let a = db::account(&self.db.lock(), alias)?;
        ensure!(
            self.synchronizing.lock().insert(a.alias.clone()),
            "wait for account refresh"
        );
        let result = self.remove_inner(&a, args, cancel);
        self.synchronizing.lock().remove(&a.alias);
        result
    }
    fn remove_inner(&self, a: &Account, args: &Value, cancel: &AtomicBool) -> Result<Value> {
        let alias = a.alias.as_str();
        let copy = match args["mode"].as_str() {
            Some("detach") => false,
            Some("copy") => true,
            _ => anyhow::bail!("choose copy or detach"),
        };
        let preview = self.remove_plan(alias)?;
        ensure!(
            preview["applications"] == json!([]) || args["applications"] == preview["applications"],
            "review affected application folders and version archives first"
        );
        ensure!(
            args["id"] == preview["id"],
            "account contents changed; review a new plan"
        );
        ensure!(
            preview["pending"] == 0,
            "resolve outstanding local work first"
        );
        let mut targets = db::accounts(&self.db.lock())?;
        targets.retain(|m| m.alias != alias);
        let primary = if a.primary && !targets.is_empty() {
            let next = args["successor"]
                .as_str()
                .context("choose the next primary account")?;
            ensure!(targets.iter().any(|m| m.alias == next), "unknown successor");
            Some(next)
        } else {
            None
        };
        let mut migrated = 0;
        if copy {
            ensure!(
                self.online() && a.active() && preview["unsupported"] == 0,
                "cannot safely migrate all files"
            );
            let mut jobs = vec![];
            for n in files(&self.db.lock(), alias)? {
                let target = choose_by(&targets, "", n.size, &self.config().placement)?
                    .alias
                    .clone();
                let member = targets
                    .iter_mut()
                    .find(|m| m.alias == target)
                    .context("unknown target")?;
                member.reserved += n.size;
                jobs.push((n, target));
            }
            let dir_target = choose_by(&targets, "", 0, &self.config().placement)?
                .alias
                .clone();
            self.account_status(alias, "draining", "")?;
            let folders: Vec<Node> = db::many(
                &self.db.lock(),
                "SELECT data FROM nodes WHERE id IN (SELECT node FROM bindings WHERE account=?) AND deleted=0 AND dir=1 AND key!='/' ORDER BY length(key)",
                [alias],
            )?;
            for dir in folders {
                ensure!(
                    !cancel.load(Ordering::Relaxed),
                    "stopped; originals retained"
                );
                self.physical_parent(&dir.path, &dir_target)?;
            }
            let tx = self.db.lock();
            let progress = tx.unchecked_transaction()?;
            for (n, target) in &jobs {
                progress.execute(
                    "INSERT OR REPLACE INTO evacuate VALUES(?,?,?,0)",
                    params![alias, n.id, target],
                )?;
            }
            progress.commit()?;
            drop(tx);
            for (n, target) in jobs {
                ensure!(
                    !cancel.load(Ordering::Relaxed),
                    "stopped; originals retained"
                );
                self.migrate(&n.id, &target, false)?;
                self.process(&n.id)?;
                let result = self.get(&n.id)?;
                ensure!(
                    result.account == target && result.state == "clean" && result.size == n.size,
                    "resume the incomplete transfer before detaching"
                );
                self.db.lock().execute(
                    "UPDATE evacuate SET completed=1 WHERE account=? AND source=?",
                    params![alias, n.id],
                )?;
                migrated += 1;
                self.events.publish(
                    "evacuate",
                    json!({"account":alias,"done":migrated,"total":preview["files"]}),
                );
            }
        }
        let _guard = self.mount.admission.write();
        {
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            let current = plan(&tx, alias)?;
            ensure!(
                current["pending"] == 0
                    && if copy {
                        current["files"] == 0
                    } else {
                        preview["id"] == current["id"]
                    },
                "local work changed during removal"
            );
            let active = self.active.lock();
            let open = self.handles.lock();
            for n in db::many::<Node>(
                &tx,
                "SELECT data FROM nodes WHERE account=?1 OR id IN (SELECT node FROM bindings WHERE account=?1)",
                [alias],
            )? {
                ensure!(
                    !active.contains(&n.id) && !open.contains_key(&n.id),
                    "close files and wait for uploads before disconnecting"
                );
                ensure!(
                    n.state != "trashed" || !self.dirty(&n.id).exists(),
                    "restore or export local recovery data first"
                );
            }
            drop(open);
            drop(active);
            let roots = tx
                .prepare("SELECT remote FROM objects WHERE account=? AND remote!=? ORDER BY rowid")?
                .query_map(params![alias, a.root], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut events = crate::changes::Batch::default();
            for id in roots {
                self.removed(&tx, a, &id, &mut events)?;
            }
            let mut root = crate::recovery::source_root(a);
            root.deleted = true;
            root.state = "removed".into();
            db::save(&tx, &root)?;
            for sql in [
                "DELETE FROM accounts WHERE alias=?",
                "DELETE FROM objects WHERE account=?",
                "DELETE FROM bindings WHERE account=?",
                "DELETE FROM folder_preferences WHERE account=?",
                "DELETE FROM evacuate WHERE account=?",
            ] {
                tx.execute(sql, [alias])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO detached VALUES(?,?)",
                params![alias, a.sub],
            )?;
            if let Some(next) = primary {
                select_primary(&tx, next)?;
            }
            tx.commit()?;
            self.reports.invalidate();
            self.quotas.lock().forget(a);
            events.publish(self);
            self.save_members(&c)?;
        }
        if let Some(auth) = self.drive.auth() {
            auth.forget(alias)?;
        }
        self.notify("/");
        self.events.publish("account", json!({"detached":alias}));
        Ok(json!({"detached":alias,"copied":migrated,"originals_preserved":true}))
    }
}
