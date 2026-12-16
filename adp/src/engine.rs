//! Local namespace, synchronous Win32 mutations and durable staging.
//! Network operations must not hold the database lock.
use crate::{db, model::*, provider::Drive};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI64, Ordering},
};

struct Stage {
    file: File,
    direct: std::sync::OnceLock<Option<File>>,
    buffered: AtomicBool,
}
impl Stage {
    fn observe_direct_write(&self, elapsed: std::time::Duration) {
        // A stalled uncached write holds up the next WinFsp callback. Let the
        // Windows cache manager queue the rest of this batch. Flush still
        // drains both handles and the next batch can try direct I/O again.
        if elapsed >= std::time::Duration::from_millis(8) {
            self.buffered.store(true, Ordering::Relaxed);
        }
    }
    fn write_at(
        &self,
        offset: u64,
        buf: &[u8],
        path: impl FnOnce() -> PathBuf,
    ) -> std::io::Result<usize> {
        use std::os::windows::fs::{FileExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING;
        if buf.len() >= 128 * 1024
            && (offset | buf.len() as u64) & 4095 == 0
            && !self.buffered.load(Ordering::Relaxed)
        {
            // Only the writer for this node's bucket can initialise the handle.
            if self.direct.get().is_none() {
                let direct = match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(FILE_FLAG_NO_BUFFERING)
                    .open(path())
                {
                    Ok(f) => Some(f),
                    Err(e) if matches!(e.raw_os_error(), Some(50 | 87)) => None,
                    Err(e) => return Err(e),
                };
                let _ = self.direct.set(direct);
            }
            if let Some(Some(f)) = self.direct.get() {
                let start = std::time::Instant::now();
                match f.seek_write(buf, offset) {
                    Ok(n) => {
                        self.observe_direct_write(start.elapsed());
                        return Ok(n);
                    }
                    Err(e) if matches!(e.raw_os_error(), Some(50 | 87)) => {}
                    result => return result,
                }
            }
        }
        self.file.seek_write(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        if let Some(Some(f)) = self.direct.get() {
            f.sync_data()?;
        }
        self.file.sync_data()
    }
}

pub struct Engine {
    pub(crate) cfg: parking_lot::RwLock<Arc<Config>>,
    pub mount: crate::settings::Mount,
    pub owner: String,
    pub(crate) channel: crate::vault::Channel,
    pub service: bool,
    pub(crate) validation: Option<crate::validation::Trial>,
    pub storage: parking_lot::RwLock<()>,
    pub home: PathBuf,
    pub(crate) metrics: crate::metrics::Metrics,
    pub db: crate::database::Database,
    pub(crate) directory: crate::directory::Directory,
    pub(crate) names: Mutex<crate::search::Names>,
    recent_reads: Mutex<Vec<(String, i64)>>,
    pub drive: Arc<dyn Drive>,
    pub events: Arc<crate::events::Events>,
    pub(crate) task_cache: crate::center::TaskCache,
    pub(crate) traffic: Arc<crate::traffic::Monitor>,
    pub(crate) pin_wake: parking_lot::Condvar,
    pub(crate) copies: crate::center::Copies,
    pub online: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
    pub last_view: AtomicI64,
    pub(crate) handles: Mutex<HashMap<String, u32>>,
    space_budget: Mutex<Option<(std::time::Instant, PathBuf, u64, u64)>>,
    pub(crate) allocating: crate::cache_move::Allocating,
    staged: Mutex<HashMap<String, (Arc<Stage>, u64)>>,
    pub(crate) active: Mutex<HashSet<String>>,
    pub(crate) synchronizing: Mutex<HashSet<String>>,
    pub(crate) dirs: Mutex<()>,
    pub(crate) registration: Mutex<()>,
    pub(crate) blocks: Mutex<crate::cache::BlockLocks>,
    pub(crate) reports: Arc<crate::duplicates::Reports>,
    pub(crate) quotas: Mutex<crate::quota::Samples>,
    pub(crate) heat: Mutex<crate::cache::Heat>,
    pub(crate) prefetch: Mutex<std::collections::VecDeque<(String, u64)>>,
    pub(crate) readers: parking_lot::Condvar,
    pub(crate) writes: Vec<Mutex<()>>,
    pub(crate) changes: Mutex<crate::changes::Queue>,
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
    pub fn open(home: &Path, mut cfg: Config, drive: Arc<dyn Drive>) -> Result<Self> {
        let validation = crate::validation::Trial::load(home)?;
        if let Some(letter) = validation.as_ref().and_then(|t| t.test_letter) {
            ensure!(letter != cfg.letter, "use a different validation drive");
            cfg.letter = letter;
            cfg.auto_mount = true;
            cfg.access.clear();
        }
        cfg.validate()?;
        fs::create_dir_all(home.join("metadata"))?;
        for k in ["dirty", "clean", "staging", "thumbnails", "recovery"] {
            fs::create_dir_all(cfg.cache.join(k))?;
        }
        fs::create_dir_all(home.join("bridge"))?;
        let c = db::open(&home.join("metadata/pool.db"))?;
        crate::directory::watch(&c)?;
        let online = Arc::new(AtomicBool::new(!home.join("handoff.pending").exists()));
        let stop = Arc::new(AtomicBool::new(false));
        let events = Arc::new(crate::events::Events::default());
        let traffic =
            crate::traffic::Monitor::load(&c, online.clone(), stop.clone(), events.clone())?;
        let pool = Self {
            owner: crate::security::owner(home)?,
            service: home.join("service.json").is_file(),
            validation,
            storage: Default::default(),
            mount: Default::default(),
            channel: Default::default(),
            cfg: parking_lot::RwLock::new(Arc::new(cfg)),
            home: home.to_owned(),
            metrics: Default::default(),
            db: crate::database::Database::new(c),
            directory: Default::default(),
            names: Mutex::default(),
            recent_reads: Mutex::default(),
            drive,
            events,
            task_cache: Default::default(),
            online,
            stop,
            traffic,
            pin_wake: Default::default(),
            copies: Default::default(),
            last_view: AtomicI64::new(0),
            handles: Mutex::default(),
            space_budget: Mutex::default(),
            allocating: Default::default(),
            staged: Mutex::default(),
            active: Mutex::default(),
            synchronizing: Mutex::default(),
            dirs: Mutex::default(),
            registration: Mutex::default(),
            blocks: Mutex::default(),
            reports: Default::default(),
            quotas: Mutex::default(),
            heat: Mutex::default(),
            prefetch: Mutex::default(),
            readers: parking_lot::Condvar::new(),
            writes: (0..127).map(|_| Mutex::new(())).collect(),
            changes: Mutex::default(),
        };
        // The installer may restore the closed pre-upgrade index only until
        // recovery can change the cache or any writer can reach this engine.
        crate::cache::unlink(&home.join("metadata/upgrade.pending"))?;
        pool.recover()?;
        Ok(pool)
    }
    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().clone()
    }
    pub fn online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }
    pub fn notify(&self, path: &str) {
        self.announce(&[crate::changes::Change::modified(path, 0x1f)]);
    }
    pub fn dirty(&self, id: &str) -> PathBuf {
        self.config().cache.join("dirty").join(id)
    }
    pub fn cache_file(&self, n: &Node, part: u64) -> PathBuf {
        self.config()
            .cache
            .join("clean")
            .join(format!("{}-{}-{part}", n.id, stable(&n.version)))
    }
    fn recover(&self) -> Result<()> {
        let c = self.db.lock();
        c.execute(
            "UPDATE transfer_members SET state='queued' WHERE kind='pin' AND state='running'",
            [],
        )?;
        self.recover_frozen(&c)?;
        self.recover_pins(&c)?;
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
        let _stat = self.metrics.space(additional);
        // NTFS free-space queries can serialize behind paging I/O. Spend a small
        // budget across writers, invalidated on volume or reserve changes. Close
        // to the safety limit every extension still checks the live volume.
        const WINDOW: u64 = 64 * 1024 * 1024;
        let cfg = self.config();
        let mut budget = self.space_budget.lock();
        if let Some((time, path, reserve, bytes)) = budget.as_mut()
            && time.elapsed() < std::time::Duration::from_millis(150)
            && *path == cfg.cache
            && *reserve == cfg.min_free
            && *bytes >= additional
        {
            *bytes -= additional;
            return Ok(());
        }
        *budget = None;
        let required = cfg.min_free.saturating_add(additional);
        let free = fs2::available_space(&cfg.cache)?;
        if free < required {
            drop(budget);
            self.evict(required - free)?;
            ensure!(
                fs2::available_space(&cfg.cache)? >= required,
                std::io::Error::from_raw_os_error(112)
            );
        } else if free - required >= 2 * WINDOW {
            *budget = Some((
                std::time::Instant::now(),
                cfg.cache.clone(),
                cfg.min_free,
                WINDOW,
            ));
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
                if h.is_empty() {
                    self.mount.drained.notify_all();
                }
            }
        }
    }
    pub fn stat(&self, path: &str) -> Result<Node> {
        self.stat_at(&self.db.at("lookup"), path)
    }
    pub(crate) fn stat_at(&self, c: &rusqlite::Connection, path: &str) -> Result<Node> {
        let mut n = db::resolve(c, &self.config().path(path)?)?;
        if let Some((_, size)) = self.staged.lock().get(&n.id) {
            n.size = *size;
        }
        Ok(n)
    }
    pub fn get(&self, id: &str) -> Result<Node> {
        let _stat = self.metrics.node(0);
        let mut n = db::node(&self.db.at("node"), id)?;
        if let Some((_, size)) = self.staged.lock().get(id) {
            n.size = *size
        }
        Ok(n)
    }
    pub fn list(&self, path: &str) -> Result<Vec<Node>> {
        let _stat = self.metrics.listing(0);
        self.last_view.store(now(), Ordering::Relaxed);
        let c = self.db.lock();
        let n = db::resolve(&c, &self.config().path(path)?)?;
        ensure!(n.dir, io(ErrorKind::NotADirectory));
        let mut list = db::list(&c, &n.path)?;
        if n.id == ROOT && !self.config().show_accounts {
            list.retain(|entry| entry.id != ACCOUNTS);
        }
        Ok(list)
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
        self.create_input(
            input,
            dir,
            import,
            staged,
            None,
            crate::changes::Origin::Service,
        )
    }
    pub(crate) fn create_input(
        &self,
        input: &str,
        dir: bool,
        import: Option<(&Path, u64, &str)>,
        staged: Option<tempfile::NamedTempFile>,
        archive: Option<&str>,
        origin: crate::changes::Origin,
    ) -> Result<Node> {
        let path = self.config().path(input)?;
        self.permit_write(&path)?;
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
        if let Some(id) = archive {
            ensure!(par.id == id, "archive root changed before delivery");
        } else {
            db::ordinary(&tx, &path)?;
        }
        ensure!(par.dir, io(ErrorKind::NotADirectory));
        ensure!(!par.readonly, io(ErrorKind::PermissionDenied));
        let mut n = Node::new(&child(&par.path, leaf(&path)), dir);
        let accounts = db::accounts(&tx)?;
        let policy = &self.config().placement;
        let preferred = crate::accounts::preference(&tx, &par, policy)?;
        let estimate = match staged.as_ref() {
            Some(file) => file.as_file().metadata()?.len(),
            None => import.map_or(0, |(_, size, _)| size),
        };
        n.account = choose_by(&accounts, &preferred, estimate, policy)
            .or_else(|e| {
                // Offline staging is allowed while awaiting a fresh quota. Final
                // placement is still re-evaluated inside reserve().
                accounts
                    .iter()
                    .filter(|m| {
                        m.policy.is_empty()
                            && !matches!(m.status.as_str(), "auth" | "disabled" | "paused")
                    })
                    .max_by_key(|m| (m.alias == preferred, m.primary, m.available()))
                    .ok_or(e)
            })?
            .alias
            .clone();
        n.pinned = par.pinned;
        let explicit_import = import.is_some() || staged.is_some();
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
        if explicit_import {
            // A brokered import and its durable transfer share one commit.
            tx.execute(
                "INSERT INTO transfer_members(batch,title,node,kind,generation,version,state,created)
                 VALUES(?,?,?,'upload',?,?,'queued',?)",
                params![uuid(),n.name(), n.id, n.generation as i64, n.version, now()],
            )?;
        }
        db::record(&tx, &n.id, "create", "")?;
        tx.commit()?;
        if origin == crate::changes::Origin::Kernel {
            self.path_event(&n.path)
        } else {
            self.announce(&[crate::changes::Change::name(&n.path, n.dir, 1)])
        }
        Ok(n)
    }
    pub fn confirm_delete(&self, id: &str) -> Result<()> {
        let c = self.db.lock();
        let n = db::node(&c, id)?;
        self.permit_write(&n.path)?;
        db::ordinary(&c, &n.path)?;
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
        self.delete_if_current(id, None, crate::changes::Origin::Service)
    }
    pub(crate) fn delete_if_current(
        &self,
        id: &str,
        expected: Option<&Node>,
        origin: crate::changes::Origin,
    ) -> Result<()> {
        let _guard = self.writes[bucket(id)].lock();
        self.commit_staged(id)?;
        self.confirm_delete(id)?;
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, id)?;
        Self::check_expected(&n, expected)?;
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
        crate::mutation::plan(&tx, &n, &n.path, "delete")?;
        db::save(&tx, &n)?;
        db::record(&tx, id, "delete", &n.path)?;
        tx.commit()?;
        if origin == crate::changes::Origin::Kernel {
            self.path_event(&n.path)
        } else {
            self.announce(&[crate::changes::Change::name(&n.path, n.dir, 2)])
        }
        Ok(())
    }
    fn check_expected(n: &Node, expected: Option<&Node>) -> Result<()> {
        if let Some(old) = expected {
            ensure!(
                n.generation == old.generation
                    && n.version == old.version
                    && n.path == old.path
                    && n.remote == old.remote
                    && n.account == old.account
                    && n.state == "clean"
                    && !n.deleted,
                "cloud target changed"
            );
        }
        Ok(())
    }
    pub fn rename(&self, id: &str, input: &str, replace: bool) -> Result<Node> {
        self.rename_if_current(id, input, replace, None, crate::changes::Origin::Service)
    }
    pub(crate) fn rename_if_current(
        &self,
        id: &str,
        input: &str,
        replace: bool,
        expected: Option<&Node>,
        origin: crate::changes::Origin,
    ) -> Result<Node> {
        let _guard = self.writes[bucket(id)].lock();
        self.commit_staged(id)?;
        let path = self.config().path(input)?;
        self.permit_write(&path)?;
        ensure!(
            !source(&path) && path != "/",
            io(ErrorKind::PermissionDenied)
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut n = db::node(&tx, id)?;
        Self::check_expected(&n, expected)?;
        self.permit_write(&n.path)?;
        db::ordinary(&tx, &n.path)?;
        db::ordinary(&tx, &path)?;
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
        if n.dir && n.state == "rename" {
            crate::mutation::plan(&tx, &n, &old, "rename")?;
        }
        db::record(&tx, id, "rename", &old)?;
        tx.commit()?;
        if origin == crate::changes::Origin::Kernel {
            self.path_event(&old);
            self.path_event(&dest);
        } else {
            self.announce_move(&old, &dest, n.dir);
        }
        Ok(n)
    }
    pub fn basic(&self, id: &str, attributes: u32, creation: i64, modified: i64) -> Result<Node> {
        let c = self.db.lock();
        let mut n = db::node(&c, id)?;
        self.permit_write(&n.path)?;
        db::ordinary(&c, &n.path)?;
        db::writable(&c, &n)?;
        // Overwrite truncates before applying attributes. WinFsp uses this
        // returned EOF to decide whether the next cached write needs to extend.
        if let Some((_, size)) = self.staged.lock().get(id) {
            n.size = *size;
        }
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
    /// A first partial edit needs a recoverable full base. With no reusable
    /// blocks, download straight into the unpublished working file. Never
    /// publish a partial, stale or corrupt base as the user's dirty generation.
    fn stage_base(&self, n: &Node, temp: &mut tempfile::NamedTempFile) -> Result<()> {
        if n.state == "clean"
            && !n.pinned
            && n.size > BLOCK
            && !n.remote.is_empty()
            && self.online()
            && self.cache_bytes(n)? == 0
        {
            let object = db::object(&self.db.lock(), &n.account, &n.remote)?;
            if let Some(o) = object
                && o.sha256_checksum.len() == 64
            {
                ensure!(
                    o.id == n.remote
                        && o.size() == n.size
                        && !o.trashed
                        && o.matches_version(&n.version),
                    "file changed before staging"
                );
                ensure!(
                    db::account(&self.db.lock(), &n.account)?.active(),
                    "account paused or needs sign-in"
                );
                let _stat = self.metrics.download(n.size);
                self.traffic.run(crate::traffic::Lane::Foreground, n, || {
                    self.drive.download_full(&n.account, &o, temp.as_file_mut())
                })?;
                ensure!(
                    temp.as_file().metadata()?.len() == n.size
                        && crate::provider::hash_file(temp.path())?
                            .eq_ignore_ascii_case(&o.sha256_checksum),
                    "incomplete or corrupt base for partial write"
                );
                let after = self
                    .drive
                    .stat(&n.account, &n.remote)?
                    .context("remote file no longer available")?;
                ensure!(
                    !after.trashed
                        && after.matches_version(&n.version)
                        && after.sha256_checksum == o.sha256_checksum,
                    "file changed during staging"
                );
                return Ok(());
            }
        }
        self.copy_content(n, temp.as_file_mut())
    }
    pub(crate) fn has_staged(&self, id: &str) -> bool {
        self.staged.lock().contains_key(id)
    }
    fn stage(&self, n: &Node, truncate: bool, growth: u64) -> Result<File> {
        ensure!(!n.dir, io(ErrorKind::IsADirectory));
        self.permit_write(&n.path)?;
        {
            let c = self.db.lock();
            db::ordinary(&c, &n.path)?;
            db::writable(&c, n)?;
        }
        let path = self.dirty(&n.id);
        let create = !path.exists() || matches!(n.state.as_str(), "clean" | "rename");
        let base = if create && !truncate { n.size } else { 0 };
        self.space(base.saturating_add(growth))?;
        if create {
            let mut temp = tempfile::NamedTempFile::new_in(self.config().cache.join("dirty"))?;
            if base > 0 {
                let _copy = self.allocating.track(temp.path(), base);
                let frozen = self.frozen(&n.id);
                if n.state != "clean" && frozen.try_exists()? {
                    let _span = self.metrics.detach(n.size);
                    let copied = std::io::copy(&mut File::open(frozen)?, temp.as_file_mut())?;
                    ensure!(copied == n.size, "incomplete working copy");
                } else {
                    self.stage_base(n, &mut temp)?;
                }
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
    /// Windows issues many small paging writes for one application save. The
    /// first dirty generation is committed before any bytes change. The actual
    /// length remains recoverable from the staging file even before Flush.
    fn stage_open(&self, n: &Node, truncate: bool, growth: u64) -> Result<Arc<Stage>> {
        let open = self.staged.lock().get(&n.id).map(|(file, _)| file.clone());
        if let Some(file) = open {
            self.space(growth)?;
            return Ok(file);
        }
        let f = Arc::new(Stage {
            file: self.stage(n, truncate, growth)?,
            direct: Default::default(),
            buffered: AtomicBool::new(false),
        });
        if n.state == "dirty" {
            // Invalidate any resumable upload for the previous generation.
            self.finish_write(&n.id, n.size)?;
        }
        Ok(f)
    }
    pub fn write_open(
        &self,
        id: &str,
        mut offset: u64,
        bytes: &[u8],
        append: bool,
        constrained: bool,
    ) -> Result<(usize, Node)> {
        let _stat = self.metrics.write(bytes.len() as u64);
        let _guard = self.writes[bucket(id)].lock();
        let mut n = self.get(id)?;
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
            .filter(|&v| v <= i64::MAX as u64)
            .context("write beyond volume limit")?;
        let f = self.stage_open(&n, false, end.saturating_sub(n.size))?;
        let _timer = self.metrics.stage_write(count as u64);
        if (count | offset as usize) & 4095 == 0 {
            let _span = self.metrics.aligned(count as u64);
        }
        let wrote = f.write_at(offset, &bytes[..count], || self.dirty(id))?;
        ensure!(wrote != 0, io(ErrorKind::WriteZero));
        n.size = n.size.max(offset + wrote as u64);
        self.staged.lock().insert(id.to_owned(), (f, n.size));
        n.modified = now();
        Ok((wrote, n))
    }
    pub fn resize_open(&self, id: &str, size: u64) -> Result<Node> {
        let _stat = self.metrics.resize(0);
        let _guard = self.writes[bucket(id)].lock();
        let mut n = self.get(id)?;
        let f = self.stage_open(&n, size == 0, size.saturating_sub(n.size))?;
        f.file.set_len(size)?;
        self.staged.lock().insert(id.to_owned(), (f, size));
        n.size = size;
        n.modified = now();
        Ok(n)
    }
    fn commit_staged(&self, id: &str) -> Result<()> {
        let staged = self.staged.lock().get(id).cloned();
        if let Some((f, size)) = staged {
            let timer = self.metrics.stage_flush(size);
            f.sync_data()?;
            drop(timer);
            self.finish_write(id, size)?;
        }
        self.staged.lock().remove(id);
        Ok(())
    }
    pub fn close_write(&self, id: &str) -> Result<()> {
        self.close_writer(id, None)
    }
    pub(crate) fn close_writer(&self, id: &str, writer: Option<u32>) -> Result<()> {
        let _guard = self.writes[bucket(id)].lock();
        self.commit_staged(id)?;
        if let Some(pid) = writer {
            self.copies.completed(pid, &self.get(id)?);
        }
        Ok(())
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
        let mut f = self.stage(&n, false, end.saturating_sub(n.size))?;
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(&bytes[..count])?;
        Ok((count, self.finish_write(id, f.metadata()?.len())?))
    }
    pub fn truncate(&self, id: &str, size: u64) -> Result<Node> {
        let _guard = self.writes[bucket(id)].lock();
        let n = self.get(id)?;
        let f = self.stage(&n, size == 0, size.saturating_sub(n.size))?;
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
        if self.staged.lock().contains_key(id) {
            return self.commit_staged(id);
        }
        let p = self.dirty(id);
        if p.try_exists()? {
            OpenOptions::new().write(true).open(p)?.sync_all()?;
        }
        Ok(())
    }
    pub fn flush_all(&self) -> Result<()> {
        let ids: Vec<_> = self.staged.lock().keys().cloned().collect();
        for id in ids {
            self.close_write(&id)?;
        }
        for entry in fs::read_dir(self.config().cache.join("dirty"))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                // The uploader can be copying or retiring this file. Recheck it
                // under the same per-node lock as snapshot creation and removal.
                self.flush(
                    entry
                        .file_name()
                        .to_str()
                        .context("invalid dirty file name")?,
                )?;
            }
        }
        self.flush_recents()
    }

    // A thumbnail grid opens hundreds of files in a fraction of a second.
    // Batch only access history. File contents, versions and queue changes
    // keep their existing durability and never depend on this buffer.
    fn note_read(&self, id: &str) -> Result<()> {
        let mut pending = self.recent_reads.lock();
        if pending.len() == 128 {
            self.persist_recents(&mut pending)?;
        }
        pending.push((id.to_owned(), now()));
        Ok(())
    }

    pub fn flush_recents(&self) -> Result<()> {
        self.persist_recents(&mut self.recent_reads.lock())
    }

    fn persist_recents(&self, pending: &mut Vec<(String, i64)>) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut c = self.db.at("recents");
        let tx = c.transaction()?;
        {
            let mut touch = tx.prepare_cached(
                "INSERT INTO recents VALUES(?,?) ON CONFLICT(node) DO UPDATE
                 SET touched=excluded.touched WHERE touched<excluded.touched-30000",
            )?;
            for (id, time) in pending.iter() {
                touch.execute(params![id, time])?;
            }
        }
        tx.commit()?;
        pending.clear();
        Ok(())
    }
    pub fn read(&self, id: &str, offset: u64, out: &mut [u8]) -> Result<usize> {
        self.read_open(id, offset, out, &crate::cache::OpenReads::new(false))
    }
    pub(crate) fn read_open(
        &self,
        id: &str,
        offset: u64,
        out: &mut [u8],
        reads: &crate::cache::OpenReads,
    ) -> Result<usize> {
        let _stat = self.metrics.read(out.len() as u64);
        let count = self.read_from(id, offset, out, reads)?;
        if offset == 0 && count != 0 {
            self.note_read(id)?;
        }
        Ok(count)
    }
    pub(crate) fn read_content(&self, id: &str, offset: u64, out: &mut [u8]) -> Result<usize> {
        self.read_from(id, offset, out, &crate::cache::OpenReads::default())
    }
    fn read_from(
        &self,
        id: &str,
        offset: u64,
        out: &mut [u8],
        reads: &crate::cache::OpenReads,
    ) -> Result<usize> {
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
        ) {
            if reads.staged(&n, &self.dirty(id), offset, &mut out[..size])?
                || reads.staged(&n, &self.frozen(id), offset, &mut out[..size])?
            {
                return Ok(size);
            }
            // Commit can move the file into the verified cache between
            // metadata lookup and CreateFile. Never fetch the former remote.
            let latest = self.get(id)?;
            if latest.generation == n.generation && latest.state == "clean" {
                self.read_blocks(&latest, offset, &mut out[..size], reads)?;
                return Ok(size);
            }
            ensure!(
                latest.generation == n.generation,
                "file changed during read"
            );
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
        self.read_blocks(&n, offset, &mut out[..size], reads)?;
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

#[cfg(test)]
#[test]
fn read_history_rolls_back_a_failed_batch_and_drains_on_shutdown() -> Result<()> {
    let (dir, drive, pool) = crate::lab_tests::lab(1)?;
    let a = pool.create("/a.png", false)?.id;
    let b = pool.create("/b.png", false)?.id;
    let c = pool.create("/c.png", false)?.id;
    let count = || {
        pool.db
            .lock()
            .query_row("SELECT count(*) FROM recents", [], |r| r.get::<_, i64>(0))
    };
    for _ in 0..127 {
        pool.note_read(&a)?;
    }
    pool.note_read(&b)?;
    assert_eq!(count()?, 0);

    // Fail after the first row has been inserted, as a failed commit would
    // otherwise lose all the earlier opens in this batch.
    pool.db.lock().execute_batch(
        "CREATE TEMP TRIGGER fail_recent BEFORE INSERT ON recents
         WHEN EXISTS(SELECT 1 FROM recents WHERE node<>NEW.node)
         BEGIN SELECT RAISE(ABORT,'history full'); END;",
    )?;
    assert!(
        pool.note_read(&c)
            .unwrap_err()
            .to_string()
            .contains("history full")
    );
    assert_eq!(count()?, 0);
    pool.db.lock().execute_batch("DROP TRIGGER fail_recent")?;
    pool.note_read(&c)?;
    assert_eq!(count()?, 2);

    pool.flush_all()?;
    let cfg = pool.config().as_ref().clone();
    drop(pool);
    let reopened = Engine::open(dir.path(), cfg, drive)?;
    let hits = reopened.search("recent:", 10, &AtomicBool::new(false))?;
    let ids: HashSet<_> = hits.into_iter().map(|hit| hit.id).collect();
    assert_eq!(ids, HashSet::from([a, b, c]));
    Ok(())
}

#[cfg(test)]
#[test]
fn stalled_direct_write_keeps_flush_and_restart_consistent() -> Result<()> {
    let (dir, drive, pool) = crate::lab_tests::lab(1)?;
    let id = pool.create("/large.bin", false)?.id;
    let bytes = vec![0x81; 256 * 1024 + 4096];
    let offset = bytes.as_ptr().align_offset(4096);
    let bulk = &bytes[offset..offset + 256 * 1024];
    assert_eq!(pool.write_open(&id, 0, bulk, false, false)?.0, bulk.len());
    {
        let stages = pool.staged.lock();
        let stage = &stages[&id].0;
        assert!(stage.direct.get().is_some());
        stage.observe_direct_write(std::time::Duration::from_millis(20));
        stage.observe_direct_write(std::time::Duration::ZERO);
        assert!(stage.buffered.load(Ordering::Relaxed));
    }
    let mut expected = bulk.to_vec();
    expected[65536..196608].fill(0x21);
    pool.write_open(&id, 65536, &expected[65536..196608], false, false)?;
    pool.write_open(&id, 0, b"tail", true, false)?;
    expected.extend_from_slice(b"tail");
    pool.flush(&id)?;
    assert!(!pool.has_staged(&id));
    let cfg = pool.config().as_ref().clone();
    drop(pool);
    let reopened = Engine::open(dir.path(), cfg, drive)?;
    let mut readback = vec![0; expected.len()];
    assert_eq!(reopened.read(&id, 0, &mut readback)?, expected.len());
    assert!(readback == expected);
    Ok(())
}
