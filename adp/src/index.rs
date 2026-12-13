//! Account membership, initial enumeration, incremental updates and account-scoped visibility.
use crate::{db, engine::Engine, model::*, provider::*};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, params};
use std::collections::HashSet;

fn stamp(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_millisecond())
}

pub fn check_alias(s: &str) -> Result<()> {
    ensure!(
        valid(s)
            && s.len() <= 32
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "use 1–32 letters, numbers, - or _ for an account alias"
    );
    Ok(())
}
impl Engine {
    pub fn check_member(&self, alias: &str, sub: &str) -> Result<()> {
        check_alias(alias)?;
        let members = db::accounts(&self.db.lock())?;
        for a in &members {
            if a.alias.eq_ignore_ascii_case(alias) || a.sub == sub {
                ensure!(
                    a.sub == sub && a.alias == alias,
                    "this alias or Google account is already bound"
                );
                return Ok(());
            }
        }
        ensure!(
            members.len() < 4,
            "this pool supports four personal accounts"
        );
        Ok(())
    }
    pub fn register(&self, alias: &str, subject: &str, primary: bool) -> Result<()> {
        let _registration = self.registration.lock();
        ensure!(self.online(), "offline");
        self.check_member(alias, subject)?;
        let email = self.drive.verify_member(alias, subject)?;
        let existing = db::accounts(&self.db.lock())?
            .into_iter()
            .find(|a| a.alias == alias);
        let quota = self.drive.quota(alias)?;
        let mut page = String::new();
        let mut roots = vec![];
        loop {
            let batch=self.drive.files(alias,&page,"trashed=false and mimeType='application/vnd.google-apps.folder' and 'root' in parents and appProperties has { key='node' and value='00000000-0000-0000-0000-000000000000' }")?;
            roots.extend(
                batch.rows.into_iter().filter(|o| {
                    o.dir() && o.owned_by_me && !o.trashed && o.property("node") == ROOT
                }),
            );
            page = batch.next;
            if page.is_empty() {
                break;
            }
        }
        ensure!(
            roots.len() <= 1,
            "multiple managed roots found; recover membership first"
        );
        let root = if let Some(o) = roots.pop() {
            ensure!(
                o.property("adp") == self.cfg.pool,
                "existing pool {} found; restore the matching pool configuration",
                o.property("adp")
            );
            ensure!(o.writable(), "the managed root is not writable");
            o
        } else {
            ensure!(
                existing.is_none(),
                "original managed root is missing, restore it before signing in again"
            );
            let t = Target {
                alias: alias.into(),
                id: self.drive.generate(alias)?,
                name: "ArkeDrivePool".into(),
                parent: "root".into(),
                pool: self.cfg.pool.clone(),
                node: ROOT.into(),
                directory: true,
                ..Default::default()
            };
            self.drive.put(&t, None, "", &|_, _| Ok(()))?
        };
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let all = db::accounts(&tx)?;
        let prev = all.iter().find(|a| a.alias == alias);
        if let Some(a) = prev {
            ensure!(a.root == root.id, "original managed root is missing")
        }
        let a = Account {
            alias: alias.into(),
            sub: subject.into(),
            email,
            root: root.id.clone(),
            primary: primary || all.is_empty() || prev.is_some_and(|a| a.primary),
            policy: prev.map(|a| a.policy.clone()).unwrap_or_default(),
            status: "ready".into(),
            limited_until: 0,
            failures: 0,
            capacity: quota.capacity,
            used: quota.used,
            reserved: 0,
            checked: now(),
            cursor: prev.map(|a| a.cursor.clone()).unwrap_or_default(),
            message: String::new(),
        };
        if a.primary {
            for old in &all {
                if old.primary && old.alias != alias {
                    let mut v = old.clone();
                    v.primary = false;
                    db::put_account(&tx, &v)?;
                }
            }
        }
        db::put_account(&tx, &a)?;
        db::put_object(&tx, alias, &root, "local")?;
        db::bind(&tx, ROOT, alias, &a.root)?;
        db::save(&tx, &crate::recovery::source_root(&a))?;
        tx.commit()?;
        self.save_members(&c)?;
        self.events.publish("account", crate::api::identity(&a));
        self.notify(SOURCES);
        Ok(())
    }
    pub fn account_status(&self, alias: &str, status: &str, message: &str) -> Result<()> {
        let c = self.db.lock();
        let mut a = db::account(&c, alias)?;
        if matches!(status, "paused" | "readonly" | "draining") {
            a.policy = status.into();
        } else {
            if status == "ready" {
                a.policy.clear();
            }
            if status != "ready" || !(a.rate_limited() || a.status == "auth") {
                a.health(status, message);
            }
        }
        db::put_account(&c, &a)?;
        if matches!(status, "paused" | "draining" | "readonly" | "ready") {
            self.save_members(&c)?;
        }
        self.events.publish("account", crate::api::identity(&a));
        Ok(())
    }
    pub fn quota(&self, alias: &str) -> Result<()> {
        ensure!(
            !db::account(&self.db.lock(), alias)?.rate_limited(),
            "account rate limited, retry later"
        );
        let q = self.drive.quota(alias)?;
        let c = self.db.lock();
        let mut a = db::account(&c, alias)?;
        a.used = q.used;
        a.capacity = q.capacity;
        a.checked = now();
        if a.active() {
            let status = if a.available() == 0 {
                "full"
            } else if a.available() < a.capacity / 20 {
                "low"
            } else {
                "ready"
            };
            a.health(status, "");
        }
        db::put_account(&c, &a)?;
        self.events.publish("capacity", crate::api::identity(&a));
        Ok(())
    }
    pub fn sync_account(&self, alias: &str, full: bool) -> Result<()> {
        ensure!(self.online(), "offline");
        ensure!(
            self.synchronizing.lock().insert(alias.to_owned()),
            "sync already active"
        );
        let result = self.sync_inner(alias, full);
        self.synchronizing.lock().remove(alias);
        if let Err(err) = &result {
            let message = err.to_string();
            if let Ok(a) = db::account(&self.db.lock(), alias)
                && !a.active()
            {
                return result;
            }
            self.account_status(alias, error_status(&message), &message)?;
        }
        result
    }
    fn sync_inner(&self, alias: &str, full: bool) -> Result<()> {
        let a = db::account(&self.db.lock(), alias)?;
        ensure!(a.active(), "account is paused");
        if full || a.checked < now() - 900_000 || matches!(a.status.as_str(), "offline" | "limited")
        {
            self.quota(alias)?;
        }
        let mut cursor = a.cursor.clone();
        if full || cursor.is_empty() {
            self.drive.verify_member(alias, &a.sub)?;
            let root = self.drive.stat(alias, &a.root)?;
            ensure!(
                root.as_ref().is_some_and(|r| r.dir()
                    && !r.trashed
                    && r.owned_by_me
                    && r.is_app_authorized
                    && r.property("adp") == self.cfg.pool
                    && r.property("node") == ROOT),
                "managed root unavailable or does not belong to this account"
            );
            cursor = self.drive.start(alias)?;
            let epoch = uuid();
            let mut token = String::new();
            loop {
                let batch = self.drive.files(alias, &token, "trashed=false")?;
                {
                    let c = self.db.lock();
                    let tx = c.unchecked_transaction()?;
                    for f in batch.rows {
                        db::put_object(&tx, alias, &f, &epoch)?;
                    }
                    tx.commit()?;
                }
                token = batch.next;
                if token.is_empty() {
                    break;
                }
            }
            // Only a complete listing can revoke stale entries.
            let stale: Vec<Remote> = db::many(
                &self.db.lock(),
                "SELECT data FROM objects WHERE account=? AND epoch!=? AND epoch!='local'",
                params![alias, epoch],
            )?;
            for batch in stale.chunks(128) {
                let c = self.db.lock();
                let tx = c.unchecked_transaction()?;
                for f in batch {
                    self.removed(&tx, &a, &f.id)?;
                }
                tx.commit()?;
            }
            let mut row = 0i64;
            loop {
                let c = self.db.lock();
                let mut stmt=c.prepare("SELECT rowid,remote FROM objects WHERE account=? AND rowid>? ORDER BY rowid LIMIT 128")?;
                let batch = stmt
                    .query_map(params![alias, row], |v| {
                        Ok((v.get::<_, i64>(0)?, v.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if batch.is_empty() {
                    break;
                }
                let tx = c.unchecked_transaction()?;
                for (i, id) in batch {
                    row = i;
                    self.materialize(&tx, &a, &id, &mut HashSet::new())?;
                }
                tx.commit()?;
            }
        }
        loop {
            let batch = self.drive.changes(alias, &cursor)?;
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            let mut modified = vec![];
            for change in batch.rows {
                if let Some(f) = change.file
                    && !f.trashed
                {
                    db::put_object(&tx, alias, &f, "delta")?;
                    modified.push(f.id);
                } else {
                    self.removed(&tx, &a, &change.id)?;
                }
            }
            for id in modified {
                self.materialize(&tx, &a, &id, &mut HashSet::new())?;
            }
            let mut current = db::account(&tx, alias)?;
            cursor = if batch.next.is_empty() {
                batch.cursor
            } else {
                batch.next.clone()
            };
            current.cursor = cursor.clone();
            db::put_account(&tx, &current)?;
            tx.commit()?;
            if batch.next.is_empty() {
                break;
            }
        }
        Ok(())
    }
    fn removed(&self, c: &Connection, a: &Account, id: &str) -> Result<()> {
        if id == a.root {
            bail!("managed root is no longer available")
        }
        if let Some(mut n) = db::bound(c, &a.alias, id)? {
            if n.state == "clean" {
                c.execute(
                    "DELETE FROM bindings WHERE account=? AND remote=?",
                    params![a.alias, id],
                )?;
                let others = db::bindings(c, &n.id)?;
                if let Some((alias, remote)) = others.first() {
                    if n.account == a.alias {
                        n.account = alias.clone();
                        n.remote = remote.clone();
                    }
                } else {
                    n.deleted = true;
                    n.state = "removed".into();
                    self.drop_cached_content(c, &n)?;
                    if n.dir {
                        for mut child in db::descendants(c, &n.path)? {
                            if child.account == a.alias && child.state == "clean" {
                                child.deleted = true;
                                child.state = "removed".into();
                                self.drop_cached_content(c, &child)?;
                                db::save(c, &child)?;
                            }
                        }
                    }
                }
                db::save(c, &n)?;
                self.notify(&n.path);
            } else if n.state != "delete" && !n.deleted {
                db::set_error(c, &n.id, "conflict", "source removed or permission revoked")?;
            }
        }
        c.execute(
            "DELETE FROM objects WHERE account=? AND remote=?",
            params![a.alias, id],
        )?;
        Ok(())
    }
    pub(crate) fn materialize(
        &self,
        c: &Connection,
        a: &Account,
        id: &str,
        seen: &mut HashSet<String>,
    ) -> Result<Option<Node>> {
        if id == a.root {
            return Ok(Some(db::node(c, ROOT)?));
        }
        ensure!(
            seen.insert(id.into()) && seen.len() <= 256,
            "cyclic or excessively deep cloud ancestry"
        );
        let Some(o) = db::object(c, &a.alias, id)? else {
            return Ok(None);
        };
        // A completed trash operation may still have a local object row when a
        // full listing is replayed. Only an explicit untrash may bring it back.
        if o.trashed {
            return Ok(None);
        }
        let current = db::bound(c, &a.alias, id)?;
        if let Some(n) = &current {
            if self.active.lock().contains(&n.id) {
                return Ok(current);
            }
            if !matches!(n.state.as_str(), "clean" | "removed" | "trashed") {
                if !n.deleted
                    && !n.version.is_empty()
                    && n.account == a.alias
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
            if o.matches_version(&n.version) && !n.deleted && !n.dir && (o.writable() || n.readonly)
            {
                return Ok(current);
            }
        }
        // Migration preserves the old Drive object. Keep it readable in the
        // owner's source view without creating a second editable pool file.
        let retained = !o.dir()
            && o.property("adp") == self.cfg.pool
            && c.query_row(
                "SELECT EXISTS(SELECT 1 FROM retained WHERE account=? AND remote=?)",
                params![a.alias, id],
                |r| r.get::<_, bool>(0),
            )?;
        let parent_node = if retained {
            db::resolve(c, &child(SOURCES, &a.alias))?
        } else if o.parent() == a.root {
            db::node(c, ROOT)?
        } else if let Some(p) = db::bound(c, &a.alias, o.parent())?
            && !p.deleted
        {
            p
        } else if let Some(p) = self.materialize(c, a, o.parent(), seen)? {
            p
        } else {
            db::resolve(c, &child(SOURCES, &a.alias))?
        };
        let managed = !source(&parent_node.path);
        let tagged = o.property("adp") == self.cfg.pool
            && uuid::Uuid::parse_str(o.property("node")).is_ok()
            && !matches!(o.property("node"), ROOT | ACCOUNTS);
        let key = if managed && tagged {
            o.property("node").to_owned()
        } else {
            stable(&format!("{}:{}", a.sub, id))
        };
        if let Some(pending) = db::get(c, &key)?
            && !matches!(pending.state.as_str(), "clean" | "removed" | "trashed")
            && current.is_none()
        {
            return Ok(Some(pending));
        }
        let mut n = if let Some(n) = current {
            n
        } else if let Some(n) = db::get(c, &key)?
            && (n.remote == id && n.account == a.alias || n.dir && o.dir() && managed && tagged)
        {
            if n.dir && n.account != a.alias && !n.deleted {
                db::bind(c, &n.id, &a.alias, id)?;
                return Ok(Some(n));
            }
            n
        } else {
            let mut n = Node::new("", o.dir());
            n.id = if db::get(c, &key)?.is_some() {
                stable(&format!("{}:{id}", a.sub))
            } else {
                key
            };
            n
        };
        if n.dir && n.account != a.alias && !n.account.is_empty() && !n.deleted {
            return Ok(Some(n));
        }
        if n.path.is_empty() {
            n.pinned = parent_node.pinned;
        }
        let version = o.version_key();
        if n.version != version && !n.version.is_empty() && !n.dir {
            self.drop_cached_content(c, &n)?;
        }
        n.mime = o.mime_type.clone();
        n.link = o.web_view_link.clone();
        let name = if n.virtual_doc() {
            format!("{}.url", o.name)
        } else {
            o.name.clone()
        };
        let path = db::available_name(c, &parent_node.path, &name, &n.id)?;
        let previous = n.path.clone();
        n.size = if n.virtual_doc() {
            n.shortcut().len() as u64
        } else {
            o.size()
        };
        n.account = a.alias.clone();
        n.remote = id.into();
        n.version = version;
        n.deleted = false;
        n.state = "clean".into();
        n.message.clear();
        n.created = stamp(&o.created_time).unwrap_or(n.created);
        n.modified = stamp(&o.modified_time).unwrap_or(n.modified);
        n.readonly = !managed || parent_node.readonly || !o.writable() || n.virtual_doc();
        n.updated = now();
        n.synced = n.updated;
        if !previous.is_empty() && previous != path {
            db::relocate(c, &mut n, &path)?;
            self.notify(&previous);
        } else {
            n.path = path;
            db::save(c, &n)?;
        }
        db::bind(c, &n.id, &a.alias, id)?;
        self.notify(&n.path);
        Ok(Some(n))
    }
    pub fn bind_folder(&self, path: &str, alias: &str) -> Result<()> {
        let c = self.db.lock();
        let mut n = db::resolve(&c, &self.cfg.path(path)?)?;
        n.writeable()?;
        ensure!(n.dir, "select a directory");
        let account = db::account(&c, alias)?;
        ensure!(account.eligible(), "target not ready");
        n.account = account.alias;
        db::save(&c, &n)
    }
}
pub fn error_status(message: &str) -> &'static str {
    match message.split(':').next() {
        Some("auth") => "auth",
        Some("limited") => "limited",
        Some("full") => "full",
        _ => "offline",
    }
}
