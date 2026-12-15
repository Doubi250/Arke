//! A single on-demand report. Only the owner pipe can create or page a report.
//! No Drive or cache client is passed to the scanner.
use crate::{db, engine::Engine, model::*};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(600);
const MAX_PAGE: usize = 50;

#[derive(Default)]
pub(crate) struct Reports(Mutex<Option<Job>>);
struct Job {
    id: String,
    cancel: Arc<AtomicBool>,
    since: Instant,
    result: Option<Result<Report, String>>,
}
impl Reports {
    pub fn invalidate(&self) {
        invalidate(&mut self.0.lock());
    }
    fn expire(&self) {
        let mut slot = self.0.lock();
        if slot.as_ref().is_some_and(|j| j.since.elapsed() >= TTL) {
            invalidate(&mut slot);
        }
    }
}
fn invalidate(slot: &mut Option<Job>) {
    if let Some(job) = slot {
        job.cancel.store(true, Relaxed);
        // Keep the slot occupied until the scan has dropped its read transaction.
        if job.result.is_some() {
            *slot = None;
        }
    }
}
#[derive(Default)]
struct Report {
    at: String,
    elapsed_ms: u64,
    examined: u64,
    excluded: u64,
    empty: u64,
    missing: u64,
    aliases: u64,
    bytes: u64,
    groups: Vec<Group>,
}
struct Group {
    size: u64,
    items: Vec<Member>,
}
struct Member {
    id: String,
    path: String,
    account: String,
    remote: String,
    version: String,
}
impl Member {
    fn matches(&self, n: &Node) -> bool {
        !n.deleted
            && n.state == "clean"
            && n.path == self.path
            && n.remote == self.remote
            && n.account == self.account
            && n.version == self.version
    }
}
struct Candidate {
    key: (u64, String),
    member: Member,
}
fn wal_len(file: &Path) -> Result<u64> {
    match file.metadata() {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn scan(home: &Path, root: &str, cancel: &AtomicBool, stop: &AtomicBool) -> Result<Report> {
    let began = Instant::now();
    let wal = home.join("metadata/pool.db-wal");
    let initial = wal_len(&wal)?;
    let mut report = Report::default();
    let mut data = Vec::new();
    let mut budget = 0;
    {
        let c = db::snapshot(home)?;
        let root = db::resolve(&c, root)?;
        ensure!(
            root.dir && !source(&root.path),
            "select a unified directory"
        );
        report.at = jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let mut ids = HashSet::new();
        let mut stmt = c.prepare(
            "SELECT n.data,o.data,r.remote IS NOT NULL OR d.remote IS NOT NULL
             FROM nodes n
             LEFT JOIN objects o ON o.account=n.account AND o.remote=n.remote
             LEFT JOIN retained r ON r.account=n.account AND r.remote=n.remote
             LEFT JOIN deferred_projections d ON d.account=n.account AND d.remote=n.remote
             WHERE n.key>=?1||'/' AND n.key<?1||'0' AND n.deleted=0 AND n.dir=0
               AND n.key NOT GLOB '/@accounts/*'",
        )?;
        let key = lower(&root.path);
        let mut rows = stmt.query([key.trim_end_matches('/')])?;
        while let Some(row) = rows.next()? {
            if report.examined.is_multiple_of(128) {
                ensure!(!cancel.load(Relaxed) && !stop.load(Relaxed), "cancelled");
                ensure!(
                    began.elapsed() < Duration::from_secs(30)
                        && wal_len(&wal)?.saturating_sub(initial) <= 64 * MIB,
                    "snapshot budget reached, select a smaller folder"
                );
            }
            report.examined += 1;
            let n: Node = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if n.virtual_doc()
                || n.state != "clean"
                || n.remote.is_empty()
                || row.get::<_, bool>(2)?
                || matches!(row.get_ref(1)?, rusqlite::types::ValueRef::Null)
            {
                report.excluded += 1;
                continue;
            }
            let o: Remote = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            if o.trashed
                || !o.owned_by_me
                || o.mime_type.starts_with("application/vnd.google-apps.")
                || o.id != n.remote
                || n.version.is_empty()
                || !o.matches_version(&n.version)
            {
                report.excluded += 1;
                continue;
            }
            if !ids.insert(o.id) {
                report.aliases += 1;
                continue;
            }
            budget += 96 + n.remote.len();
            ensure!(
                budget <= 80 * MIB as usize,
                "memory budget reached, select a smaller folder"
            );
            if o.size.as_deref().and_then(|s| s.parse::<u64>().ok()) != Some(n.size) {
                report.missing += 1;
                continue;
            }
            if n.size == 0 {
                report.empty += 1;
                continue;
            }
            if o.sha256_checksum.len() != 64
                || !o.sha256_checksum.bytes().all(|b| b.is_ascii_hexdigit())
            {
                report.missing += 1;
                continue;
            }
            // Include growth slack for the vector, ID set and group index.
            budget += 380
                + n.path.len()
                + n.id.len()
                + n.remote.len()
                + n.version.len()
                + n.account.len();
            ensure!(
                budget <= 80 * MIB as usize,
                "memory budget reached, select a smaller folder"
            );
            data.push(Candidate {
                key: (n.size, o.sha256_checksum.to_ascii_lowercase()),
                member: Member {
                    id: n.id,
                    path: n.path,
                    account: n.account,
                    remote: n.remote,
                    version: n.version,
                },
            });
        }
        ensure!(
            wal_len(&wal)?.saturating_sub(initial) <= 64 * MIB,
            "snapshot budget reached, select a smaller folder"
        );
    }
    // Sorting and all UI paging happen after SQLite has released the snapshot.
    data.sort_unstable_by(|a, b| {
        a.key
            .cmp(&b.key)
            .then_with(|| a.member.path.cmp(&b.member.path))
    });
    let mut data = data.into_iter().peekable();
    while let Some(first) = data.next() {
        ensure!(!cancel.load(Relaxed) && !stop.load(Relaxed), "cancelled");
        if data.peek().is_none_or(|x| x.key != first.key) {
            continue;
        }
        let mut group = Group {
            size: first.key.0,
            items: vec![first.member],
        };
        while let Some(extra) = data.next_if(|x| x.key == first.key) {
            report.bytes += group.size;
            group.items.push(extra.member);
        }
        report.groups.push(group);
    }
    report
        .groups
        .sort_by_key(|g| std::cmp::Reverse(g.size * (g.items.len() - 1) as u64));
    report.elapsed_ms = began.elapsed().as_millis() as u64;
    Ok(report)
}

fn number(args: &Value, key: &str) -> Result<usize> {
    Ok(usize::try_from(
        args[key].as_u64().context("invalid report position")?,
    )?)
}
impl Report {
    fn page(&self, args: &Value, cfg: &Config) -> Result<Value> {
        let offset = args
            .get("offset")
            .map_or(Ok(0), |_| number(args, "offset"))?;
        let limit = args["limit"]
            .as_u64()
            .unwrap_or(50)
            .clamp(1, MAX_PAGE as u64) as usize;
        let selection = if args["group"].is_null() {
            None
        } else {
            Some(
                self.groups
                    .get(number(args, "group")?)
                    .context("unknown group")?,
            )
        };
        let total = selection.map_or(self.groups.len(), |g| g.items.len());
        let mut size = 0;
        let mut entries = Vec::new();
        for i in offset..total.min(offset.saturating_add(limit)) {
            let row = if let Some(g) = selection {
                let item = &g.items[i];
                json!({"index":i,"account":item.account,"path":cfg.windows_path(&item.path),"size":g.size})
            } else {
                let group = &self.groups[i];
                json!({"index":i,"count":group.items.len(),"size":group.size,"bytes":group.size*(group.items.len()-1) as u64,
                    "path":cfg.windows_path(&group.items[0].path)})
            };
            size += serde_json::to_vec(&row)?.len();
            if size > 8 * MIB as usize {
                ensure!(!entries.is_empty(), "path exceeds report page budget");
                break;
            }
            entries.push(row);
        }
        Ok(
            json!({"state":"done","at":self.at,"elapsed_ms":self.elapsed_ms,"examined":self.examined,"excluded":self.excluded,
            "empty":self.empty,"missing":self.missing,"aliases":self.aliases,"bytes":self.bytes,
            "groups":self.groups.len(),"group":args["group"],"offset":offset,"total":total,"items":entries}),
        )
    }
}

impl Engine {
    pub fn expire_reports(&self) {
        self.reports.expire();
    }
    pub(crate) fn report_call(&self, method: &str, args: &Value) -> Result<Value> {
        self.expire_reports();
        // Account removal acquires the database first, then invalidates reports.
        let lookup = (method == "duplicate.locate").then(|| self.db.lock());
        let mut slot = self.reports.0.lock();
        if method == "duplicate.start" {
            ensure!(slot.is_none(), "a duplicate report is already open");
            let root = if let Some(path) = args["root"].as_str() {
                self.config().path(path)?
            } else {
                self.validation
                    .as_ref()
                    .map_or_else(|| "/".to_owned(), |v| v.root.clone())
            };
            self.permit_write(&root)?;
            let id = uuid();
            let cancel = Arc::new(AtomicBool::new(false));
            let home = self.home.clone();
            let stop = self.stop.clone();
            let state = self.reports.clone();
            let flag = cancel.clone();
            std::thread::Builder::new()
                .name("adp-duplicates".into())
                .spawn(move || {
                    let result = scan(&home, &root, &flag, &stop).map_err(|e| e.to_string());
                    let mut active = state.0.lock();
                    if flag.load(Relaxed) || stop.load(Relaxed) {
                        *active = None;
                    } else if let Some(job) = active.as_mut() {
                        job.result = Some(result);
                    }
                })?;
            *slot = Some(Job {
                id: id.clone(),
                since: Instant::now(),
                cancel,
                result: None,
            });
            return Ok(json!({"report":id,"state":"running"}));
        }
        let job = slot
            .as_ref()
            .filter(|job| args["report"] == job.id)
            .context("report expired, scan again")?;
        if method == "duplicate.cancel" {
            invalidate(&mut slot);
            return Ok(json!({"state":"cancelled"}));
        }
        ensure!(!job.cancel.load(Relaxed), "report cancelled");
        let Some(result) = job.result.as_ref() else {
            return Ok(json!({"state":"running"}));
        };
        let report = result.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        if let Some(c) = lookup {
            let group = number(args, "group")?;
            let index = number(args, "index")?;
            let item = report
                .groups
                .get(group)
                .and_then(|g| g.items.get(index))
                .context("unknown report member")?;
            let n = db::node(&c, &item.id)?;
            ensure!(item.matches(&n), "item changed, scan again");
            return Ok(json!({"path":self.config().windows_path(&n.path)}));
        }
        report.page(args, &self.config())
    }
}

#[cfg(test)]
pub(crate) mod tests;
