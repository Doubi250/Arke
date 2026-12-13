//! Durable per-origin receipts for multi-account rename, trash and restore.
use crate::{db, engine::Engine, model::*, provider::Target};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) fn plan(c: &Connection, n: &Node, from: &str, kind: &str) -> Result<()> {
    for (alias, id) in db::bindings(c, &n.id)? {
        if !n.dir && (alias != n.account || n.remote != id) {
            continue;
        }
        let a = db::account(c, &alias)?;
        let Some(o) = db::object(c, &alias, &id)? else {
            ensure!(kind == "restore", "conflict: missing metadata");
            c.execute("INSERT INTO mutations(node,generation,account,remote,kind,version,parent,name) VALUES(?,?,?,?,?,?,'','')",params![n.id,n.generation as i64,alias,id,kind,n.version])?;
            continue;
        };
        ensure!(
            a.changes_allowed() && o.owned_by_me && (a.full_scope || o.is_app_authorized),
            "denied: source account is read-only"
        );
        let rename = kind == "rename" && leaf(from) != n.name();
        let moved = kind == "rename" && parent(from) != parent(&n.path);
        ensure!(
            !rename || o.capabilities.can_rename,
            "denied: cannot rename source"
        );
        ensure!(
            !moved || o.capabilities.can_move_item_within_drive,
            "denied: cannot move source"
        );
        ensure!(
            kind != "delete" || o.capabilities.can_trash,
            "denied: source cannot be trashed"
        );
        let name = if rename { n.name() } else { &o.name };
        let parent = if moved { "" } else { o.parent() };
        c.execute("INSERT INTO mutations(node,generation,account,remote,kind,version,parent,name) VALUES(?,?,?,?,?,?,?,?)",
            params![n.id,n.generation as i64,alias,id,kind,if n.dir {o.version_key()}else{n.version.clone()},parent,name])?;
    }
    Ok(())
}

struct Operation {
    alias: String,
    id: String,
    version: String,
    parent: String,
    name: String,
}
impl Engine {
    fn apply_origin(&self, n: &Node, item: &Operation, kind: &str) -> Result<()> {
        let a = &item.alias;
        let id = &item.id;
        let account = db::account(&self.db.lock(), a)?;
        ensure!(
            account.active() && account.changes_allowed(),
            "denied: account does not allow changes"
        );
        let old = self
            .drive
            .stat(a, id)?
            .context("conflict: object missing")?;
        ensure!(
            old.owned_by_me && (account.full_scope || old.is_app_authorized),
            "denied: permission changed"
        );
        let o = if kind == "rename" {
            let par = if item.parent.is_empty() {
                self.physical_parent(parent(&n.path), a)?
            } else {
                item.parent.clone()
            };
            if !old.trashed && old.name == item.name && old.parent() == par {
                old
            } else {
                ensure!(
                    !old.trashed && old.matches_version(&item.version),
                    "conflict: directory changed at source"
                );
                let target = Target {
                    alias: a.clone(),
                    id: id.clone(),
                    name: item.name.clone(),
                    parent: par,
                    pool: self.config().pool.clone(),
                    node: n.logical_id().to_owned(),
                    version: item.version.clone(),
                    existing: true,
                    directory: true,
                };
                self.drive.put(&target, None, "", &|_, _| Ok(()))?
            }
        } else {
            let trash = kind == "delete";
            if old.trashed == trash {
                old
            } else {
                ensure!(
                    old.matches_version(&item.version),
                    "conflict: source changed before trash operation"
                );
                ensure!(
                    !trash || old.capabilities.can_trash,
                    "denied: item not trashable"
                );
                if n.dir && trash {
                    self.check_empty_folder(a, id)?;
                }
                self.drive.trash(a, id, trash)?
            }
        };
        ensure!(
            o.id == *id && o.trashed == (kind == "delete"),
            "conflict: unexpected source receipt"
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        db::put_object(&tx, a, &o, "local")?;
        crate::fusion::remember(&tx, a, &o, &n.path)?;
        if n.account == *a && n.remote == *id {
            let mut current = db::node(&tx, &n.id)?;
            current.version = o.version_key();
            db::save(&tx, &current)?;
        }
        tx.execute("UPDATE mutations SET done=1,message='' WHERE node=? AND generation=? AND account=? AND remote=?",
            params![n.id,n.generation as i64,a,id])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn commit_origins(&self, n: &Node, kind: &str) -> Result<()> {
        let tasks = {
            let c = self.db.lock();
            let prior: Option<String> = c
                .query_row(
                    "SELECT kind FROM mutations WHERE node=? AND generation=? LIMIT 1",
                    params![n.id, n.generation as i64],
                    |r| r.get(0),
                )
                .optional()?;
            if prior.is_none() {
                // An outstanding v1 operation was not yet journalled per origin.
                let from:String=c.query_row("SELECT detail FROM ops WHERE node=? AND op='rename' ORDER BY seq DESC LIMIT 1",[&n.id],|r|r.get(0)).optional()?.unwrap_or_else(||n.path.clone());
                let tx = c.unchecked_transaction()?;
                plan(&tx, n, &from, kind)?;
                tx.commit()?;
            }
            c.prepare("SELECT account,remote,version,parent,name FROM mutations WHERE node=? AND generation=? AND done=0 ORDER BY account,remote")?
                .query_map(params![n.id,n.generation as i64],|r|Ok(Operation{alias:r.get(0)?,id:r.get(1)?,version:r.get(2)?,parent:r.get(3)?,name:r.get(4)?}))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut failures = vec![];
        for task in tasks {
            if let Err(e) = self.apply_origin(n, &task, kind) {
                self.db.lock().execute("UPDATE mutations SET message=? WHERE node=? AND generation=? AND account=? AND remote=?",
                    params![format!("{e:#}"),n.id,n.generation as i64,task.alias,task.id])?;
                failures.push(format!("{e:#} ({})", task.alias));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join(", "));
        Ok(())
    }
    /// A display suffix or a projected root never changes the Drive name/parent
    /// when editing the original. A rename of the component is explicit.
    pub(crate) fn destination(
        &self,
        n: &Node,
        a: &str,
        existing: bool,
    ) -> Result<(String, String)> {
        let mut name = n.name().to_owned();
        if existing {
            let c = self.db.lock();
            let old = db::object(&c, a, &n.remote)?.context("conflict: missing source metadata")?;
            let display: Option<String> = c
                .query_row(
                    "SELECT display FROM names WHERE account=? AND remote=?",
                    params![a, n.remote],
                    |r| r.get(0),
                )
                .optional()?;
            if display.as_deref() == Some(n.name()) {
                name = old.name.clone()
            }
            let member = db::account(&c, a)?;
            let par = db::resolve(&c, parent(&n.path))?;
            if (par.id == ROOT
                && (old.parent() == member.root || old.parent() == member.personal_root))
                || db::bindings(&c, &par.id)?
                    .iter()
                    .any(|(owner, id)| owner == a && id == old.parent())
            {
                return Ok((name, old.parent().to_owned()));
            }
        }
        Ok((name, self.physical_parent(parent(&n.path), a)?))
    }
}
