//! A closed working file has exactly one owner at a time: the writer,
//! the upload generation or the verified whole-file cache. Keep a durable
//! intent across both same-volume renames. The journal and the remote
//! receipt commit in the same SQLite transaction.
use crate::{cache::unlink, db, engine::Engine, model::*};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{fs, path::PathBuf};

/// Mapped to -1 in SQLite. A real part number can never approach this value.
pub(crate) const WHOLE: u64 = u64::MAX;

impl Engine {
    pub(crate) fn frozen(&self, id: &str) -> PathBuf {
        self.config()
            .cache
            .join("staging")
            .join(format!("frozen-{id}"))
    }

    // Caller holds the node's write stripe. Existing writable handles keep
    // the original copy path, including a cloud flush before handle close.
    pub(crate) fn freeze(&self, n: &Node) -> Result<bool> {
        if self.handles.lock().contains_key(&n.id) || self.has_staged(&n.id) {
            return Ok(false);
        }
        let path = self.dirty(&n.id);
        let to = self.frozen(&n.id);
        let _span = self.metrics.freeze(n.size);
        fs::OpenOptions::new().write(true).open(&path)?.sync_all()?;
        self.db.lock().execute(
            "INSERT INTO frozen(node,generation,bytes) VALUES(?,?,?)",
            params![n.id, n.generation as i64, n.size as i64],
        )?;
        #[cfg(test)]
        crate::transfer::stop_after("intent");
        if let Err(e) = fs::rename(&path, &to) {
            self.db
                .lock()
                .execute("DELETE FROM frozen WHERE node=?", [&n.id])?;
            if e.raw_os_error() == Some(32) {
                return Ok(false);
            }
            return Err(e.into());
        }
        Ok(true)
    }

    pub(crate) fn register_whole(&self, c: &Connection, n: &Node, keep: bool) -> Result<()> {
        let version = if keep { n.version.as_str() } else { "" };
        let count = c.execute(
            "UPDATE frozen SET version=? WHERE node=? AND generation=? AND bytes=?",
            params![version, n.id, n.generation as i64, n.size as i64],
        )?;
        ensure!(count == 1, "upload generation lost its local snapshot");
        if keep {
            c.execute(
                "INSERT OR REPLACE INTO blocks VALUES(?,?,-1,?,?)",
                params![n.id, n.version, n.size as i64, now()],
            )?;
        }
        Ok(())
    }

    // Called under the write stripe and DB lock, or before mounting. A null
    // version means no receipt, an empty one means verified but not retained.
    pub(crate) fn settle_frozen(&self, c: &Connection, id: &str) -> Result<()> {
        let Some((generation, size, version)) = c
            .query_row(
                "SELECT generation,bytes,version FROM frozen WHERE node=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(());
        };
        let original = self.frozen(id);
        let working = self.dirty(id);
        match version {
            None => {
                if !working.try_exists()? {
                    fs::rename(&original, &working)?;
                } else if original.try_exists()? {
                    let current = db::node(c, id)?;
                    ensure!(
                        current.generation >= generation,
                        "unexpected earlier work generation"
                    );
                    // The only possible second file is a fully persisted new base.
                    unlink(&original)?;
                }
            }
            Some(version) if version.is_empty() => unlink(&original)?,
            Some(version) => {
                let _span = self.metrics.takeover(size);
                let file = self.cache_file(
                    &Node {
                        id: id.to_owned(),
                        version,
                        ..Default::default()
                    },
                    WHOLE,
                );
                if original.try_exists()? {
                    ensure!(
                        original.metadata()?.len() == size,
                        "frozen content length changed"
                    );
                    fs::rename(&original, &file)?;
                }
                ensure!(file.metadata()?.len() == size, "incomplete cache takeover");
                #[cfg(test)]
                crate::transfer::stop_after("takeover");
            }
        }
        c.execute("DELETE FROM frozen WHERE node=?", [id])?;
        Ok(())
    }

    pub(crate) fn recover_frozen(&self, c: &Connection) -> Result<()> {
        let ids = c
            .prepare("SELECT node FROM frozen")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            self.settle_frozen(c, &id)?;
        }
        Ok(())
    }
}
