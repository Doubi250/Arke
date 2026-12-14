//! Only the most recently enumerated directory is retained. A temporary
//! transactional watch invalidates both parents on moves and rolls back with
//! failed writes. Unrelated upload checkpoints do not invalidate this view.
use crate::{db, engine::Engine, model::*};
use anyhow::{Result, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};
use std::{io, sync::Arc, sync::atomic::Ordering};

const MAX_ROWS: usize = 32768;
#[derive(Default)]
pub(crate) struct Directory(Mutex<Option<Snapshot>>);
struct Snapshot {
    parent: String,
    accounts: bool,
    nodes: Arc<[Node]>,
}

pub(crate) fn watch(c: &Connection) -> Result<()> {
    c.execute_batch(
        "
        CREATE TEMP TABLE viewed(parent TEXT PRIMARY KEY);
        CREATE TEMP TRIGGER view_insert AFTER INSERT ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=NEW.parent;
        END;
        CREATE TEMP TRIGGER view_update AFTER UPDATE ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=OLD.parent OR parent=NEW.parent;
        END;
        CREATE TEMP TRIGGER view_delete AFTER DELETE ON main.nodes BEGIN
            DELETE FROM viewed WHERE parent=OLD.parent;
        END;",
    )?;
    Ok(())
}
impl Engine {
    pub(crate) fn directory(&self, dir: &Node) -> Result<Arc<[Node]>> {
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
        let rows = c
            .prepare_cached("SELECT data FROM nodes WHERE parent=? AND deleted=0 ORDER BY name")?
            .query_map([&parent], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        c.execute("DELETE FROM viewed", [])?;
        if rows.len() <= MAX_ROWS {
            c.execute("INSERT INTO viewed VALUES(?)", [&parent])?;
        }
        drop(c);
        drop(_sql);
        *cache = None;
        let _decode = self.db.trace.time("directory", "decode");
        let mut items = Vec::<Node>::with_capacity(rows.len());
        for row in rows {
            let n: Node = serde_json::from_str(&row)?;
            if dir.id != ROOT || accounts || n.id != ACCOUNTS {
                items.push(n);
            }
        }
        let nodes: Arc<[Node]> = items.into();
        if nodes.len() <= MAX_ROWS {
            *cache = Some(Snapshot {
                parent,
                accounts,
                nodes: nodes.clone(),
            });
        }
        Ok(nodes)
    }
}
