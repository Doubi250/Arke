//! Local namespace, synchronous Win32 mutations and durable staging.
//! Network operations must not hold the database lock.
use crate::{db, model::*, provider::Drive};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI64, Ordering},
};

pub struct Engine {
    pub cfg: Config,
    pub home: PathBuf,
    pub db: Mutex<Connection>,
    pub(crate) names: Mutex<crate::search::Names>,
    pub drive: Arc<dyn Drive>,
    pub events: crate::events::Events,
    pub(crate) uploads: crate::limits::Uploads,
    pub online: AtomicBool,
    pub stop: AtomicBool,
    pub last_view: AtomicI64,
    pub(crate) handles: Mutex<HashMap<String, u32>>,
    pub(crate) active: Mutex<HashSet<String>>,
    pub(crate) synchronizing: Mutex<HashSet<String>>,
    pub(crate) dirs: Mutex<()>,
    pub(crate) registration: Mutex<()>,
    pub(crate) blocks: Vec<Mutex<()>>,
    pub(crate) prefetch: Mutex<std::collections::VecDeque<(String, u64)>>,
    pub(crate) readers: parking_lot::Condvar,
    pub(crate) writes: Vec<Mutex<()>>,
    pub(crate) changes: Mutex<Vec<String>>,
}
fn io(kind: ErrorKind) -> anyhow::Error {
    std::io::Error::from(kind).into()
}
pub fn bucket(id: &str) -> usize {
    (id.bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32))
        % 127) as usize
}
pub fn persist(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().context("path has no parent")?)?;
    f.write_all(bytes)?;
    f.as_file().sync_all()?;
    f.persist(path)?;
    Ok(())
}

impl Engine {
    pub fn open(home: &Path, cfg: Config, drive: Arc<dyn Drive>) -> Result<Self> {
        cfg.validate()?;
        fs::create_dir_all(home.join("metadata"))?;
        for k in ["dirty", "clean", "staging", "thumbnails", "recovery"] {
            fs::create_dir_all(cfg.cache.join(k))?;
        }
        let c = db::open(&home.join("metadata/pool.db"))?;
        let pool = Self {
            cfg,
            home: home.to_owned(),
            db: Mutex::new(c),
            names: Mutex::default(),
            drive,
            events: Default::default(),
            uploads: Default::default(),
            online: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            last_view: AtomicI64::new(0),
            handles: Mutex::default(),
            active: Mutex::default(),
            synchronizing: Mutex::default(),
            dirs: Mutex::default(),
            registration: Mutex::default(),
            blocks: (0..127).map(|_| Mutex::new(())).collect(),
            prefetch: Mutex::default(),
            readers: parking_lot::Condvar::new(),
            writes: (0..127).map(|_| Mutex::new(())).collect(),
            changes: Mutex::default(),
        };
        pool.recover()?;
        Ok(pool)
    }
    pub fn online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }
    pub fn notify(&self, path: &str) {
        self.events.publish(
            "change",
            serde_json::json!({"path":self.cfg.windows_path(path)}),
        );
        let mut events = self.changes.lock();
        if events.len() < 4096 {
            events.push(path.to_owned());
        }
    }
    pub fn dirty(&self, id: &str) -> PathBuf {
        self.cfg.cache.join("dirty").join(id)
    }
    pub fn cache_file(&self, n: &Node, part: u64) -> PathBuf {
        self.cfg
            .cache
            .join("clean")
            .join(format!("{}-{}-{part}", n.id, stable(&n.version)))
    }
    fn recover(&self) -> Result<()> {
        let c = self.db.lock();
        for mut n in db::many::<Node>(
            &c,
            "SELECT data FROM nodes WHERE state IN ('dirty','uploading')",
            [],
        )? {
            if n.dir {
                continue;
            }
            match self.dirty(&n.id).metadata() {
                Ok(meta) => {
                    n.size = meta.len();
                    n.state = "dirty".into();
                    db::save(&c, &n)?;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => db::set_error(
                    &c,
                    &n.id,
                    "conflict",
                    "missing local write data; remote unchanged",
                )?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    pub fn space(&self, additional: u64) -> Result<()> {
        if additional == 0 {
            return Ok(());
        }
        let required = self.cfg.min_free.saturating_add(additional);
        let free = fs2::available_space(&self.cfg.cache)?;
        if free < required {
            self.evict(required - free)?;
            ensure!(
                fs2::available_space(&self.cfg.cache)? >= required,
                std::io::Error::from_raw_os_error(112)
            );
        }
        Ok(())
    }
    pub fn hold(&self, id: &str) {
        *self.handles.lock().entry(id.to_owned()).or_default() += 1;
    }
    pub fn close(&self, id: &str) {
        let mut h = self.handles.lock();
        if let Some(n) = h.get_mut(id) {
            *n -= 1;
            if *n == 0 {
                h.remove(id);
            }
        }
    }
    pub fn stat(&self, path: &str) -> Result<Node> {
        db::resolve(&self.db.lock(), &self.cfg.path(path)?)
    }
    pub fn get(&self, id: &str) -> Result<Node> {
        db::node(&self.db.lock(), id)
    }
    pub fn list(&self, path: &str) -> Result<Vec<Node>> {
        self.last_view.store(now(), Ordering::Relaxed);
        let c = self.db.lock();
        let n = db::resolve(&c, &self.cfg.path(path)?)?;
        ensure!(n.dir, io(ErrorKind::NotADirectory));
        db::list(&c, &n.path)
    }
    pub fn create(&self, input: &str, dir: bool) -> Result<Node> {
        self.create_with(input, dir, None, None)
    }
    pub(crate) fn create_with(
        &self,
        input: &str,
        dir: bool,
        import: Option<(&Path, u64, &str)>,
        staged: Option<tempfile::NamedTempFile>,
    ) -> Result<Node> {
        let path = self.cfg.path(input)?;
        ensure!(
            !source(&path) && path != "/",
            io(ErrorKind::PermissionDenied)
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        ensure!(
            db::lookup(&tx, &path)?.is_none(),
            io(ErrorKind::AlreadyExists)
        );
        let par = db::resolve(&tx, parent(&path))?;
        ensure!(par.dir, io(ErrorKind::NotADirectory));
        ensure!(!par.readonly, io(ErrorKind::PermissionDenied));
        let mut n = Node::new(&child(&par.path, leaf(&path)), dir);
        n.account = db::accounts(&tx)?
            .into_iter()
            .filter(|a| a.policy.is_empty())
            .max_by_key(|a| (a.alias == par.account, a.primary, a.available()))
            .context("add or enable a writable account before writing")?
            .alias;
        n.pinned = par.pinned;
        if let Some((source, size, digest)) = import {
            n.mark("import");
            n.size = size;
            tx.execute(
                "INSERT INTO tickets VALUES(?,?)",
                params![
                    n.id,
                    serde_json::json!({"source":source,"hash":digest}).to_string()
                ],
            )?;
        } else {
            n.mark(if dir { "mkdir" } else { "dirty" });
            if let Some(temp) = staged {
                n.size = temp.as_file().metadata()?.len();
                temp.persist_noclobber(self.dirty(&n.id))?;
            } else if !dir {
                File::create_new(self.dirty(&n.id))?.sync_all()?;
            }
        }
        db::save(&tx, &n)?;
        db::record(&tx, &n.id, "create", "")?;
        tx.commit()?;
        self.notify(&n.path);
        Ok(n)
    }
    pub fn confirm_delete(&self, id: &str) -> Result<()> {
        let c = self.db.lock();
        let n = db::node(&c, id)?;
        db::writable(&c, &n)?;
        ensure!(
            !n.dir || db::list(&c, &n.path)?.is_empty(),
            std::io::Error::from_raw_os_error(145)
        );
        ensure!(
            !self.active.lock().contains(id),
            std::io::Error::from_raw_os_error(32)
        );
        Ok(())
    }
    pub fn delete(&self, id: &str) -> Result<()> {
        let _guard = self.writes[bucket(id)].lock();
        self.confirm_delete(id)?;
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, id)?;
        ensure!(
            !n.dir || db::list(&tx, &n.path)?.is_empty(),
            std::io::Error::from_raw_os_error(145)
        );
        ensure!(
            !self.active.lock().contains(id),
            std::io::Error::from_raw_os_error(32)
        );
        n.deleted = true;
        n.mark("delete");
        db::save(&tx, &n)?;
        db::record(&tx, id, "delete", &n.path)?;
        tx.commit()?;
        self.notify(&n.path);
        Ok(())
    }
    pub fn rename(&self, id: &str, input: &str, replace: bool) -> Result<Node> {
        let path = self.cfg.path(input)?;
        ensure!(
            !source(&path) && path != "/",
            io(ErrorKind::PermissionDenied)
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, id)?;
        db::writable(&tx, &n)?;
        let par = db::resolve(&tx, parent(&path))?;
        ensure!(par.dir && !par.readonly, io(ErrorKind::PermissionDenied));
        let dest = child(&par.path, leaf(&path));
        let old = n.path.clone();
        let busy = self.active.lock();
        ensure!(!busy.contains(id), std::io::Error::from_raw_os_error(32));
        if n.dir {
            for kid in db::descendants(&tx, &old)? {
                ensure!(
                    !kid.readonly && !busy.contains(&kid.id),
                    io(ErrorKind::PermissionDenied)
                );
            }
        }
        if let Some(mut target) = db::lookup(&tx, &dest)?
            && target.id != n.id
        {
            ensure!(replace, io(ErrorKind::AlreadyExists));
            db::writable(&tx, &target)?;
            ensure!(!target.dir && !n.dir, io(ErrorKind::PermissionDenied));
            ensure!(
                !busy.contains(&target.id),
                std::io::Error::from_raw_os_error(32)
            );
            // A staged Office save takes over the destination binding. Keep the old
            // content in the recovery area until the replacement has been committed.
            if n.remote.is_empty() && !target.remote.is_empty() {
                ensure!(n.state == "dirty", io(ErrorKind::PermissionDenied));
                n.account = target.account.clone();
                n.logical_id = target.logical_id().to_owned();
                n.created = target.created;
                n.remote = std::mem::take(&mut target.remote);
                n.version = target.version.clone();
                n.pinned = target.pinned;
                tx.execute(
                    "UPDATE bindings SET node=? WHERE node=?",
                    params![n.id, target.id],
                )?;
                tx.execute("DELETE FROM uploads WHERE node=?", [&target.id])?;
                target.mark("replaced");
            } else {
                if n.remote.is_empty() {
                    n.account = target.account.clone();
                }
                target.mark("delete");
            }
            target.deleted = true;
            db::save(&tx, &target)?;
            db::record(&tx, &target.id, "replace", id)?;
        }
        drop(busy);
        let state = match n.state.as_str() {
            "clean" => "rename",
            s => s,
        }
        .to_string();
        n.mark(&state);
        db::relocate(&tx, &mut n, &dest)?;
        db::record(&tx, id, "rename", &old)?;
        tx.commit()?;
        self.notify(&old);
        self.notify(&dest);
        Ok(n)
    }
    pub fn basic(&self, id: &str, attributes: u32, creation: i64, modified: i64) -> Result<Node> {
        let c = self.db.lock();
        let mut n = db::node(&c, id)?;
        db::writable(&c, &n)?;
        if attributes != u32::MAX {
            n.attr = attributes & (1 | 2 | 4 | 32 | 256 | 8192);
        }
        if creation > 0 {
            n.created = creation;
        }
        if modified > 0 {
            n.modified = modified;
        }
        db::save(&c, &n)?;
        Ok(n)
    }
    fn stage(&self, n: &Node, truncate: bool) -> Result<File> {
        ensure!(!n.dir, io(ErrorKind::IsADirectory));
        db::writable(&self.db.lock(), n)?;
        let path = self.dirty(&n.id);
        if !path.exists() || matches!(n.state.as_str(), "clean" | "rename") {
            let mut temp = tempfile::NamedTempFile::new_in(self.cfg.cache.join("dirty"))?;
            if !truncate && n.size > 0 {
                self.space(n.size)?;
                self.copy_content(n, temp.as_file_mut())?;
            }
            temp.as_file().sync_all()?;
            let c = self.db.lock();
            let mut current = db::node(&c, &n.id)?;
            ensure!(
                current.version == n.version
                    && current.generation == n.generation
                    && !current.deleted,
                "file changed before staging"
            );
            temp.persist(&path)?;
            current.mark("dirty");
            db::save(&c, &current)?;
        }
        Ok(OpenOptions::new().read(true).write(true).open(path)?)
    }
    pub fn write(
        &self,
        id: &str,
        mut offset: u64,
        bytes: &[u8],
        append: bool,
        constrained: bool,
    ) -> Result<(usize, Node)> {
        let _guard = self.writes[bucket(id)].lock();
        let n = self.get(id)?;
        if append {
            offset = n.size
        }
        let count = if constrained {
            bytes.len().min(n.size.saturating_sub(offset) as usize)
        } else {
            bytes.len()
        };
        if count == 0 {
            return Ok((0, n));
        }
        let end = offset
            .checked_add(count as u64)
            .context("write beyond volume limit")?;
        ensure!(end <= i64::MAX as u64, io(ErrorKind::InvalidInput));
        self.space(end.saturating_sub(n.size))?;
        let mut f = self.stage(&n, false)?;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(&bytes[..count])?;
        Ok((count, self.finish_write(id, f.metadata()?.len())?))
    }
    pub fn truncate(&self, id: &str, size: u64) -> Result<Node> {
        let _guard = self.writes[bucket(id)].lock();
        let n = self.get(id)?;
        self.space(size.saturating_sub(n.size))?;
        let f = self.stage(&n, size == 0)?;
        f.set_len(size)?;
        self.finish_write(id, size)
    }
    fn finish_write(&self, id: &str, size: u64) -> Result<Node> {
        let c = self.db.lock();
        let mut current = db::node(&c, id)?;
        ensure!(!current.deleted, io(ErrorKind::NotFound));
        current.size = size;
        current.modified = now();
        current.mark("dirty");
        db::save(&c, &current)?;
        self.events
            .publish("write", serde_json::json!({"id":id,"size":size}));
        Ok(current)
    }
    pub fn flush(&self, id: &str) -> Result<()> {
        let _guard = self.writes[bucket(id)].lock();
        let p = self.dirty(id);
        if p.exists() {
            OpenOptions::new().write(true).open(p)?.sync_all()?;
        }
        Ok(())
    }
    pub fn flush_all(&self) -> Result<()> {
        for f in fs::read_dir(self.cfg.cache.join("dirty"))? {
            let path = f?.path();
            if path.is_file() {
                OpenOptions::new().write(true).open(path)?.sync_all()?;
            }
        }
        Ok(())
    }
    fn note_read(&self, id: &str) -> Result<()> {
        self.db.lock().prepare_cached("INSERT INTO recents VALUES(?,?) ON CONFLICT(node) DO UPDATE SET touched=excluded.touched WHERE touched<excluded.touched-30000")?.execute(params![id,now()])?;
        Ok(())
    }
    pub fn read(&self, id: &str, offset: u64, out: &mut [u8]) -> Result<usize> {
        let count = self.read_content(id, offset, out)?;
        if offset == 0 && count != 0 {
            self.note_read(id)?;
        }
        Ok(count)
    }
    pub(crate) fn read_content(&self, id: &str, offset: u64, out: &mut [u8]) -> Result<usize> {
        let n = self.get(id)?;
        ensure!(n.state != "removed", io(ErrorKind::NotFound));
        ensure!(!n.dir, io(ErrorKind::IsADirectory));
        let size = out.len().min(n.size.saturating_sub(offset) as usize);
        if size == 0 {
            return Ok(0);
        }
        if n.virtual_doc() {
            let data = n.shortcut();
            out[..size].copy_from_slice(
                data.get(offset as usize..offset as usize + size)
                    .context("invalid shortcut length")?,
            );
            return Ok(size);
        }
        if matches!(
            n.state.as_str(),
            "dirty" | "uploading" | "conflict" | "retry" | "blocked" | "replaced"
        ) && self.dirty(id).is_file()
        {
            let mut f = File::open(self.dirty(id))?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut out[..size])?;
            return Ok(size);
        }
        if n.remote.is_empty()
            && let Some(path) = db::import_source(&self.db.lock(), id)?
        {
            let mut file = File::open(path)?;
            ensure!(
                file.metadata()?.len() == n.size,
                "import source size changed"
            );
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut out[..size])?;
            return Ok(size);
        }
        self.read_cached(&n, offset, &mut out[..size])?;
        Ok(size)
    }
    pub fn copy_content(&self, n: &Node, out: &mut File) -> Result<()> {
        let mut offset = 0;
        let mut buf = vec![0; BLOCK.min(n.size) as usize];
        while offset < n.size {
            let len = self.read_content(&n.id, offset, &mut buf)?;
            if len == 0 {
                bail!("file changed during copy")
            }
            out.write_all(&buf[..len])?;
            offset += len as u64;
        }
        let current = self.get(&n.id)?;
        ensure!(
            current.version == n.version && current.generation == n.generation,
            "file changed during copy"
        );
        Ok(())
    }
}
