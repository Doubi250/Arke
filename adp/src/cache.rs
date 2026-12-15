//! Read-through range cache. No dirty data is ever a candidate for eviction.
use crate::{
    db,
    engine::{Engine, persist},
    frozen::WHOLE,
    model::*,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
mod heat;
pub(crate) use heat::Heat;
use std::{fs, io::ErrorKind, path::PathBuf};

/// A file context is bound to one node. Keep only its last two sources so that
/// read-ahead can run past a block boundary without reopening the previous block.
/// Never reuse a file after a local edit, a remote revision or a switch between
/// staged content and clean blocks.
#[derive(Default)]
pub(crate) struct OpenReads {
    sources: parking_lot::Mutex<std::collections::VecDeque<Source>>,
    sequential: bool,
    foreground: Option<heat::Position>,
    media: parking_lot::Mutex<Option<crate::media::Media>>,
}
struct Source {
    generation: u64,
    revision: String,
    part: Option<u64>,
    file: std::sync::Arc<fs::File>,
}
impl OpenReads {
    pub(crate) fn new(sequential: bool) -> Self {
        Self {
            sequential,
            foreground: Some(Default::default()),
            ..Default::default()
        }
    }
    pub(crate) fn streaming(&self) -> bool {
        self.sequential && self.media.lock().is_some()
    }
    fn next_block(
        &self,
        engine: &Engine,
        n: &Node,
        part: u64,
        request: usize,
    ) -> Result<Option<Vec<u8>>> {
        if !self.sequential {
            return Ok(None);
        }
        let mut active = self.media.lock();
        if part == 0
            && request >= 64 * 1024
            && n.size > BLOCK
            && !n.pinned
            && n.state == "clean"
            && n.version.starts_with("revision:")
            && engine.cache_bytes(n)? == 0
        {
            let remote = db::object(&engine.db.lock(), &n.account, &n.remote)?;
            if let Some(o) = remote
                && !o.trashed
                && o.id == n.remote
                && o.size() == n.size
                && o.version_key() == n.version
            {
                *active = engine.drive.sequential(&n.account, &o)?;
                if active.is_some() {
                    drop(engine.metrics.sequence(n.size));
                }
            }
        }
        let Some(stream) = active.as_mut() else {
            return Ok(None);
        };
        match stream.next(n, part) {
            Ok(Some(data)) => Ok(Some(data)),
            Ok(None) => {
                active.take();
                Ok(None)
            }
            Err(e) => {
                active.take();
                self.sources.lock().clear();
                // Reject all cached portions of this failed response. A newer
                // version may already be cached by another reader.
                let db = engine.db.lock();
                let current = db::node(&db, &n.id)?;
                if current.version == n.version && current.remote == n.remote {
                    engine.drop_cached_content(&db, n)?;
                }
                Err(e)
            }
        }
    }
    fn lookup(&self, node: &Node, part: Option<u64>) -> Option<std::sync::Arc<fs::File>> {
        self.sources
            .lock()
            .iter()
            .find(|source| {
                source.generation == node.generation
                    && source.revision == node.version
                    && source.part == part
            })
            .map(|source| source.file.clone())
    }
    fn remember(&self, n: &Node, part: Option<u64>, file: fs::File) {
        let mut recent = self.sources.lock();
        recent.push_front(Source {
            generation: n.generation,
            revision: n.version.clone(),
            part,
            file: std::sync::Arc::new(file),
        });
        recent.truncate(2);
    }
    pub(crate) fn staged(
        &self,
        n: &Node,
        path: &std::path::Path,
        offset: u64,
        out: &mut [u8],
    ) -> Result<bool> {
        if let Some(f) = self.lookup(n, None) {
            read_at(&f, offset, out)?;
            return Ok(true);
        }
        let f = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        read_at(&f, offset, out)?;
        self.remember(n, None, f);
        Ok(true)
    }
}
fn read_at(file: &fs::File, mut offset: u64, mut out: &mut [u8]) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !out.is_empty() {
        let got = file.seek_read(out, offset)?;
        ensure!(got != 0, std::io::Error::from(ErrorKind::UnexpectedEof));
        out = &mut out[got..];
        offset += got as u64;
    }
    Ok(())
}

// Four requests can receive media concurrently. Two extra workers can
// verify revisions and commit blocks while those four receive data.
pub const READ_AHEAD_WORKERS: u64 = 6;
pub(crate) const READ_AHEAD_QUEUE: u64 = 2 * READ_AHEAD_WORKERS;
pub(crate) type BlockLocks =
    std::collections::HashMap<(String, u64), std::sync::Weak<parking_lot::Mutex<()>>>;

impl Engine {
    /// Resolve only the requested slice on a hit. Sequential Win32 reads often ask for
    /// 64 KiB at a time, so reading the entire 8 MiB block on every call is expensive.
    pub(crate) fn block(&self, n: &Node, part: u64, skip: u64, out: &mut [u8]) -> Result<()> {
        self.read_block(n, part, skip, out, &OpenReads::default())
    }
    fn read_block(
        &self,
        n: &Node,
        part: u64,
        skip: u64,
        out: &mut [u8],
        reads: &OpenReads,
    ) -> Result<()> {
        if let Some(f) = reads.lookup(n, Some(WHOLE)) {
            return read_at(&f, part * BLOCK + skip, out);
        }
        if let Some(f) = reads.lookup(n, Some(part)) {
            return read_at(&f, skip, out);
        }
        let whole = self.cache_file(n, WHOLE);
        match fs::File::open(&whole) {
            Ok(f) if f.metadata()?.len() == n.size => {
                if !out.is_empty() {
                    read_at(&f, part * BLOCK + skip, out)?;
                    reads.remember(n, Some(WHOLE), f);
                }
                let touched = now();
                self.db.lock().prepare_cached("UPDATE blocks SET touched=? WHERE node=? AND version=? AND part=-1 AND touched<?")?
                    .execute(params![touched,n.id,n.version,touched-30000])?;
                return Ok(());
            }
            Ok(_) => {
                unlink(&whole)?;
                self.db.lock().execute(
                    "DELETE FROM blocks WHERE node=? AND version=? AND part=-1",
                    params![n.id, n.version],
                )?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // A slow background fill must not block an unrelated file on the same hash stripe.
        let single = {
            let mut map = self.blocks.lock();
            if map.len() > 128 {
                map.retain(|_, v| v.strong_count() > 0);
            }
            let entry = map.entry((n.id.clone(), part)).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lock = std::sync::Arc::new(parking_lot::Mutex::new(()));
                *entry = std::sync::Arc::downgrade(&lock);
                lock
            })
        };
        let mut _demand = None;
        let _single = single.try_lock().unwrap_or_else(|| {
            if !crate::traffic::background() {
                _demand = Some(self.traffic.demand(&n.id));
            }
            single.lock()
        });
        let path = self.cache_file(n, part);
        let begin = part * BLOCK;
        let count = BLOCK.min(n.size.saturating_sub(begin));
        let hit = match fs::File::open(&path) {
            Ok(f) if f.metadata()?.len() == count => {
                if !out.is_empty() {
                    read_at(&f, skip, out)?;
                    reads.remember(n, Some(part), f);
                }
                true
            }
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let mut pin_commit = None;
        if !hit {
            ensure!(self.online(), std::io::Error::from_raw_os_error(1231));
            let account = db::account(&self.db.lock(), &n.account)?;
            ensure!(account.active(), "account paused or needs sign-in");
            self.space(count)?;
            let _stat = self.metrics.download(count);
            let fetch = || -> Result<Vec<u8>> {
                let data = if let Some(data) = reads.next_block(self, n, part, out.len())? {
                    data
                } else {
                    let _request = self.metrics.range_fetch(count);
                    let data = self.drive.range(&n.account, &n.remote, begin, count)?;
                    // Each independent HTTP response needs its own version check.
                    let after = self
                        .drive
                        .stat(&n.account, &n.remote)?
                        .context("remote file no longer available")?;
                    ensure!(
                        !after.trashed && after.matches_version(&n.version),
                        "file changed during read, refresh the folder"
                    );
                    data
                };
                Ok(data)
            };
            let data = if crate::traffic::scoped() {
                fetch()?
            } else {
                self.traffic
                    .run(crate::traffic::Lane::Foreground, n, fetch)?
            };
            ensure!(data.len() as u64 == count, "short remote read");
            let current = if n.pinned && out.is_empty() {
                let db = self.db.lock();
                let current = db::node(&db, &n.id)?;
                if !current.pinned || current.state != "clean" {
                    return Ok(());
                }
                pin_commit = Some(db);
                current
            } else {
                self.get(&n.id)?
            };
            ensure!(
                !current.deleted && current.version == n.version && current.remote == n.remote,
                "file changed during read, refresh the folder"
            );
            {
                let _record = self.metrics.cache_fill(count);
                persist(&path, &data)?;
            }
            out.copy_from_slice(&data[skip as usize..skip as usize + out.len()]);
        }
        // Bound LRU write amplification on the hot path.
        pin_commit
            .unwrap_or_else(|| self.db.lock())
            .prepare_cached(
                "INSERT INTO blocks VALUES(?,?,?,?,?)
          ON CONFLICT(node,version,part) DO UPDATE SET touched=excluded.touched,bytes=excluded.bytes
          WHERE touched < excluded.touched-30000 OR bytes != excluded.bytes",
            )?
            .execute(params![n.id, n.version, part as i64, count as i64, now()])?;
        Ok(())
    }
    /// The Google provider limits the total number of concurrent media requests.
    /// Share the same block locks as foreground reads and cap queued work.
    /// No thumbnails, searches or directory listings enqueue original file data.
    pub fn prefetch_next(&self, id: &str, part: u64) {
        if !self.online() {
            return;
        }
        let mut queue = self.prefetch.lock();
        if queue.len() < READ_AHEAD_QUEUE as usize
            && !queue.iter().any(|(n, p)| n == id && *p == part)
        {
            queue.push_back((id.to_string(), part));
            self.readers.notify_one();
        }
    }
    pub fn prefetch_worker(&self) {
        while !self.stop.load(std::sync::atomic::Ordering::Relaxed) {
            let mut q = self.prefetch.lock();
            let Some((id, part)) = q.pop_front() else {
                self.readers
                    .wait_for(&mut q, std::time::Duration::from_millis(750));
                continue;
            };
            drop(q);
            let _storage = self.storage.read();
            let open = self.handles.lock().contains_key(&id);
            if self.online()
                && open
                && let Ok(n) = self.get(&id)
                && !n.deleted
                && n.state == "clean"
                && !n.virtual_doc()
                && part * BLOCK < n.size
                && !self.cache_file(&n, part).is_file()
                && let Err(e) = self.block(&n, part, 0, &mut [])
            {
                self.events.publish(
                    "prefetch.error",
                    serde_json::json!({"id":id,"message":e.to_string()}),
                );
            }
        }
    }
    pub fn read_cached(&self, n: &Node, offset: u64, out: &mut [u8]) -> Result<()> {
        self.read_blocks(n, offset, out, &OpenReads::default())
    }
    pub(crate) fn read_blocks(
        &self,
        n: &Node,
        offset: u64,
        out: &mut [u8],
        reads: &OpenReads,
    ) -> Result<()> {
        let mut copied = 0;
        while copied < out.len() {
            let pos = offset + copied as u64;
            let skip = pos % BLOCK;
            let len = (out.len() - copied).min((BLOCK - skip) as usize);
            self.read_block(n, pos / BLOCK, skip, &mut out[copied..copied + len], reads)?;
            copied += len;
        }
        if !out.is_empty()
            && n.state == "clean"
            && let Some(position) = &reads.foreground
            && position.starts(&n.version, offset, out.len() as u64)
            && !crate::traffic::background()
        {
            self.heat.lock().record(n, std::time::Instant::now());
        }
        Ok(())
    }
    pub(crate) fn recover_pins(&self, c: &rusqlite::Connection) -> Result<()> {
        let mut q=c.prepare("SELECT n.data,b.part,b.bytes FROM nodes n INDEXED BY pins JOIN blocks b ON b.node=n.id AND b.version=json_extract(n.data,'$.version')
            WHERE n.pinned=1 AND n.dir=0 AND n.deleted=0 AND n.state='clean'")?;
        let mut rows = q.query([])?;
        let mut invalid = Vec::new();
        while let Some(r) = rows.next()? {
            let n: Node = serde_json::from_str(r.get_ref(0)?.as_str()?)?;
            let part: i64 = r.get(1)?;
            let expected = r.get::<_, i64>(2)? as u64;
            match self.cache_file(&n, part as u64).metadata() {
                Ok(meta) if meta.len() == expected => continue,
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => invalid.push((n.id, n.version, part)),
            }
        }
        if !invalid.is_empty() {
            let tx = c.unchecked_transaction()?;
            for (id, version, part) in invalid {
                tx.execute(
                    "DELETE FROM blocks WHERE node=? AND version=? AND part=?",
                    params![id, version, part],
                )?;
                tx.execute("UPDATE transfer_members SET state='queued' WHERE node=? AND version=? AND kind='pin' AND state='done'",params![id,version])?;
            }
            tx.commit()?;
        }
        Ok(())
    }
    pub fn cache_bytes(&self, n: &Node) -> Result<u64> {
        Ok(self.db.lock().query_row(
            "SELECT COALESCE(SUM(bytes),0) FROM blocks WHERE node=? AND version=?",
            params![n.id, n.version],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }
    pub fn pin(&self, id: &str, value: bool) -> Result<()> {
        let mut nodes = vec![self.get(id)?];
        if nodes[0].dir {
            nodes.extend(db::descendants(&self.db.lock(), &nodes[0].path)?);
        }
        if value {
            let mut needed = 0;
            for n in &nodes {
                if !n.dir && !n.virtual_doc() && n.state == "clean" {
                    needed += n.size.saturating_sub(self.cache_bytes(n)?);
                }
            }
            self.space(needed)?;
        }
        {
            let c = self.db.lock();
            let tx = c.unchecked_transaction()?;
            for n in &nodes {
                let mut v = db::node(&tx, &n.id)?;
                v.pinned = value;
                db::save(&tx, &v)?;
                if !value {
                    tx.execute(
                        "DELETE FROM transfer_members WHERE node=? AND kind='pin'",
                        [&v.id],
                    )?;
                }
            }
            tx.commit()?;
        }
        for n in &nodes {
            if value && !n.dir && !n.virtual_doc() && n.state == "clean" {
                for part in 0..n.size.div_ceil(BLOCK) {
                    if let Err(e) = self.traffic.run(crate::traffic::Lane::Manual, n, || {
                        self.block(n, part, 0, &mut [])
                    }) {
                        let c = self.db.lock();
                        let tx = c.unchecked_transaction()?;
                        for old in &nodes {
                            if !old.pinned {
                                let mut v = db::node(&tx, &old.id)?;
                                v.pinned = false;
                                db::save(&tx, &v)?;
                                self.notify(&v.path);
                            }
                        }
                        tx.commit()?;
                        return Err(e);
                    }
                }
            }
            self.notify(&n.path);
        }
        Ok(())
    }
    /// Called after change-feed updates. Pins survive a reboot and follow new
    /// revisions and new files underneath an offline directory.
    pub fn refresh_pins(&self, alias: &str) -> Result<()> {
        if self.background_paused() {
            return Ok(());
        }
        let pending:Vec<Node>=db::many(&self.db.lock(),
            "SELECT data FROM nodes WHERE account=? AND pinned=1 AND dir=0 AND deleted=0 AND state='clean'
             AND NOT EXISTS(SELECT 1 FROM transfer_members WHERE node=nodes.id AND kind='pin')
             AND size > (SELECT COALESCE(sum(bytes),0) FROM blocks WHERE node=nodes.id AND version=json_extract(nodes.data,'$.version'))",
            [alias])?;
        let mut failure = None;
        for n in pending {
            if n.virtual_doc() {
                continue;
            }
            for part in 0..n.size.div_ceil(BLOCK) {
                if !self.online() || self.stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok(());
                }
                let current = self.get(&n.id)?;
                if !current.pinned || current.version != n.version || current.state != "clean" {
                    break;
                }
                if let Err(e) = self.traffic.run(crate::traffic::Lane::Background, &n, || {
                    self.block(&n, part, 0, &mut [])
                }) {
                    if e.is::<crate::traffic::Parked>() {
                        return Ok(());
                    }
                    self.events.publish(
                        "pin.error",
                        serde_json::json!({"id":n.id,"message":e.to_string()}),
                    );
                    failure = Some(e);
                    break;
                }
            }
            self.notify(&n.path);
        }
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(())
    }
    pub fn release(&self, id: &str) -> Result<()> {
        let root = self.get(id)?;
        let mut files = if root.dir {
            db::descendants(&self.db.lock(), &root.path)?
        } else {
            vec![]
        };
        files.push(root);
        ensure!(
            files.iter().all(|f| f.state == "clean"),
            "unsynced data cannot be released"
        );
        self.pin(id, false)?;
        for f in files {
            self.drop_blocks(&f)?;
        }
        Ok(())
    }
    pub fn drop_blocks(&self, n: &Node) -> Result<()> {
        self.drop_cached_content(&self.db.lock(), n)
    }
    pub(crate) fn drop_cached_content(&self, c: &rusqlite::Connection, n: &Node) -> Result<()> {
        unlink(
            &self
                .config()
                .cache
                .join("thumbnails")
                .join(stable(&format!("{}:{}", n.id, n.version))),
        )?;
        let mut stmt = c.prepare("SELECT version,part FROM blocks WHERE node=?")?;
        for row in stmt.query_map([&n.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (version, part) = row?;
            let mut prev = n.clone();
            prev.version = version;
            unlink(&self.cache_file(&prev, part as u64))?;
        }
        c.execute("DELETE FROM blocks WHERE node=?", [&n.id])?;
        Ok(())
    }
    pub fn evict(&self, minimum: u64) -> Result<()> {
        let c = self.db.lock();
        let total=c.query_row("SELECT COALESCE(sum(bytes),0) FROM blocks JOIN nodes ON nodes.id=blocks.node WHERE pinned=0 OR deleted=1 OR blocks.version != json_extract(nodes.data,'$.version')",[],|r|r.get::<_,i64>(0))? as u64;
        let config = self.config();
        let cutoff = match config.cleanup.as_str() {
            "week" => now() - 7 * 86400000,
            "month" => now() - 30_i64 * 86400000,
            _ => 0,
        };
        let mut need = minimum.max(total.saturating_sub(config.cache_max));
        if need == 0 && cutoff == 0 {
            return Ok(());
        }
        let mut stmt=c.prepare("SELECT node,version,part,bytes,touched FROM blocks JOIN nodes ON nodes.id=blocks.node WHERE nodes.state NOT IN ('dirty','uploading','conflict','blocked','retry') AND (pinned=0 OR deleted=1 OR blocks.version != json_extract(nodes.data,'$.version')) ORDER BY touched")?;
        let mut rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if minimum == 0 && config.cleanup == "lru" {
            let heat = self.heat.lock();
            let now = std::time::Instant::now();
            // Stable ordering preserves SQL's LRU order at each frequency.
            rows.sort_by_cached_key(|(id, version, ..)| heat.priority(id, version, now));
        }
        for (id, version, part, bytes, touched) in rows {
            if need == 0 && touched >= cutoff {
                break;
            }
            if self.handles.lock().contains_key(&id) {
                continue;
            }
            let n = Node {
                id,
                version,
                ..Default::default()
            };
            unlink(&self.cache_file(&n, part as u64))?;
            c.execute(
                "DELETE FROM blocks WHERE node=? AND version=? AND part=?",
                params![n.id, n.version, part],
            )?;
            need = need.saturating_sub(bytes as u64);
        }
        Ok(())
    }
    /// Explicit preview only. Do not expand a short text range to an entire
    /// cache block or return data for a different cloud version.
    pub fn head(&self, n: &Node) -> Result<Vec<u8>> {
        ensure!(
            !n.dir && !n.deleted && !n.virtual_doc(),
            "select a regular file"
        );
        let count = n.size.min(65536);
        if count == 0 {
            return Ok(vec![]);
        }
        if n.state != "clean"
            || self.cache_file(n, WHOLE).is_file()
            || self.cache_file(n, 0).is_file()
        {
            let mut buf = vec![0; count as usize];
            let got = self.read_content(&n.id, 0, &mut buf)?;
            buf.truncate(got);
            return Ok(buf);
        }
        ensure!(
            self.online() && db::account(&self.db.lock(), &n.account)?.active(),
            "offline"
        );
        let data = self.drive.range(&n.account, &n.remote, 0, count)?;
        let after = self
            .drive
            .stat(&n.account, &n.remote)?
            .context("file removed")?;
        ensure!(
            !after.trashed
                && after.matches_version(&n.version)
                && self.get(&n.id)?.version == n.version,
            "file changed during preview"
        );
        Ok(data)
    }
    pub fn thumbnail(&self, n: &Node) -> Result<PathBuf> {
        ensure!(!n.deleted && !n.remote.is_empty(), "no remote thumbnail");
        let dir = self.config().cache.join("thumbnails");
        let path = dir.join(stable(&format!("{}:{}", n.id, n.version)));
        if path.is_file() {
            return Ok(path);
        }
        ensure!(
            self.online() && db::account(&self.db.lock(), &n.account)?.active(),
            "offline"
        );
        let data = self.drive.thumbnail(&n.account, &n.remote)?;
        self.space(data.len() as u64)?;
        persist(&path, &data)?;
        Ok(path)
    }
    pub fn trim_thumbnails(&self) -> Result<()> {
        self.trim_to(self.config().thumbnails_max)
    }
    pub(crate) fn trim_to(&self, limit: u64) -> Result<()> {
        let mut items = Vec::new();
        let mut total = 0;
        for entry in fs::read_dir(self.config().cache.join("thumbnails"))? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            total += meta.len();
            items.push((
                meta.modified().context("thumbnail mtime")?,
                entry.path(),
                meta.len(),
            ));
        }
        items.sort_by_key(|v| v.0);
        for (_, path, len) in items {
            if total <= limit {
                break;
            }
            unlink(&path)?;
            total -= len;
        }
        Ok(())
    }
}
pub fn unlink(path: &std::path::Path) -> Result<()> {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}
