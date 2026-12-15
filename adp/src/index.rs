//! Account membership, initial enumeration, incremental updates and account-scoped visibility.
use crate::{db, engine::Engine, model::*, provider::*};
use anyhow::{Result, ensure};
use rusqlite::params;
use std::collections::HashSet;

pub(crate) fn stamp(s: &str) -> Option<i64> {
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
    /// Detached accounts keep their index identity for future reattachment.
    pub fn member_key(&self, subject: &str) -> Result<String> {
        let c = self.db.lock();
        let mut taken = HashSet::new();
        let mut statement =
            c.prepare("SELECT alias,sub FROM accounts UNION ALL SELECT alias,sub FROM detached")?;
        let mut keys = statement.query([])?;
        while let Some(item) = keys.next()? {
            let key = item.get::<_, String>(0)?;
            if item.get::<_, String>(1)? == subject {
                return Ok(key);
            }
            taken.insert(key.to_ascii_uppercase());
        }
        for account in db::accounts(&c)? {
            taken.insert(account.label().to_ascii_uppercase());
        }
        ('A'..='Z')
            .map(|c| c.to_string())
            .chain((1..).map(|n| format!("Account{n}")))
            .find(|key| !taken.contains(&key.to_ascii_uppercase()))
            .ok_or_else(|| anyhow::anyhow!("no available key"))
    }
    pub fn check_member(&self, alias: &str, sub: &str) -> Result<()> {
        check_alias(alias)?;
        let members = db::accounts(&self.db.lock())?;
        let reused=self.db.lock().query_row("SELECT EXISTS(SELECT 1 FROM detached WHERE (alias=? OR sub=?) AND NOT(alias=? AND sub=?))",params![alias,sub,alias,sub],|r|r.get::<_,bool>(0))?;
        ensure!(
            !reused,
            "use the original account key to reattach this member"
        );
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
        let personal_root = self.drive.personal_root(alias)?;
        let full_scope = self.drive.full_scope(alias)?;
        let existing = db::accounts(&self.db.lock())?
            .into_iter()
            .find(|a| a.alias == alias);
        ensure!(
            self.validation.is_none() || existing.is_some(),
            "only reauthorize existing members during acceptance"
        );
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
                o.property("adp") == self.config().pool,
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
                pool: self.config().pool.clone(),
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
            display_alias: prev.map(|a| a.display_alias.clone()).unwrap_or_default(),
            full_scope,
            personal_root,
            reserve_bytes: prev.and_then(|a| a.reserve_bytes),
            reserve_percent: prev.and_then(|a| a.reserve_percent),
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
            cursor: String::new(),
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
        tx.execute("DELETE FROM detached WHERE alias=?", [alias])?;
        db::put_object(&tx, alias, &root, "local")?;
        db::bind(&tx, ROOT, alias, &a.root)?;
        db::save(&tx, &crate::recovery::source_root(&a))?;
        tx.commit()?;
        self.reports.invalidate();
        self.quotas.lock().record(&a, quota);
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
        let before = db::account(&self.db.lock(), alias)?;
        ensure!(!before.rate_limited(), "account rate limited, retry later");
        let q = self.drive.quota(alias)?;
        let c = self.db.lock();
        let mut a = db::account(&c, alias)?;
        ensure!(a.sub == before.sub, "account changed during quota refresh");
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
        self.quotas.lock().record(&a, q);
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
        let mut a = db::account(&self.db.lock(), alias)?;
        ensure!(a.active(), "account is paused");
        let full =
            full || a.personal_root.is_empty() || a.full_scope != self.drive.full_scope(alias)?;
        if full || a.checked < now() - 900_000 || matches!(a.status.as_str(), "offline" | "limited")
        {
            self.quota(alias)?;
        }
        let mut cursor = a.cursor.clone();
        if full || cursor.is_empty() {
            a.email = self.drive.verify_member(alias, &a.sub)?;
            let personal = self.drive.personal_root(alias)?;
            ensure!(
                a.personal_root.is_empty() || a.personal_root == personal,
                "auth: personal root changed"
            );
            a.personal_root = personal;
            a.full_scope = self.drive.full_scope(alias)?;
            let root = self.drive.stat(alias, &a.root)?;
            ensure!(
                root.as_ref().is_some_and(|r| r.dir()
                    && !r.trashed
                    && r.owned_by_me
                    && r.is_app_authorized
                    && r.property("adp") == self.config().pool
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
                        db::observe(&tx, alias, &f, &epoch)?;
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
                let mut events = crate::changes::Batch::default();
                for f in batch {
                    self.removed(&tx, &a, &f.id, &mut events)?;
                }
                tx.commit()?;
                events.publish(self);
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
                let mut events = crate::changes::Batch::default();
                for (i, id) in batch {
                    row = i;
                    self.materialize(&tx, &a, &id, &mut HashSet::new(), &mut events)?;
                }
                tx.commit()?;
                events.publish(self);
            }
        }
        loop {
            let batch = self.drive.changes(alias, &cursor)?;
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            let mut events = crate::changes::Batch::default();
            let mut modified = vec![];
            for change in batch.rows {
                if let Some(f) = change.file {
                    if !db::observe(&tx, alias, &f, "delta")? {
                        continue;
                    }
                    if !f.trashed {
                        modified.push(f.id);
                        continue;
                    }
                }
                self.removed(&tx, &a, &change.id, &mut events)?;
            }
            self.project_delta(&tx, &a, modified, &mut events)?;
            let mut current = db::account(&tx, alias)?;
            cursor = if batch.next.is_empty() {
                batch.cursor
            } else {
                batch.next.clone()
            };
            current.cursor = cursor.clone();
            current.email.clone_from(&a.email);
            current.full_scope = a.full_scope;
            current.personal_root = a.personal_root.clone();
            db::put_account(&tx, &current)?;
            tx.commit()?;
            events.publish(self);
            if batch.next.is_empty() {
                break;
            }
        }
        self.finish_projections(&a)
    }
    pub fn bind_folder(&self, path: &str, alias: &str) -> Result<()> {
        let c = self.db.lock();
        let mut n = db::resolve(&c, &self.config().path(path)?)?;
        n.writeable()?;
        ensure!(n.dir, "select a directory");
        let account = db::account(&c, alias)?;
        ensure!(account.eligible(), "target not ready");
        n.account = account.alias;
        let tx = c.unchecked_transaction()?;
        tx.execute("INSERT INTO folder_preferences VALUES(?,?) ON CONFLICT(node) DO UPDATE SET account=excluded.account",params![n.id,n.account])?;
        db::save(&tx, &n)?;
        tx.commit()?;
        Ok(())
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
