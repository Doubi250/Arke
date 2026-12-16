//! Remote projection events are scoped to one SQLite transaction. A merger
//! can touch one node several times; observers see only its committed result.
use crate::{engine::Engine, model::*};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub path: String,
    pub action: u32,
    pub filter: u32,
}
impl Change {
    pub(crate) fn name(path: &str, dir: bool, action: u32) -> Self {
        Self {
            path: path.into(),
            action,
            filter: if dir { 2 } else { 1 },
        }
    }
    pub fn modified(path: &str, filter: u32) -> Self {
        Self {
            path: path.into(),
            action: 3,
            filter,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Kernel,
    Service,
}
const LIMIT: usize = 4096;
#[derive(Default)]
pub(crate) struct Queue {
    items: Vec<Change>,
    parents: HashSet<String>,
}
impl Queue {
    pub fn pending(&self) -> bool {
        !self.items.is_empty() || !self.parents.is_empty()
    }
    fn push(&mut self, changes: &[Change]) -> bool {
        if self.items.len() + changes.len() <= LIMIT
            && changes.iter().all(|e| e.path.encode_utf16().count() < 2048)
        {
            self.items.extend_from_slice(changes);
            return true;
        }
        // Fall back to directory invalidation, never half a rename pair.
        self.refresh(changes);
        false
    }
    pub fn refresh(&mut self, changes: &[Change]) {
        for e in changes {
            let mut dir = parent(&e.path);
            while dir.len() > 1 && dir.encode_utf16().count() >= 2048 {
                dir = parent(dir);
            }
            if self.parents.len() < 128 {
                self.parents.insert(dir.to_owned());
            } else {
                self.parents.insert("/".into());
            }
        }
    }
    pub fn drain(&mut self) -> Vec<Change> {
        let mut result = std::mem::take(&mut self.items);
        result.extend(self.parents.drain().map(|p| Change::modified(&p, 0x1f)));
        result
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Entry {
    path: String,
    dir: bool,
    size: u64,
    modified: i64,
    version: String,
    readonly: bool,
}
impl Entry {
    pub fn visible(n: &Node) -> Option<Self> {
        (!n.deleted && !n.path.is_empty()).then(|| Self {
            path: n.path.clone(),
            dir: n.dir,
            size: n.size,
            modified: n.modified,
            version: n.version.clone(),
            readonly: n.readonly,
        })
    }
}
struct Delta {
    before: Option<Entry>,
    after: Option<Entry>,
}
#[derive(Default)]
pub(crate) struct Batch {
    by_id: HashMap<String, usize>,
    changes: Vec<Delta>,
}
impl Batch {
    pub fn record(&mut self, before: Option<Entry>, new: &Node) {
        let after = Entry::visible(new);
        if let Some(&i) = self.by_id.get(&new.id) {
            self.changes[i].after = after;
        } else if before != after {
            self.by_id.insert(new.id.clone(), self.changes.len());
            self.changes.push(Delta { before, after });
        }
    }
    pub fn publish(self, engine: &Engine) {
        for delta in self.changes {
            match (delta.before, delta.after) {
                (None, Some(n)) => engine.announce(&[Change::name(&n.path, n.dir, 1)]),
                (Some(n), None) => engine.announce(&[Change::name(&n.path, n.dir, 2)]),
                (Some(old), Some(n)) if old.path != n.path => {
                    engine.announce_move(&old.path, &n.path, n.dir)
                }
                (Some(old), Some(n)) if n != old => {
                    let mut mask = 0;
                    if old.size != n.size {
                        mask |= 8
                    }
                    if old.readonly != n.readonly {
                        mask |= 4
                    }
                    if old.modified != n.modified || old.version != n.version {
                        mask |= 16
                    }
                    engine.announce(&[Change::modified(&n.path, mask)]);
                }
                _ => {}
            }
        }
    }
}

impl Engine {
    pub(crate) fn announce_move(&self, from: &str, to: &str, dir: bool) {
        let pair = if parent(from) == parent(to) {
            (4, 5)
        } else {
            (2, 1)
        };
        self.announce(&[
            Change::name(from, dir, pair.0),
            Change::name(to, dir, pair.1),
        ]);
    }
    pub(crate) fn announce(&self, changes: &[Change]) {
        let cfg = self.config();
        if !cfg.show_accounts && source(&changes[0].path) {
            return;
        }
        for e in changes {
            self.path_event(&e.path);
        }
        if !self.changes.lock().push(changes) {
            drop(self.metrics.notification_overflow(changes.len() as u64));
        }
    }
    pub(crate) fn path_event(&self, path: &str) {
        self.events.publish(
            "change",
            serde_json::json!({"path":self.config().windows_path(path)}),
        );
    }
}
