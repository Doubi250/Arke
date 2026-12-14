//! Ephemeral join between a writer handle closed on this mount and an
//! explicit Arke operation. No directory sweep or time-based grouping.
use crate::{
    engine::Engine,
    model::{Node, leaf, lower, under},
};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Copies(Mutex<HashMap<String, CopyJob>>);
struct CopyJob {
    pid: u32,
    root: String,
    title: String,
    closed: HashMap<String, u64>,
    touched: Instant,
}
impl Copies {
    pub(crate) fn active(&self) -> bool {
        !self.0.lock().is_empty()
    }
    pub(crate) fn tracking(&self, pid: u32) -> bool {
        self.0.lock().values().any(|v| v.pid == pid)
    }
    pub(crate) fn completed(&self, pid: u32, n: &Node) {
        for job in self.0.lock().values_mut().filter(|job| job.pid == pid) {
            if job.root == "/" || under(&lower(&n.path), &job.root) {
                job.closed.insert(n.id.clone(), n.generation);
                job.touched = Instant::now();
            }
        }
    }
    pub(super) fn confirm(&self, batch: &str, n: &Node) -> bool {
        self.0.lock().get_mut(batch).is_some_and(|job| {
            job.touched = Instant::now();
            job.closed.get(&n.id) == Some(&n.generation)
        })
    }
    pub(super) fn title(&self, batch: &str) -> Result<String> {
        self.0
            .lock()
            .get(batch)
            .map(|v| v.title.clone())
            .context("copy registration expired")
    }
    pub(super) fn open_batches(&self) -> Vec<String> {
        let mut jobs = self.0.lock();
        jobs.retain(|_, v| v.touched.elapsed() < Duration::from_hours(24));
        jobs.keys().cloned().collect()
    }
}
impl Engine {
    pub(crate) fn copy_operation(&self, method: &str, args: &Value) -> Result<Value> {
        let config = self.config();
        ensure!(args["pool"] == config.pool, "pool changed");
        let id = super::batches::operation(args)?;
        let pid = u32::try_from(args["pid"].as_u64().context("missing PID")?)?;
        ensure!(pid != 0, "invalid PID");
        let mut jobs = self.copies.0.lock();
        if method == "transfer.begin" {
            let path = config.path(args["root"].as_str().context("missing destination")?)?;
            let title = if path == "/" {
                config.windows_path("/")
            } else {
                leaf(&path).to_owned()
            };
            let root = lower(&path);
            if let Some(job) = jobs.get(id) {
                ensure!(
                    job.pid == pid && job.root == root,
                    "operation already in use"
                );
            } else {
                jobs.insert(
                    id.to_owned(),
                    CopyJob {
                        pid,
                        root,
                        title,
                        closed: HashMap::new(),
                        touched: Instant::now(),
                    },
                );
            }
        } else if let Some(job) = jobs.get(id) {
            ensure!(job.pid == pid, "wrong writer");
            jobs.remove(id);
        }
        Ok(json!({"batch":id}))
    }
}
