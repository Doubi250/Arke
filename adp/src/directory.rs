//! Only the most recently enumerated directory is retained. A temporary
//! transactional watch invalidates both parents on moves and rolls back with
//! failed writes. Unrelated upload checkpoints do not invalidate this view.
use crate::{db, engine::Engine, model::*};
use anyhow::{Result, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};
use std::{io, sync::Arc, sync::atomic::Ordering};

mod usage;

const MAX_ROWS: usize = 32768;
#[derive(Default)]
pub(crate) struct Directory(Mutex<Option<Snapshot>>);
struct Snapshot {
    parent: String,
    id: String,
    accounts: bool,
    nodes: Arc<Listing>,
}

/// Reuse one immutable WinFsp buffer for the lifetime of this database
/// snapshot. Pinned attributes also depend on block completion, which can
/// change without a node update. Always rebuild those buffers.
pub(crate) struct Listing {
    nodes: Vec<Node>,
    pub(crate) dots: Option<[Node; 2]>,
    pub(crate) formatted: Option<std::sync::OnceLock<Arc<winfsp::filesystem::DirBuffer>>>,
}

impl std::ops::Deref for Listing {
    type Target = [Node];
    fn deref(&self) -> &[Node] {
        &self.nodes
    }
}

pub(crate) fn watch(c: &Connection) -> Result<()> {
    c.execute_batch(
        "
        CREATE TEMP TABLE viewed(parent TEXT PRIMARY KEY, above TEXT NOT NULL);
        CREATE TEMP TRIGGER view_insert AFTER INSERT ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=NEW.parent OR NEW.key IN (parent,above);
        END;
        CREATE TEMP TRIGGER view_update AFTER UPDATE ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=OLD.parent OR parent=NEW.parent
              OR OLD.key IN (parent,above) OR NEW.key IN (parent,above);
        END;
        CREATE TEMP TRIGGER view_delete AFTER DELETE ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=OLD.parent OR OLD.key IN (parent,above);
        END;",
    )?;
    Ok(())
}

// Decode large folders off the DB lock. Each worker owns a contiguous
// slice so joining in order preserves the database's name collation.
fn decode(rows: &[String]) -> Result<Vec<Node>> {
    let parse = |chunk: &[String]| {
        chunk
            .iter()
            .map(|row| serde_json::from_str::<Node>(row))
            .collect::<serde_json::Result<Vec<_>>>()
    };
    let workers = (rows.len() / 2048).min(4);
    if workers < 2 {
        return Ok(parse(rows)?);
    }
    let (first, rest) = rows.split_at(rows.len().div_ceil(workers));
    std::thread::scope(|scope| -> Result<_> {
        let mut chunks = Vec::new();
        for chunk in rest.chunks(first.len()) {
            chunks.push(std::thread::Builder::new().spawn_scoped(scope, move || parse(chunk))?);
        }
        let mut items = Vec::with_capacity(rows.len());
        for row in first {
            items.push(serde_json::from_str(row)?);
        }
        for handle in chunks {
            items.extend(
                handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("directory decoder stopped"))??,
            );
        }
        Ok(items)
    })
}

impl Engine {
    pub(crate) fn directory(&self, dir: &Node) -> Result<Arc<Listing>> {
        let _timer = self.metrics.listing(0);
        let _total = self.db.trace.time("directory", "total");
        self.last_view.store(now(), Ordering::Relaxed);
        let parent = lower(&dir.path);
        let accounts = self.config().show_accounts;
        // Never acquire this mutex from a write path or inside a DB lock.
        let mut cache = self.directory.0.lock();
        let c = self.db.at("directory");
        let _sql = self.db.trace.time("directory", "sql");
        if let Some(view) = &*cache
            && view.parent == parent
            && view.id == dir.id
            && view.accounts == accounts
            && c.prepare_cached("SELECT 1 FROM viewed WHERE parent=?")?
                .query_row([&parent], |_| Ok(()))
                .optional()?
                .is_some()
        {
            return Ok(view.nodes.clone());
        }
        let current = db::resolve(&c, &dir.path)?;
        ensure!(
            current.dir && current.id == dir.id,
            io::Error::from(io::ErrorKind::NotADirectory)
        );
        // "." and ".." are part of the same view as the children, so a
        // metadata change on either must invalidate the native buffer too.
        let above = crate::model::parent(&dir.path);
        let dots = if dir.id == ROOT {
            None
        } else {
            Some([current, db::resolve(&c, above)?])
        };
        let rows = c
            .prepare_cached("SELECT data FROM nodes WHERE parent=? AND deleted=0 ORDER BY name")?
            .query_map([&parent], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        c.execute("DELETE FROM viewed", [])?;
        if rows.len() <= MAX_ROWS {
            c.execute("INSERT INTO viewed VALUES(?,?)", [&parent, &lower(above)])?;
        }
        drop(c);
        drop(_sql);
        *cache = None;
        let _decode = self.db.trace.time("directory", "decode");
        let mut items = decode(&rows)?;
        if dir.id == ROOT && !accounts {
            items.retain(|n| n.id != ACCOUNTS);
        }
        let reusable =
            items.len() <= MAX_ROWS && !items.iter().chain(dots.iter().flatten()).any(|n| n.pinned);
        let nodes = Arc::new(Listing {
            nodes: items,
            dots,
            formatted: reusable.then(Default::default),
        });
        if nodes.len() <= MAX_ROWS {
            *cache = Some(Snapshot {
                parent,
                id: dir.id.clone(),
                accounts,
                nodes: nodes.clone(),
            });
        }
        Ok(nodes)
    }
}

#[cfg(test)]
#[test]
fn parallel_decode_keeps_order_and_rejects_incomplete_data() -> Result<()> {
    let mut rows = (0..8193)
        .map(|i| {
            serde_json::to_string(&Node {
                path: format!("/文档-{i}"),
                size: i,
                ..Default::default()
            })
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    let listing = decode(&rows)?;
    assert_eq!(listing.len(), rows.len());
    assert!(listing.iter().enumerate().all(|(i, n)| n.size == i as u64));
    rows.last_mut().unwrap().clear();
    assert!(decode(&rows).is_err());
    Ok(())
}
