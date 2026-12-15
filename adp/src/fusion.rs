//! A projection is keyed by account and remote ID. Only a user operation may
//! write to multiple accounts. Changes received here always affect one origin.
use crate::changes::{Batch, Entry};
use crate::{db, engine::Engine, index::stamp, model::*};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashSet, VecDeque};

fn shadow(a: &Account, id: &str) -> String {
    stable(&format!("{}:{id}", a.sub))
}

fn populate(n: &mut Node, o: &Remote, a: &Account, readonly: bool) {
    n.mime = o.mime_type.clone();
    n.link = o.web_view_link.clone();
    n.size = if n.virtual_doc() {
        n.shortcut().len() as u64
    } else {
        o.size()
    };
    n.account = a.alias.clone();
    n.remote = o.id.clone();
    n.version = o.version_key();
    n.deleted = false;
    n.state = "clean".into();
    n.message.clear();
    n.created = stamp(&o.created_time).unwrap_or(n.created);
    n.modified = stamp(&o.modified_time).unwrap_or(n.modified);
    n.readonly = readonly || n.virtual_doc();
    n.updated = now();
    n.synced = n.updated;
}
fn visible(o: &Remote) -> String {
    if !o.dir() && o.mime_type.starts_with("application/vnd.google-apps.") {
        format!("{}.url", o.name)
    } else {
        o.name.clone()
    }
}
fn children(c: &Connection, alias: &str, parent: &str) -> Result<Vec<String>> {
    Ok(
        c.prepare_cached(
            "SELECT remote FROM objects WHERE account=? AND parent=? ORDER BY remote",
        )?
        .query_map(params![alias, parent], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?,
    )
}
fn original(c: &Connection, a: &Account, id: &str) -> Result<Option<(String, String, String)>> {
    Ok(
        c.prepare_cached("SELECT parent,raw,display FROM names WHERE account=? AND remote=?")?
            .query_row(params![a.alias, id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?,
    )
}
pub(crate) fn remember(c: &Connection, alias: &str, o: &Remote, path: &str) -> Result<()> {
    c.prepare_cached("INSERT INTO names VALUES(?,?,?,?,?) ON CONFLICT(account,remote) DO UPDATE SET parent=excluded.parent,raw=excluded.raw,display=excluded.display")?
        .execute(params![alias,o.id,o.parent(),o.name,leaf(path)])?;
    Ok(())
}
fn in_legacy(c: &Connection, a: &Account, o: &Remote) -> Result<bool> {
    let mut p = o.parent().to_owned();
    for _ in 0..256 {
        if p.is_empty() || p == a.personal_root {
            return Ok(false);
        }
        if p == a.root {
            return Ok(true);
        }
        let Some(next) = db::object(c, &a.alias, &p)? else {
            return Ok(false);
        };
        p = next.parent().to_owned();
    }
    bail!("cyclic or excessively deep cloud ancestry")
}
fn mergeable(c: &Connection, a: &Account, o: &Remote, n: &Node) -> Result<bool> {
    if !n.dir || source(&n.path) || n.state != "clean" || !o.dir() {
        return Ok(false);
    }
    for (owner, id) in db::bindings(c, &n.id)? {
        if owner == a.alias
            && id != o.id
            && let Some(other) = db::object(c, &owner, &id)?
            && in_legacy(c, a, o)? == in_legacy(c, a, &other)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
impl Engine {
    fn save_projection(
        &self,
        c: &Connection,
        n: &mut Node,
        path: &str,
        old: Option<Entry>,
        events: &mut Batch,
    ) -> Result<()> {
        if !n.path.is_empty() && n.path != path {
            db::relocate(c, n, path)?;
        } else {
            n.path = path.into();
            db::save(c, n)?;
        }
        events.record(old, n);
        Ok(())
    }
    pub(crate) fn project_source(
        &self,
        c: &Connection,
        a: &Account,
        o: &Remote,
        events: &mut Batch,
    ) -> Result<()> {
        let id = shadow(a, &o.id);
        let parent_id = shadow(a, o.parent());
        let dir = db::get(c, &parent_id)?
            .filter(|n| n.dir && !n.deleted)
            .map(|n| n.path)
            .unwrap_or_else(|| child(SOURCES, &a.alias));
        let mut n = db::get(c, &id)?.unwrap_or_else(|| {
            let mut n = Node::new("", o.dir());
            n.id = id;
            n
        });
        if !n.deleted && n.version == o.version_key() && parent(&n.path) == dir && n.readonly {
            return Ok(());
        }
        let dest = db::available_name(c, &dir, &visible(o), &n.id)?;
        if n.version != o.version_key() && !n.dir && !n.version.is_empty() {
            self.drop_cached_content(c, &n)?;
        }
        let old = Entry::visible(&n);
        populate(&mut n, o, a, true);
        self.save_projection(c, &mut n, &dest, old, events)?;
        Ok(())
    }
    /// Detach one origin. Keep other origins, and preserve any unsynced local bytes.
    fn detach_origin(
        &self,
        c: &Connection,
        a: &Account,
        id: &str,
        n: &mut Node,
        events: &mut Batch,
    ) -> Result<()> {
        let old = Entry::visible(n);
        if !matches!(n.state.as_str(), "clean" | "removed" | "trashed") {
            if n.state != "delete" && !n.deleted {
                db::set_error(c, &n.id, "conflict", "source removed or permission revoked")?;
            }
            return Ok(());
        }
        c.execute(
            "DELETE FROM bindings WHERE account=? AND remote=?",
            params![a.alias, id],
        )?;
        if let Some((alias, remote)) = db::bindings(c, &n.id)?.first() {
            if n.account == a.alias && n.remote == id {
                n.account = alias.clone();
                n.remote = remote.clone();
                if let Some(o) = db::object(c, alias, remote)? {
                    let other = db::account(c, alias)?;
                    populate(n, &o, &other, !o.can_write(other.full_scope));
                }
            }
        } else {
            n.deleted = true;
            n.state = "removed".into();
            self.drop_cached_content(c, n)?;
        }
        db::save(c, n)?;
        events.record(old, n);
        Ok(())
    }
    pub(crate) fn removed(
        &self,
        c: &Connection,
        a: &Account,
        id: &str,
        events: &mut Batch,
    ) -> Result<()> {
        if id == a.root {
            bail!("managed root is no longer available")
        }
        let mut pending = VecDeque::from([id.to_string()]);
        let mut visited = HashSet::new();
        while let Some(remote) = pending.pop_front() {
            if !visited.insert(remote.clone()) {
                continue;
            }
            pending.extend(children(c, &a.alias, &remote)?);
            if let Some(mut n) = db::bound(c, &a.alias, &remote)?
                && n.state != "trashed"
            {
                self.detach_origin(c, a, &remote, &mut n, events)?;
            }
            if let Some(mut mirror) = db::get(c, &shadow(a, &remote))?
                && source(&mirror.path)
                && !mirror.deleted
            {
                let before = Entry::visible(&mirror);
                mirror.deleted = true;
                mirror.state = "removed".into();
                self.drop_cached_content(c, &mirror)?;
                db::save(c, &mirror)?;
                events.record(before, &mirror);
            }
        }
        c.execute(
            "DELETE FROM objects WHERE account=? AND remote=? AND NOT EXISTS (SELECT 1 FROM bindings b JOIN nodes n ON n.id=b.node WHERE b.account=objects.account AND b.remote=objects.remote AND n.state IN ('trashed','delete','retry','restore','blocked'))",
            params![a.alias, id],
        )?;
        Ok(())
    }
    pub(crate) fn project_delta(
        &self,
        c: &Connection,
        a: &Account,
        modified: Vec<String>,
        events: &mut Batch,
    ) -> Result<()> {
        let mut pending = VecDeque::from(modified);
        let mut visited = HashSet::new();
        while let Some(id) = pending.pop_front() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let before = db::bound(c, &a.alias, &id)?;
            let after = self.materialize(c, a, &id, &mut HashSet::new(), events)?;
            if let Some(folder) = after
                && folder.dir
                && folder.id != ROOT
                && before
                    .is_none_or(|old| old.path != folder.path || old.deleted || old.id != folder.id)
            {
                pending.extend(children(c, &a.alias, &id)?);
            }
        }
        Ok(())
    }
    // The change cursor can advance while a Windows reader still owns the old
    // bytes and EOF. Replay the latest observation, even on an empty change
    // page after restart. An open reader must not delay unrelated changes.
    pub(crate) fn finish_projections(&self, a: &Account) -> Result<()> {
        let pending = {
            let c = self.db.lock();
            c.prepare_cached("SELECT remote,node FROM deferred_projections WHERE account=?")?
                .query_map([&a.alias], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if pending.is_empty() {
            return Ok(());
        }
        let closing = {
            let handles = self.handles.lock();
            pending
                .iter()
                .map(|(_, id)| id.as_str())
                .filter(|id| !handles.contains_key(*id))
                .collect::<Vec<_>>()
        };
        self.mount.cached.wait_released(&closing);
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut events = Batch::default();
        for (remote, id) in pending {
            if !self.mount.cached.contains(&id) {
                tx.execute(
                    "DELETE FROM deferred_projections WHERE account=? AND remote=?",
                    params![a.alias, remote],
                )?;
                self.materialize(&tx, a, &remote, &mut HashSet::new(), &mut events)?;
            }
        }
        tx.commit()?;
        events.publish(self);
        Ok(())
    }
    pub(crate) fn materialize(
        &self,
        c: &Connection,
        a: &Account,
        id: &str,
        seen: &mut HashSet<String>,
        events: &mut Batch,
    ) -> Result<Option<Node>> {
        if id == a.root || id == a.personal_root {
            return Ok(Some(db::node(c, ROOT)?));
        }
        ensure!(
            seen.insert(id.to_owned()) && seen.len() <= 256,
            "cyclic or excessively deep cloud ancestry"
        );
        let Some(o) = db::object(c, &a.alias, id)? else {
            return Ok(None);
        };
        if o.trashed {
            return Ok(None);
        }
        let mut current = db::bound(c, &a.alias, id)?;
        if let Some(n) = &current {
            if self.active.lock().contains(&n.id) {
                return Ok(current);
            }
            if !matches!(n.state.as_str(), "clean" | "removed" | "trashed") {
                let in_plan = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mutations WHERE node=? AND generation=?)",
                    params![n.id, n.generation as i64],
                    |r| r.get::<_, bool>(0),
                )?;
                if !n.deleted
                    && !n.version.is_empty()
                    && n.account == a.alias
                    && !in_plan
                    && !o.matches_version(&n.version)
                {
                    db::set_error(
                        c,
                        &n.id,
                        "conflict",
                        "remote version changed during local edit",
                    )?;
                }
                return Ok(current);
            }
            if source(&n.path) {
                c.execute(
                    "DELETE FROM bindings WHERE account=? AND remote=?",
                    params![a.alias, id],
                )?;
                current = None;
            }
        }
        let par = if o.parent().is_empty() || o.parent() == a.root || o.parent() == a.personal_root
        {
            db::node(c, ROOT)?
        } else if let Some(n) = self.materialize(c, a, o.parent(), seen, events)? {
            n
        } else {
            // Shared-with-me and orphaned items have no traversable parent.
            db::node(c, ROOT)?
        };
        self.project_source(c, a, &o, events)?;
        let retained = !o.dir()
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM retained WHERE account=? AND remote=?)",
                params![a.alias, id],
                |r| r.get::<_, bool>(0),
            )?;
        if retained {
            return Ok(None);
        }
        let key = if o.property("adp") == self.config().pool
            && uuid::Uuid::parse_str(o.property("node")).is_ok()
            && !matches!(o.property("node"), ROOT | ACCOUNTS)
        {
            o.property("node").to_owned()
        } else {
            stable(&format!("pool:{}:{id}", a.sub))
        };
        if current.is_none()
            && let Some(pending) = db::get(c, &key)?
            && !matches!(pending.state.as_str(), "clean" | "removed" | "trashed")
        {
            return Ok(Some(pending));
        }
        if !o.dir() && current.is_none() {
            let shared:Option<Node>=db::many(c,"SELECT data FROM nodes WHERE remote=? AND deleted=0 AND dir=0 AND key NOT GLOB '/@accounts/*' LIMIT 1",[id])?.pop();
            if let Some(n) = shared {
                db::bind(c, &n.id, &a.alias, id)?;
                if !o.owned_by_me {
                    return Ok(Some(n));
                }
                current = Some(n);
            }
        }
        if let Some(n) = &current
            && !n.dir
            && n.account != a.alias
            && !o.owned_by_me
        {
            return Ok(current);
        }
        let raw = visible(&o);
        let prior = original(c, a, id)?;
        let stable_name = prior
            .as_ref()
            .filter(|(p, name, _)| p == o.parent() && name == &o.name)
            .map(|(_, _, visible)| visible.clone());
        let base = stable_name.unwrap_or_else(|| display(&raw, id));
        let desired = child(&par.path, &base);
        let mut target = None;
        if o.dir()
            && let Some(found) = db::lookup(c, &desired)?
            && current.as_ref().is_none_or(|n| n.id != found.id)
            && mergeable(c, a, &o, &found)?
        {
            target = Some(found);
        }
        if let Some(ref mut old) = current
            && o.dir()
            && (target.is_some() || (old.path != desired && db::bindings(c, &old.id)?.len() > 1))
        {
            self.detach_origin(c, a, id, old, events)?;
            current = None;
        }
        if let Some(mut n) = target {
            db::bind(c, &n.id, &a.alias, id)?;
            remember(c, &a.alias, &o, &n.path)?;
            if n.readonly && o.can_write(a.full_scope) {
                let before = Entry::visible(&n);
                n.readonly = false;
                db::save(c, &n)?;
                events.record(before, &n);
            }
            return Ok(Some(n));
        }
        let mut n = if let Some(n) = current {
            n
        } else {
            let mut n = Node::new("", o.dir());
            n.id = key;
            if let Some(previous) = db::get(c, &n.id)? {
                if previous.deleted && previous.remote == id && previous.account == a.alias {
                    n = previous
                } else {
                    n.id = stable(&format!("branch:{}:{id}", a.sub));
                }
            }
            n.pinned = par.pinned;
            n
        };
        let path = db::available_name(c, &par.path, &base, &n.id)?;
        let writable = o.can_write(a.full_scope) && (!o.parent().is_empty() || o.owned_by_me);
        if n.dir
            && !n.account.is_empty()
            && (n.account != a.alias || n.remote != id)
            && !n.deleted
            && n.path == path
        {
            remember(c, &a.alias, &o, &path)?;
            return Ok(Some(n));
        }
        let readonly =
            !writable || (!o.dir() && o.mime_type.starts_with("application/vnd.google-apps."));
        if !n.deleted
            && n.path == path
            && n.version == o.version_key()
            && n.readonly == readonly
            && n.account == a.alias
            && prior.is_some()
        {
            return Ok(Some(n));
        }
        if n.version != o.version_key() && !n.version.is_empty() && !n.dir {
            if self.mount.cached.contains(&n.id) {
                c.execute(
                    "INSERT INTO deferred_projections VALUES(?,?,?)
                    ON CONFLICT(account,remote) DO UPDATE SET node=excluded.node",
                    params![a.alias, id, n.id],
                )?;
                return Ok(Some(n));
            }
            self.drop_cached_content(c, &n)?;
        }
        let old = Entry::visible(&n);
        populate(&mut n, &o, a, readonly);
        self.save_projection(c, &mut n, &path, old, events)?;
        db::bind(c, &n.id, &a.alias, id)?;
        remember(c, &a.alias, &o, &path)?;
        Ok(Some(n))
    }
}
