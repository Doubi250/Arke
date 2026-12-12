//! Read-through range cache. No dirty data is ever a candidate for eviction.
use crate::{
    db,
    engine::{Engine, bucket, persist},
    model::*,
};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{fs, io::ErrorKind, path::PathBuf};

impl Engine {
    fn block(&self, n: &Node, part: u64) -> Result<Vec<u8>> {
        let _single = self.blocks[(bucket(&n.id) + part as usize) % 127].lock();
        let path = self.cache_file(n, part);
        let begin = part * BLOCK;
        let count = BLOCK.min(n.size.saturating_sub(begin));
        let bytes = match fs::read(&path) {
            Ok(data) if data.len() == count as usize => data,
            Ok(_) => {
                fs::remove_file(&path)?;
                Vec::new()
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let data = if !bytes.is_empty() {
            bytes
        } else {
            ensure!(self.online(), std::io::Error::from_raw_os_error(1231));
            let account = db::account(&self.db.lock(), &n.account)?;
            ensure!(account.active(), "account paused or needs sign-in");
            self.space(count)?;
            let data = self.drive.range(&n.account, &n.remote, begin, count)?;
            ensure!(data.len() as u64 == count, "short remote read");
            let latest = self.get(&n.id)?;
            ensure!(
                !latest.deleted && latest.version == n.version,
                "file changed during read"
            );
            persist(&path, &data)?;
            data
        };
        self.db.lock().execute(
            "INSERT OR REPLACE INTO blocks VALUES(?,?,?,?,?)",
            params![n.id, n.version, part as i64, count as i64, now()],
        )?;
        Ok(data)
    }
    pub fn read_cached(&self, n: &Node, offset: u64, out: &mut [u8]) -> Result<()> {
        let mut copied = 0;
        while copied < out.len() {
            let pos = offset + copied as u64;
            let data = self.block(n, pos / BLOCK)?;
            let skip = (pos % BLOCK) as usize;
            let count = (out.len() - copied).min(data.len().saturating_sub(skip));
            ensure!(count > 0, "invalid cached range");
            out[copied..copied + count].copy_from_slice(&data[skip..skip + count]);
            copied += count;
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
            }
            tx.commit()?;
        }
        for n in nodes {
            if value && !n.dir && !n.virtual_doc() && n.state == "clean" {
                for part in 0..n.size.div_ceil(BLOCK) {
                    self.block(&n, part)?;
                }
            }
            self.notify(&n.path);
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
        let c = self.db.lock();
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
        let total=c.query_row("SELECT COALESCE(sum(bytes),0) FROM blocks JOIN nodes ON nodes.id=blocks.node WHERE pinned=0",[],|r|r.get::<_,i64>(0))? as u64;
        let mut need = minimum.max(total.saturating_sub(self.cfg.cache_max));
        if need == 0 {
            return Ok(());
        }
        let mut stmt=c.prepare("SELECT node,version,part,bytes FROM blocks JOIN nodes ON nodes.id=blocks.node WHERE pinned=0 ORDER BY touched")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, version, part, bytes) in rows {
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
            if need == 0 {
                break;
            }
        }
        Ok(())
    }
    pub fn thumbnail(&self, n: &Node) -> Result<PathBuf> {
        ensure!(!n.deleted && !n.remote.is_empty(), "no remote thumbnail");
        let dir = self.cfg.cache.join("thumbnails");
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
        let mut items = Vec::new();
        let mut total = 0;
        for entry in fs::read_dir(self.cfg.cache.join("thumbnails"))? {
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
            if total <= self.cfg.thumbnails_max {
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
