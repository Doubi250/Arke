//! Durable whole-file placement and write-back. No network calls inside a SQLite transaction.
use crate::{
    cache::unlink,
    db,
    engine::{Engine, bucket, persist},
    model::*,
    provider::*,
    security::crypt,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

struct Upload {
    account: String,
    id: String,
    session: String,
    generation: u64,
}
fn upload(c: &rusqlite::Connection, node: &str) -> Result<Option<Upload>> {
    let row = c
        .query_row(
            "SELECT account,remote,session,generation FROM uploads WHERE node=?",
            [node],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((account, id, secret, generation)) = row else {
        return Ok(None);
    };
    let session = if let Some(data) = secret {
        String::from_utf8(crypt(&data, false)?)?
    } else {
        String::new()
    };
    Ok(Some(Upload {
        account,
        id,
        session,
        generation: generation as u64,
    }))
}
pub fn hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn verify(o: &Remote, size: u64, digest: &str) -> Result<()> {
    ensure!(o.size() == size, "remote size mismatch");
    ensure!(
        o.sha256_checksum.is_empty() || o.sha256_checksum.eq_ignore_ascii_case(digest),
        "remote checksum mismatch"
    );
    Ok(())
}

impl Engine {
    pub fn pending(&self) -> Result<Vec<Node>> {
        db::many(
            &self.db.lock(),
            "SELECT data FROM nodes WHERE state NOT IN ('clean','trashed','removed','replaced') ORDER BY updated",
            [],
        )
    }
    pub fn sync_next(&self) -> Result<bool> {
        if !self.online() {
            return Ok(false);
        }
        let items: Vec<Node> = db::many(
            &self.db.lock(),
            "SELECT data FROM nodes WHERE state IN ('dirty','delete','rename','mkdir','restore','migrate','import') AND updated<=? ORDER BY updated,length(key) LIMIT 256",
            [now() - self.cfg.settle_ms],
        )?;
        for n in items {
            if self.handles.lock().contains_key(&n.id) || self.active.lock().contains(&n.id) {
                continue;
            }
            if self.process(&n.id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn process(&self, id: &str) -> Result<bool> {
        ensure!(self.online(), "offline");
        let n = {
            let c = self.db.lock();
            let n = db::node(&c, id)?;
            if !matches!(
                n.state.as_str(),
                "dirty" | "mkdir" | "delete" | "rename" | "restore" | "migrate" | "import"
            ) {
                return Ok(false);
            }
            if self.handles.lock().contains_key(id) || !self.active.lock().insert(id.to_string()) {
                return Ok(false);
            }
            n
        };
        let op = match n.state.as_str() {
            "delete" => self.recycle(&n, true),
            "restore" => self.recycle(&n, false),
            "mkdir" | "rename" if n.dir => self.folder_change(&n),
            _ => self.push(&n),
        };
        self.active.lock().remove(id);
        if let Err(e) = op {
            let msg = format!("{e:#}");
            let state = if msg.contains("conflict:") {
                "conflict"
            } else if msg.starts_with("denied:") || msg.starts_with("invalid:") {
                "blocked"
            } else {
                "retry"
            };
            let c = self.db.lock();
            let current = db::node(&c, id)?;
            if current.generation == n.generation {
                let tx = c.unchecked_transaction()?;
                let retry = serde_json::json!({"op":n.state,"time":now()});
                db::record(&tx, id, "failed", &retry.to_string())?;
                db::set_error(&tx, id, state, &msg)?;
                if matches!(msg.split(':').next(), Some("limited" | "auth" | "full")) {
                    let alias = upload(&tx, id)?.map_or_else(|| n.account.clone(), |u| u.account);
                    if let Some(mut a) = db::accounts(&tx)?.into_iter().find(|a| a.alias == alias) {
                        a.status = crate::index::error_status(&msg).into();
                        a.message = msg.clone();
                        db::put_account(&tx, &a)?;
                    }
                }
                tx.commit()?;
            }
            return Err(e);
        }
        self.notify(&n.path);
        Ok(true)
    }
    pub fn retry(&self, id: &str) -> Result<()> {
        let c = self.db.lock();
        let mut n = db::node(&c, id)?;
        ensure!(
            matches!(n.state.as_str(), "retry" | "blocked"),
            "only failed operations can be retried"
        );
        let detail: String = c.query_row(
            "SELECT detail FROM ops WHERE node=? AND op='failed' ORDER BY seq DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )?;
        n.state = serde_json::from_str::<serde_json::Value>(&detail)?["op"]
            .as_str()
            .context("missing operation")?
            .to_string();
        n.message.clear();
        n.updated = now();
        db::save(&c, &n)
    }
    pub fn retry_due(&self) -> Result<()> {
        let rows: Vec<Node> = db::many(
            &self.db.lock(),
            "SELECT data FROM nodes WHERE state='retry' AND updated<? LIMIT 128",
            [now() - 5000],
        )?;
        for n in rows {
            let tries: i64 = self.db.lock().query_row(
                "SELECT count(*) FROM ops WHERE node=? AND op='failed' AND ts>?",
                params![n.id, now() - 3600000],
                |r| r.get(0),
            )?;
            let wait = (5000i64 << tries.min(6)).min(300000);
            if now() - n.updated >= wait + rand::random_range(0..1500) {
                self.retry(&n.id)?;
            }
        }
        Ok(())
    }
    fn physical_parent(&self, path: &str, alias: &str) -> Result<String> {
        let _guard = self.dirs.lock();
        let mut parent =
            db::binding(&self.db.lock(), ROOT, alias)?.context("managed root missing")?;
        let mut current = "/".to_owned();
        for part in path.split('/').filter(|s| !s.is_empty()) {
            current = child(&current, part);
            let n = self.stat(&current)?;
            ensure!(n.dir && !n.readonly, "denied: read-only parent");
            if let Some(remote) = db::binding(&self.db.lock(), &n.id, alias)? {
                parent = remote;
                continue;
            }
            // Persist the pre-generated ID before the request, including for spillover directories.
            let key = format!("dir:{}:{alias}", n.id);
            let previous: Option<String> = self
                .db
                .lock()
                .query_row("SELECT task FROM tickets WHERE node=?", [&key], |r| {
                    r.get(0)
                })
                .optional()?;
            let new_id = match previous {
                Some(id) => id,
                None => {
                    let id = self.drive.generate(alias)?;
                    self.db
                        .lock()
                        .execute("INSERT INTO tickets VALUES(?,?)", params![key, id])?;
                    id
                }
            };
            let t = Target {
                alias: alias.into(),
                id: new_id.clone(),
                name: n.name().into(),
                parent: parent.clone(),
                pool: self.cfg.pool.clone(),
                node: n.id.clone(),
                directory: true,
                ..Default::default()
            };
            let o = if let Some(o) = self.drive.stat(alias, &new_id)? {
                ensure!(
                    o.property("node") == n.id && o.dir() && o.parent() == parent,
                    "conflict: unexpected folder at reserved ID"
                );
                o
            } else {
                self.drive.put(&t, None, "", &|_, _| Ok(()))?
            };
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            db::bind(&tx, &n.id, alias, &o.id)?;
            db::put_object(&tx, alias, &o, "local")?;
            tx.execute("DELETE FROM tickets WHERE node=?", [&key])?;
            let mut current_node = db::node(&tx, &n.id)?;
            if current_node.account == alias {
                current_node.remote = o.id.clone();
                current_node.version = o.version.clone();
                if current_node.state == "mkdir" && current_node.path == n.path {
                    current_node.state = "clean".into();
                }
                db::save(&tx, &current_node)?;
            }
            tx.commit()?;
            parent = o.id;
        }
        Ok(parent)
    }
    fn folder_change(&self, n: &Node) -> Result<()> {
        if n.state == "mkdir" {
            let all = db::accounts(&self.db.lock())?;
            let alias = choose(&all, &n.account, 0)?.alias.clone();
            if alias != n.account {
                self.bind_folder(&n.path, &alias)?;
            }
            self.physical_parent(&n.path, &alias)?;
        } else {
            let bindings = db::bindings(&self.db.lock(), &n.id)?;
            for (a, id) in bindings {
                let par = self.physical_parent(parent(&n.path), &a)?;
                let old = db::object(&self.db.lock(), &a, &id)?.context("folder binding lost")?;
                if old.name == n.name() && old.parent() == par {
                    continue;
                }
                let t = Target {
                    alias: a.clone(),
                    id,
                    name: n.name().to_string(),
                    parent: par,
                    pool: self.cfg.pool.clone(),
                    node: n.id.clone(),
                    version: old.version,
                    existing: true,
                    directory: true,
                };
                let o = self.drive.put(&t, None, "", &|_, _| Ok(()))?;
                db::put_object(&self.db.lock(), &a, &o, "local")?;
            }
        }
        let c = self.db.lock();
        let mut current = db::node(&c, &n.id)?;
        if current.generation == n.generation {
            current.state = "clean".into();
            db::save(&c, &current)?;
        }
        Ok(())
    }
    fn reserve(&self, n: &Node, size: u64, forced: Option<&str>) -> Result<Upload> {
        {
            let c = self.db.lock();
            if let Some(mut u) = upload(&c, &n.id)? {
                let a = db::account(&c, &u.account)?;
                ensure!(
                    a.active() && a.status != "readonly",
                    "account needs attention"
                );
                if u.generation != n.generation {
                    u.session.clear();
                    c.execute(
                        "UPDATE uploads SET bytes=?,session=NULL,generation=?,done=0 WHERE node=?",
                        params![size as i64, n.generation as i64, n.id],
                    )?;
                }
                return Ok(u);
            }
        }
        let existing = !n.remote.is_empty() && forced.is_none();
        let accounts = db::accounts(&self.db.lock())?;
        let alias = if existing {
            n.account.to_owned()
        } else if let Some(a) = forced {
            a.into()
        } else {
            choose(&accounts, &n.account, size)?.alias.clone()
        };
        if size >= 64 * MIB {
            self.quota(&alias)?;
        }
        let remote = if existing {
            n.remote.clone()
        } else {
            self.drive.generate(&alias)?
        };
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let a = db::account(&tx, &alias)?;
        let old = if existing {
            db::object(&tx, &alias, &remote)?.map_or(0, |o| o.size())
        } else {
            0
        };
        let needed = size.saturating_sub(old);
        ensure!(
            (a.eligible()
                || existing && a.status == "draining"
                || existing && a.status == "full" && needed == 0)
                && a.available() >= needed,
            "target account unavailable or insufficient free space"
        );
        let count:i64=tx.query_row("SELECT count(*) FROM uploads WHERE account=? AND node IN (SELECT id FROM nodes WHERE state='uploading')",[&alias],|r|r.get(0))?;
        ensure!(
            count < 2,
            "retry: two transfers already running for this account"
        );
        tx.execute(
            "INSERT INTO uploads(node,account,bytes,remote,generation) VALUES(?,?,?,?,?)",
            params![n.id, alias, needed as i64, remote, n.generation as i64],
        )?;
        if n.state == "dirty" {
            let mut current = db::node(&tx, &n.id)?;
            ensure!(
                current.generation == n.generation,
                "local generation changed"
            );
            current.state = "uploading".into();
            db::save(&tx, &current)?;
        }
        tx.commit()?;
        Ok(Upload {
            account: alias,
            id: remote,
            session: String::new(),
            generation: n.generation,
        })
    }
    fn push(&self, n: &Node) -> Result<()> {
        let ticket: Option<String> = self
            .db
            .lock()
            .query_row("SELECT task FROM tickets WHERE node=?", [&n.id], |r| {
                r.get(0)
            })
            .optional()?;
        let detail: serde_json::Value = match ticket {
            Some(s) => serde_json::from_str(&s)?,
            None => serde_json::Value::Null,
        };
        let forced = detail["target"].as_str();
        let import = detail["source"].as_str().map(Path::new);
        let snapshot = self
            .cfg
            .cache
            .join("staging")
            .join(format!("{}-{}", n.id, n.generation));
        let body = if n.state == "rename" {
            None
        } else if let Some(path) = import {
            Some(path.to_owned())
        } else if n.state == "migrate" {
            None
        } else {
            let _guard = self.writes[bucket(&n.id)].lock();
            ensure!(
                self.get(&n.id)?.generation == n.generation,
                "local generation changed"
            );
            let dirty = self.dirty(&n.id);
            ensure!(
                dirty.metadata()?.len() == n.size,
                "conflict: local content length changed"
            );
            self.space(n.size)?;
            fs::copy(dirty, &snapshot)?;
            Some(snapshot.clone())
        };
        let result = self.submit(n, &detail, body.as_deref(), forced);
        if snapshot.exists() {
            unlink(&snapshot)?;
        }
        result
    }
    fn submit(
        &self,
        n: &Node,
        detail: &serde_json::Value,
        body: Option<&Path>,
        forced: Option<&str>,
    ) -> Result<()> {
        let u = self.reserve(n, n.size, forced)?;
        let a = &u.account;
        let par = self.physical_parent(parent(&n.path), a)?;
        let t = Target {
            alias: a.clone(),
            id: u.id.clone(),
            name: n.name().into(),
            parent: par,
            pool: self.cfg.pool.clone(),
            node: n.id.clone(),
            existing: !n.remote.is_empty() && forced.is_none(),
            version: n.version.clone(),
            directory: false,
        };
        let digest = if let Some(p) = body {
            ensure!(
                p.metadata()?.len() == n.size,
                "conflict: source size changed"
            );
            let digest = hash_file(p)?;
            if let Some(saved) = detail["hash"].as_str() {
                ensure!(digest == saved, "conflict: import source changed")
            }
            digest
        } else {
            String::new()
        };
        let mut recovered = None;
        if let Some(previous) = self.drive.stat(a, &u.id)? {
            if previous.property("node") == n.id
                && !previous.trashed
                && previous.parent() == t.parent
                && previous.name == t.name
                && ((!digest.is_empty() && previous.sha256_checksum == digest)
                    || n.state == "rename"
                    || n.state == "migrate")
            {
                recovered = Some(previous);
            } else if t.existing {
                t.check(&previous)?;
            } else {
                bail!("conflict: reserved file already exists with different content")
            }
        } else if t.existing {
            bail!("conflict: original file removed")
        }
        let progress = |secret: &str, done: u64| -> Result<()> {
            let enc = if secret.is_empty() {
                None
            } else {
                Some(crypt(secret.as_bytes(), true)?)
            };
            self.db.lock().execute(
                "UPDATE uploads SET session=?,done=? WHERE node=?",
                params![enc, done as i64, n.id],
            )?;
            ensure!(
                self.online() && !self.stop.load(std::sync::atomic::Ordering::Relaxed),
                "retry: transfer suspended"
            );
            Ok(())
        };
        let mut staged = None;
        let mut expected = digest;
        let obj = if let Some(o) = recovered {
            o
        } else if n.state == "migrate" {
            let old = self
                .drive
                .stat(&n.account, &n.remote)?
                .context("conflict: migration source removed")?;
            ensure!(
                old.version == n.version,
                "conflict: migration source changed"
            );
            expected = old.sha256_checksum;
            if self
                .drive
                .stat(a, &n.remote)?
                .is_some_and(|s| s.capabilities.can_copy)
            {
                self.drive.copy(a, &n.remote, &t)?
            } else {
                ensure!(
                    old.capabilities.can_download,
                    "denied: download unavailable"
                );
                self.space(n.size)?;
                let mut f = tempfile::NamedTempFile::new_in(self.cfg.cache.join("staging"))?;
                self.copy_content(n, f.as_file_mut())?;
                expected = hash_file(f.path())?;
                let obj = self.drive.put(&t, Some(f.path()), &u.session, &progress)?;
                staged = Some(f);
                obj
            }
        } else {
            self.drive.put(&t, body, &u.session, &progress)?
        };
        ensure!(
            obj.id == t.id
                && obj.parent() == t.parent
                && obj.property("node") == n.id
                && !obj.trashed,
            "conflict: unexpected upload result"
        );
        if !expected.is_empty() {
            verify(&obj, n.size, &expected)?;
        }
        if let Some(p) = body
            && n.state == "import"
        {
            ensure!(
                hash_file(p)? == expected,
                "conflict: source changed during transfer"
            );
        }
        let _guard = self.writes[bucket(&n.id)].lock();
        let mut updated = self.get(&n.id)?;
        let same = updated.generation == n.generation;
        updated.account = a.clone();
        updated.remote = obj.id.clone();
        updated.version = obj.version.clone();
        updated.mime = obj.mime_type.clone();
        updated.link = obj.web_view_link.clone();
        if same {
            updated.state = "clean".into();
            updated.message.clear();
        }
        if same
            && let Some(p) = body.or_else(|| staged.as_ref().map(|f| f.path()))
            && (n.size <= self.cfg.cache_max || n.pinned)
        {
            self.cache_upload(&updated, p)?;
        }
        {
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            if n.state == "migrate" {
                tx.execute("DELETE FROM bindings WHERE node=?", [&n.id])?;
            }
            db::put_object(&tx, a, &obj, "local")?;
            db::bind(&tx, &n.id, a, &obj.id)?;
            let reserved: i64 =
                tx.query_row("SELECT bytes FROM uploads WHERE node=?", [&n.id], |r| {
                    r.get(0)
                })?;
            let mut account = db::account(&tx, a)?;
            account.used = account.used.saturating_add(reserved as u64);
            db::put_account(&tx, &account)?;
            db::save(&tx, &updated)?;
            tx.execute("DELETE FROM uploads WHERE node=?", [&n.id])?;
            tx.execute("DELETE FROM tickets WHERE node=?", [&n.id])?;
            db::record(&tx, &n.id, "committed", a)?;
            if n.remote.is_empty() && a != &n.account && parent(&n.path) != "/" {
                let mut folder = db::resolve(&tx, parent(&n.path))?;
                folder.account = a.clone();
                db::save(&tx, &folder)?;
            }
            tx.commit()?;
        }
        if same && n.state == "dirty" {
            unlink(&self.dirty(&n.id))?;
        }
        if n.state == "migrate" && detail["trash_source"] == true {
            let source = self
                .drive
                .stat(&n.account, &n.remote)?
                .context("source no longer present")?;
            if source.version == n.version && source.capabilities.can_trash {
                self.drive.trash(&n.account, &n.remote, true)?;
            } else {
                db::record(
                    &self.db.lock(),
                    &n.id,
                    "source-retained",
                    "changed or not trashable",
                )?;
            }
        }
        Ok(())
    }
    fn cache_upload(&self, n: &Node, path: &Path) -> Result<()> {
        let mut f = File::open(path)?;
        for part in 0..n.size.div_ceil(BLOCK) {
            let len = BLOCK.min(n.size - part * BLOCK);
            if fs2::available_space(&self.cfg.cache)? < self.cfg.min_free + len {
                ensure!(!n.pinned, "not enough space for pinned copy");
                break;
            }
            let mut data = vec![0; len as usize];
            f.read_exact(&mut data)?;
            persist(&self.cache_file(n, part), &data)?;
            self.db.lock().execute(
                "INSERT OR REPLACE INTO blocks VALUES(?,?,?,?,?)",
                params![n.id, n.version, part as i64, len as i64, now()],
            )?;
        }
        Ok(())
    }
    fn recycle(&self, n: &Node, trash: bool) -> Result<()> {
        let mut all = db::bindings(&self.db.lock(), &n.id)?;
        if all.is_empty() && !n.remote.is_empty() {
            all.push((n.account.clone(), n.remote.clone()));
        }
        let mut version = n.version.clone();
        for (a, id) in all {
            let old = self
                .drive
                .stat(&a, &id)?
                .context("conflict: object missing")?;
            if old.trashed == trash {
                version = old.version;
                continue;
            }
            ensure!(
                old.is_app_authorized && old.owned_by_me && (!trash || old.capabilities.can_trash),
                "denied: item not trashable"
            );
            if !n.dir {
                ensure!(
                    old.version == n.version,
                    "conflict: source changed before trash operation"
                );
            }
            let o = self.drive.trash(&a, &id, trash)?;
            if n.account == a {
                version = o.version.clone();
            }
            db::put_object(&self.db.lock(), &a, &o, "local")?;
            db::bind(&self.db.lock(), &n.id, &a, &id)?;
        }
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut updated = db::node(&tx, &n.id)?;
        updated.version = version;
        updated.state = if trash {
            "trashed"
        } else if self.dirty(&n.id).exists() {
            "dirty"
        } else if n.dir && n.remote.is_empty() {
            "mkdir"
        } else {
            "clean"
        }
        .into();
        updated.deleted = trash;
        db::save(&tx, &updated)?;
        tx.execute("DELETE FROM uploads WHERE node=?", [&n.id])?;
        db::record(&tx, &n.id, &updated.state, "")?;
        tx.commit()?;
        Ok(())
    }
    pub fn restore(&self, id: &str) -> Result<()> {
        let c = self.db.lock();
        let mut n = db::node(&c, id)?;
        ensure!(
            matches!(n.state.as_str(), "trashed" | "delete"),
            "not in the pool trash"
        );
        ensure!(
            db::lookup(&c, &n.path)?.is_none(),
            "destination already occupied"
        );
        ensure!(
            db::resolve(&c, parent(&n.path))?.dir,
            "restore parent directory first"
        );
        n.deleted = false;
        n.mark(if n.state == "delete" {
            if self.dirty(id).exists() {
                "dirty"
            } else if n.dir && n.remote.is_empty() {
                "mkdir"
            } else {
                "clean"
            }
        } else {
            "restore"
        });
        db::save(&c, &n)
    }
    pub fn migrate(&self, id: &str, target: &str, trash_source: bool) -> Result<()> {
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, id)?;
        n.writeable()?;
        ensure!(
            !n.dir && n.state == "clean" && !n.remote.is_empty(),
            "select a synced regular file"
        );
        let a = db::account(&tx, target)?;
        ensure!(
            a.alias != n.account && a.eligible() && a.available() >= n.size,
            "select another account with sufficient space"
        );
        n.mark("migrate");
        tx.execute(
            "INSERT INTO tickets VALUES(?,?)",
            params![
                id,
                serde_json::json!({"target":a.alias,"trash_source":trash_source}).to_string()
            ],
        )?;
        db::save(&tx, &n)?;
        tx.commit()?;
        Ok(())
    }
    pub fn import(&self, source: &Path, dest: &str) -> Result<Node> {
        ensure!(
            source.is_absolute() && source.is_file(),
            "select an existing absolute source file"
        );
        let cfg = &self.cfg;
        ensure!(
            !source
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with(&format!("{}:", cfg.letter)),
            "use copy inside the pool"
        );
        let digest = hash_file(source)?;
        let size = source.metadata()?.len();
        let n = self.create(dest, false)?;
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, &n.id)?;
        n.mark("import");
        n.size = size;
        tx.execute(
            "INSERT INTO tickets VALUES(?,?)",
            params![
                n.id,
                serde_json::json!({"source":source,"hash":digest}).to_string()
            ],
        )?;
        db::save(&tx, &n)?;
        tx.commit()?;
        unlink(&self.dirty(&n.id))?;
        Ok(n)
    }
}
