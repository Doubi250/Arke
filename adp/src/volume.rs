//! WinFsp front end. One handle always follows a logical ID, never a mutable path.
use crate::{db, engine::Engine, model::*, security};
use rusqlite::Connection;
use std::{ffi::c_void, sync::Arc};
use winfsp::{
    FspError, Result, U16CStr,
    filesystem::*,
    host::{FileSystemHost, FileSystemParams, VolumeParams},
    notify::{Notifier, NotifyInfo, NotifyingFileSystemContext},
};

pub struct Volume {
    engine: Arc<Engine>,
    sd: Vec<u8>,
}
// WinFsp may retain cached file objects past Cleanup. Track them through
// Close separately so they do not hold up ordinary uploads and unmounts.
#[derive(Default)]
pub(crate) struct CachedReaders {
    open: parking_lot::Mutex<std::collections::HashMap<String, usize>>,
    released: parking_lot::Condvar,
}
impl CachedReaders {
    fn acquire(&self, c: &Connection, n: &Node, ready: bool) -> anyhow::Result<bool> {
        // A full pinned block is large enough to amortize a delayed Close.
        // Frequent small application saves must not wait for the kernel cache.
        if !(ready && n.state == "clean" && n.size >= BLOCK) && db::in_sync_folder(c, &n.path)? {
            return Ok(false);
        }
        *self.open.lock().entry(n.id.clone()).or_default() += 1;
        Ok(true)
    }
    fn release(&self, id: &str) {
        let mut readers = self.open.lock();
        let count = readers.get_mut(id).expect("cached file was opened");
        *count -= 1;
        if *count == 0 {
            readers.remove(id);
            self.released.notify_all();
        }
    }
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.open.lock().contains_key(id)
    }
    // A pre-binding or large pinned reader can outlive Cleanup. Never wait
    // with the DB or node write lock held. Recheck under the DB lock before saving.
    pub(crate) fn wait_released(&self, ids: &[&str]) {
        let mut readers = self.open.lock();
        self.released.wait_while_for(
            &mut readers,
            |open| ids.iter().any(|id| open.contains_key(*id)),
            std::time::Duration::from_secs(5),
        );
    }
}
impl Drop for Volume {
    fn drop(&mut self) {
        // Dismount can discard outstanding Close callbacks.
        let cache = &self.engine.mount.cached;
        cache.open.lock().clear();
        cache.released.notify_all();
    }
}

pub struct Handle {
    id: String,
    writer: Option<u32>,
    cached: bool,
    cleaned: std::sync::atomic::AtomicBool,
    dirs: parking_lot::Mutex<Option<Arc<DirBuffer>>>,
    last_read: std::sync::atomic::AtomicU64,
    prefetched: std::sync::atomic::AtomicU64,
    parts: u64,
    sequential: bool,
    reads: crate::cache::OpenReads,
}
fn status(e: anyhow::Error) -> FspError {
    #[cfg(test)]
    if std::env::var_os("ADP_TEST_LIVE").is_some() && !e.is::<std::io::Error>() {
        eprintln!("live volume error: {e}");
    }
    if let Ok(io) = e.downcast::<std::io::Error>() {
        return io.into();
    }
    FspError::WIN32(1117)
}
const EPOCH: u64 = 116444736000000000;
fn time(millis: i64) -> u64 {
    EPOCH.saturating_add_signed(millis.saturating_mul(10000))
}
fn unix(value: u64) -> i64 {
    (value.saturating_sub(EPOCH) / 10000) as i64
}
fn info(n: &Node, ready: bool) -> FileInfo {
    let mut flags = (n.attr & !(0x80000 | 0x1000)) | if n.dir { 16 } else { 32 };
    if n.readonly {
        flags |= 1
    }
    if ready {
        flags |= 0x80000;
    }
    // Keep the ordinary Explorer from automatically reading online-only files.
    if !n.dir && !ready && !n.virtual_doc() && n.state == "clean" && !n.remote.is_empty() {
        flags |= 0x1000
    }
    let id = uuid::Uuid::parse_str(&n.id).map_or(0, |v| v.as_u128() as u64);
    FileInfo {
        file_attributes: flags,
        file_size: n.size,
        allocation_size: n.size.next_multiple_of(4096),
        creation_time: time(n.created),
        last_access_time: time(n.modified),
        last_write_time: time(n.modified),
        change_time: time(n.updated),
        index_number: id.wrapping_add(1),
        ..Default::default()
    }
}
// NT create options passed by WinFsp, distinct from Win32 FILE_FLAG_*.
const FILE_SEQUENTIAL_ONLY: u32 = 4;
const FILE_RANDOM_ACCESS: u32 = 0x800;

fn name(p: &U16CStr) -> Result<String> {
    p.to_string().map_err(|_| FspError::WIN32(123))
}
impl Volume {
    fn ready(c: &Connection, n: &Node) -> Result<bool> {
        let (count, total) = db::offline_counts(c, n).map_err(status)?;
        Ok(count == total)
    }
    fn file_info(&self, n: &Node) -> Result<FileInfo> {
        Ok(info(n, n.pinned && Self::ready(&self.engine.db.lock(), n)?))
    }
    fn handle(
        &self,
        c: &Connection,
        n: &Node,
        opt: u32,
        access: u32,
        out: &mut OpenFileInfo,
    ) -> Result<Handle> {
        // Resolve, select the cache policy and register the handle under one
        // DB lock so a background replacement cannot slip between these steps.
        let ready = n.pinned && Self::ready(c, n)?;
        *out.as_mut() = info(n, ready);
        let mut writer = None;
        let writing = access & (2 | 4) != 0;
        let cached = !n.dir
            && !writing
            && self
                .engine
                .mount
                .cached
                .acquire(c, n, ready)
                .map_err(status)?;
        if !n.dir && !cached {
            // SAFETY: only called from successful synchronous Open/Create
            // callbacks. The dispatcher owns this thread's Create.Opened union.
            unsafe {
                self.with_operation_response(|r| r.Rsp.Create.Opened.set_DisableCache(1));
                // WinFsp fsctl.h FSP_FSCTL_TRANSACT_REQ_TOKEN_PID. The
                // Create union is valid only in synchronous Open/Create.
                if writing && self.engine.copies.active() {
                    writer = self
                        .with_operation_request(|r| (r.Req.Create.AccessToken >> 32) as u32)
                        .filter(|pid| self.engine.copies.tracking(*pid));
                }
            }
        }
        let s: Vec<_> = n.path.replace('/', "\\").encode_utf16().collect();
        if s.len() * 2 <= out.normalized_name_size() as usize {
            out.set_normalized_name(&s, None);
        }
        self.engine.hold(&n.id);
        Ok(Handle {
            id: n.id.clone(),
            writer,
            cached,
            cleaned: false.into(),
            last_read: std::sync::atomic::AtomicU64::new(0),
            prefetched: std::sync::atomic::AtomicU64::new(0),
            sequential: opt & FILE_SEQUENTIAL_ONLY != 0,
            parts: if n.state == "clean" && !n.pinned && opt & FILE_RANDOM_ACCESS == 0 {
                n.size.div_ceil(BLOCK)
            } else {
                0
            },
            dirs: Default::default(),
            reads: crate::cache::OpenReads::new(
                opt & FILE_SEQUENTIAL_ONLY != 0 && opt & FILE_RANDOM_ACCESS == 0,
            ),
        })
    }
    fn sd(&self, out: Option<&mut [c_void]>) -> Result<u64> {
        if let Some(dest) = out {
            if dest.len() < self.sd.len() {
                return Err(FspError::WIN32(122));
            }
            // SAFETY: WinFsp supplies a writable byte slice; checked length above.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.sd.as_ptr(),
                    dest.as_mut_ptr().cast(),
                    self.sd.len(),
                )
            }
        }
        Ok(self.sd.len() as u64)
    }
    fn look_ahead(&self, h: &Handle, offset: u64) {
        let first = offset / BLOCK + 1;
        // Start with a short window. Only expand for a confirmed long
        // sequential read, so header probes don't fetch a large tail.
        let depth = if h.sequential && offset >= BLOCK {
            // A slow early block must not drain every lane behind it.
            // Bound the queue independently of the HTTP permit count.
            crate::cache::READ_AHEAD_QUEUE
        } else if offset >= BLOCK / 2 {
            crate::cache::READ_AHEAD_WORKERS
        } else {
            3
        };
        let tail = (first + depth).min(h.parts);
        let prev = h
            .prefetched
            .fetch_max(tail, std::sync::atomic::Ordering::Relaxed);
        for part in first.max(prev)..tail {
            self.engine.prefetch_next(&h.id, part);
        }
    }
    fn build_directory(&self, view: &crate::directory::Listing) -> Result<Arc<DirBuffer>> {
        let buffer = Arc::new(DirBuffer::new());
        let lock = buffer.acquire(true, None)?;
        let mut name = Vec::new();
        let mut add = |s: &str, n: &Node| -> Result<()> {
            name.clear();
            name.extend(s.encode_utf16());
            let mut entry = DirInfo::<260>::new();
            entry.set_name_raw(name.as_slice())?;
            *entry.file_info_mut() = self.file_info(n)?;
            lock.write(&mut entry)
        };
        if let Some([here, above]) = &view.dots {
            add(".", here)?;
            add("..", above)?;
        }
        for item in view.iter() {
            add(item.name(), item)?;
        }
        drop(lock);
        Ok(buffer)
    }
    fn stat(&self, h: &Handle) -> Result<Node> {
        self.engine.get(&h.id).map_err(status)
    }
}
impl FileSystemContext for Volume {
    type FileContext = Handle;
    fn get_security_by_name(
        &self,
        p: &U16CStr,
        d: Option<&mut [c_void]>,
        _: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let n = self.engine.stat(&name(p)?).map_err(status)?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.sd(d)?,
            attributes: self.file_info(&n)?.file_attributes,
        })
    }
    fn get_security(&self, _: &Handle, d: Option<&mut [c_void]>) -> Result<u64> {
        self.sd(d)
    }
    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        let all = db::accounts(&self.engine.db.lock()).map_err(status)?;
        out.total_size = all.iter().map(|a| a.capacity).sum();
        out.free_size = all
            .iter()
            .filter(|a| a.eligible())
            .map(Account::available)
            .sum();
        out.set_volume_label(&self.engine.config().volume_name);
        Ok(())
    }
    fn open(&self, p: &U16CStr, opt: u32, access: u32, out: &mut OpenFileInfo) -> Result<Handle> {
        let _permit = self
            .engine
            .mount
            .admission
            .try_read()
            .ok_or(FspError::WIN32(170))?;
        let path = name(p)?;
        let c = self.engine.db.at("lookup");
        let n = self.engine.stat_at(&c, &path).map_err(status)?;
        if opt & 1 != 0 && !n.dir {
            return Err(FspError::WIN32(267));
        }
        if opt & 64 != 0 && n.dir {
            return Err(FspError::WIN32(5));
        }
        if access & (2 | 4 | 16 | 64 | 256 | 0x10000) != 0 {
            self.engine.permit_write(&n.path).map_err(status)?;
        }
        if n.readonly && !n.dir && access & (2 | 4 | 0x10000) != 0 {
            return Err(FspError::WIN32(5));
        }
        self.handle(&c, &n, opt, access, out)
    }
    fn create(
        &self,
        p: &U16CStr,
        opt: u32,
        access: u32,
        attr: u32,
        _sd: Option<&[c_void]>,
        _alloc: u64,
        _buf: Option<&[u8]>,
        reparse: bool,
        out: &mut OpenFileInfo,
    ) -> Result<Handle> {
        let _permit = self
            .engine
            .mount
            .admission
            .try_read()
            .ok_or(FspError::WIN32(170))?;
        if reparse {
            return Err(FspError::WIN32(50));
        }
        let n = self
            .engine
            .create_input(
                &name(p)?,
                opt & 1 != 0,
                None,
                None,
                None,
                crate::changes::Origin::Kernel,
            )
            .map_err(status)?;
        let n = self.engine.basic(&n.id, attr, 0, 0).map_err(status)?;
        self.handle(&self.engine.db.lock(), &n, opt, access, out)
    }
    fn close(&self, h: Handle) {
        if !h.cleaned.load(std::sync::atomic::Ordering::Acquire) {
            self.cleanup(&h, None, 0);
        }
        if h.cached {
            self.engine.mount.cached.release(&h.id);
        }
    }
    fn cleanup(&self, h: &Handle, _p: Option<&U16CStr>, flags: u32) {
        if h.cleaned.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        if let Err(e) = self.engine.close_writer(&h.id, h.writer) {
            let _ = db::set_error(
                &self.engine.db.lock(),
                &h.id,
                "conflict",
                &format!("local staging failure: {e}"),
            );
            eprintln!("failed to commit local staging: {e}");
        }
        self.engine.close(&h.id);
        if flags & 1 != 0
            && let Err(e) =
                self.engine
                    .delete_if_current(&h.id, None, crate::changes::Origin::Kernel)
        {
            eprintln!("deferred delete failed for {}: {e}", h.id);
        }
    }
    fn get_file_info(&self, h: &Handle, out: &mut FileInfo) -> Result<()> {
        *out = self.file_info(&self.stat(h)?)?;
        Ok(())
    }
    fn get_dir_info_by_name(&self, h: &Handle, p: &U16CStr, out: &mut DirInfo) -> Result<()> {
        let par = self.stat(h)?;
        let n = self
            .engine
            .stat(&child(&par.path, &name(p)?))
            .map_err(status)?;
        out.set_name(n.name())?;
        *out.file_info_mut() = self.file_info(&n)?;
        Ok(())
    }
    fn read_directory(
        &self,
        h: &Handle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buf: &mut [u8],
    ) -> Result<u32> {
        // Each handle keeps its own snapshot during continuation reads.
        let mut held = h.dirs.lock();
        if !marker.is_none()
            && let Some(saved) = &*held
        {
            return Ok(saved.read(marker, buf));
        }
        let dir = self.stat(h)?;
        let view = self.engine.directory(&dir).map_err(status)?;
        let native = match &view.formatted {
            None => self.build_directory(&view)?,
            Some(slot) => match slot.get() {
                Some(cached) => cached.clone(),
                None => {
                    let built = self.build_directory(&view)?;
                    slot.get_or_init(|| built).clone()
                }
            },
        };
        let count = native.read(marker, buf);
        *held = Some(native);
        Ok(count)
    }
    fn read(&self, h: &Handle, buf: &mut [u8], offset: u64) -> Result<u32> {
        #[cfg(test)]
        if offset == 0 && std::env::var_os("ADP_TEST_LIVE").is_some() {
            eprintln!("first read sequential={} size={}", h.sequential, buf.len());
        }
        let count = self
            .engine
            .read_open(&h.id, offset, buf, &h.reads)
            .map_err(status)?;
        if count == 0 && !buf.is_empty() {
            return Err(FspError::NTSTATUS(0xc0000011u32 as i32));
        }
        let end = offset + count as u64;
        if count > 0 {
            self.engine.traffic.local(&h.id, false);
        }
        let last = h.last_read.swap(end, std::sync::atomic::Ordering::Relaxed);
        if offset == last
            && end >= 256 * 1024
            && h.parts > 1
            && (offset > 0 || h.sequential)
            && !h.reads.streaming()
        {
            self.look_ahead(h, offset);
        }
        Ok(count as u32)
    }
    fn write(
        &self,
        h: &Handle,
        buf: &[u8],
        offset: u64,
        eof: bool,
        limit: bool,
        out: &mut FileInfo,
    ) -> Result<u32> {
        let (count, n) = self
            .engine
            .write_open(&h.id, offset, buf, eof, limit)
            .map_err(status)?;
        if count > 0 {
            self.engine.traffic.local(&h.id, true);
        }
        *out = self.file_info(&n)?;
        Ok(count as u32)
    }
    fn flush(&self, h: Option<&Handle>, out: &mut FileInfo) -> Result<()> {
        if let Some(h) = h {
            self.engine.flush_windows(&h.id).map_err(status)?;
            *out = self.file_info(&self.stat(h)?)?;
        } else {
            self.engine.flush_all().map_err(status)?;
        }
        Ok(())
    }
    fn overwrite(
        &self,
        h: &Handle,
        attr: u32,
        replace: bool,
        _alloc: u64,
        _extra: Option<&[u8]>,
        out: &mut FileInfo,
    ) -> Result<()> {
        let n = self.engine.resize_open(&h.id, 0).map_err(status)?;
        *out = self.file_info(
            &self
                .engine
                .basic(&h.id, if replace { attr } else { attr | n.attr }, 0, 0)
                .map_err(status)?,
        )?;
        Ok(())
    }
    fn set_file_size(
        &self,
        h: &Handle,
        value: u64,
        allocation: bool,
        out: &mut FileInfo,
    ) -> Result<()> {
        if allocation {
            let n = self.stat(h)?;
            if value >= n.size {
                *out = self.file_info(&n)?;
                out.allocation_size = value.next_multiple_of(4096);
                return Ok(());
            }
        }
        *out = self.file_info(&self.engine.resize_open(&h.id, value).map_err(status)?)?;
        Ok(())
    }
    fn set_basic_info(
        &self,
        h: &Handle,
        attr: u32,
        created: u64,
        _access: u64,
        modified: u64,
        _change: u64,
        out: &mut FileInfo,
    ) -> Result<()> {
        *out = self.file_info(
            &self
                .engine
                .basic(&h.id, attr, unix(created), unix(modified))
                .map_err(status)?,
        )?;
        Ok(())
    }
    fn rename(&self, h: &Handle, _old: &U16CStr, new: &U16CStr, replace: bool) -> Result<()> {
        self.engine
            .rename_if_current(
                &h.id,
                &name(new)?,
                replace,
                None,
                crate::changes::Origin::Kernel,
            )
            .map_err(status)?;
        Ok(())
    }
    fn set_delete(&self, h: &Handle, _name: &U16CStr, delete: bool) -> Result<()> {
        if delete {
            self.engine.confirm_delete(&h.id).map_err(status)?
        }
        Ok(())
    }
}
impl NotifyingFileSystemContext<()> for Volume {
    fn should_notify(&self) -> Option<()> {
        self.engine.changes.lock().pending().then_some(())
    }
    fn notify(&self, _: (), notifier: &Notifier) {
        // NotifyBegin can be busy during rename. Drain only once it succeeded.
        let batch = self.engine.changes.lock().drain();
        if !send_notifications(notifier, &batch) {
            drop(
                self.engine
                    .metrics
                    .notification_overflow(batch.len() as u64),
            );
            let mut q = self.engine.changes.lock();
            q.refresh(&batch);
        }
    }
}

// WinFsp queues one independent system work item per notify call. Sending
// two separate records can lose the old name (including case-only renames).
// Use the official packed buffer API for each bounded group.
fn send_notifications(notifier: &Notifier, batch: &[crate::changes::Change]) -> bool {
    use winfsp_sys::{FSP_FILE_SYSTEM, FspFileSystemNotify};
    #[repr(align(8))]
    struct Aligned([u8; 16384]);
    let mut buf = Aligned([0; 16384]);
    // SAFETY: winfsp 0.13.2's Notifier has exactly one *mut FSP_FILE_SYSTEM
    // field. It occupies the full pointer-sized, pointer-aligned object, so its
    // offset is zero. Only borrow that pointer during this NotifyBegin callback.
    // Recheck the wrapper before changing the exact pin in Cargo.toml.
    const {
        assert!(size_of::<Notifier>() == size_of::<*mut FSP_FILE_SYSTEM>());
        assert!(align_of::<Notifier>() == align_of::<*mut FSP_FILE_SYSTEM>());
    }
    let fs = unsafe {
        std::ptr::from_ref(notifier)
            .cast::<*mut FSP_FILE_SYSTEM>()
            .read()
    };
    let send = |buf: &mut Aligned, size: u32| {
        // SAFETY: the aligned buffer contains size bytes of packed notify
        // records. The synchronous call copies them before returning.
        size == 0 || unsafe { FspFileSystemNotify(fs, buf.0.as_mut_ptr().cast(), size.into()) } >= 0
    };
    let mut cursor = 0;
    for change in batch {
        // Reserve enough space for both halves before appending an old name.
        let reserve = if change.action == 4 { 8224 } else { 4112 };
        if buf.0.len() - (cursor as usize) < reserve {
            if !send(&mut buf, cursor) {
                return false;
            }
            cursor = 0;
        }
        let mut event = NotifyInfo::<2048>::new();
        event.action = change.action;
        event.filter = change.filter;
        if event.set_name(change.path.replace('/', "\\")).is_err()
            || !event.append_to_buffer(&mut buf.0, &mut cursor)
        {
            return false;
        }
    }
    send(&mut buf, cursor)
}
pub fn mount(engine: Arc<Engine>) -> anyhow::Result<FileSystemHost<Volume>> {
    let _init = winfsp::winfsp_init()
        .map_err(|e| anyhow::anyhow!("WinFsp initialization failed: {e:?}"))?;
    let config = engine.config();
    let letter = config.letter;
    let mut params = VolumeParams::new();
    if config.mount_type == "network" {
        params.prefix(format!(r"\ADP\{}", &config.pool[..8]));
    }
    let sd = security::descriptor(&engine.owner, &config.access)?;
    params
        .filesystem_name("ADP")
        .volume_serial_number(u32::from_str_radix(&config.pool[..8], 16)?)
        .sector_size(512)
        .sectors_per_allocation_unit(8)
        .max_component_length(255)
        .file_info_timeout(u32::MAX)
        .dir_info_timeout(350)
        .security_timeout(500)
        .volume_info_timeout(3000)
        .unicode_on_disk(true)
        .case_preserved_names(true)
        .case_sensitive_search(false)
        .flush_and_purge_on_cleanup(true)
        .post_cleanup_when_modified_only(false)
        .persistent_acls(true)
        .pass_query_directory_pattern(false);
    let mut opts = FileSystemParams::default_params(params);
    opts.use_dir_info_by_name = true;
    let mut host = FileSystemHost::<Volume>::new_with_timer::<(), 500>(opts, Volume { engine, sd })
        .map_err(|e| anyhow::anyhow!("create WinFsp volume: {e:?}"))?;
    host.mount(&format!("{letter}:"))
        .map_err(|e| anyhow::anyhow!("mount {letter}: {e:?}"))?;
    host.start()
        .map_err(|e| anyhow::anyhow!("start {letter}: {e:?}"))?;
    Ok(host)
}

#[test]
fn cached_reader_defers_only_its_own_remote_change_across_restart() -> anyhow::Result<()> {
    use crate::lab_tests::{members, put};
    use crate::provider::Drive;
    let (home, drive, p) = members(1)?;
    let first = put(&p, "/first", b"one")?;
    let second = put(&p, "/second", b"two")?;
    p.sync_account("A", false)?;
    p.changes.lock().drain();
    assert!(p.mount.cached.acquire(&p.db.lock(), &first, false)?);
    p.hold(&first.id);
    for (n, name) in [
        (&first, "intermediate"),
        (&second, "other"),
        (&first, "latest"),
    ] {
        let mut remote = drive.stat("A", &n.remote)?.unwrap();
        remote.name = name.into();
        drive.external("A", remote)?;
        p.sync_account("A", false)?;
    }
    assert_eq!(p.stat("/first")?.id, first.id);
    assert_eq!(p.stat("/other")?.id, second.id);
    let queued = |p: &Engine| {
        p.db.lock()
            .query_row("SELECT count(*) FROM deferred_projections", [], |r| {
                r.get::<_, i64>(0)
            })
    };
    assert_eq!(queued(&p)?, 1);
    let volume = Volume {
        engine: p.clone(),
        sd: Vec::new(),
    };
    // A busy NotifyBegin skips notify() after should_notify().
    assert_eq!(volume.should_notify(), Some(()));
    assert_eq!(volume.should_notify(), Some(()));
    drop(volume);
    use crate::changes::Change;
    assert_eq!(
        p.changes.lock().drain(),
        vec![
            Change::name("/second", false, 4),
            Change::name("/other", false, 5)
        ]
    );
    let cfg = p.config().as_ref().clone();
    drop(p);
    let restarted = Engine::open(home.path(), cfg, drive)?;
    restarted.sync_account("A", false)?;
    assert_eq!(restarted.stat("/latest")?.id, first.id);
    assert!(restarted.stat("/intermediate").is_err());
    assert_eq!(queued(&restarted)?, 0);
    assert_eq!(
        restarted.changes.lock().drain(),
        vec![
            Change::name("/first", false, 4),
            Change::name("/latest", false, 5)
        ]
    );
    Ok(())
}
