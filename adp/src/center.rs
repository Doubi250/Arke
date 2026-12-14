//! Read models for the native transfer center. Existing upload checkpoints
//! and versioned cache blocks are the only sources of confirmed bytes.
mod batches;
mod copies;
pub(crate) use copies::Copies;
mod issues;
use crate::{db, engine::Engine, traffic::Lane};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

fn arg<'a>(args: &'a Value, k: &str) -> &'a str {
    args[k].as_str().unwrap_or_default()
}

fn page<'a>(
    args: &Value,
    len: usize,
    keys: impl Iterator<Item = &'a str>,
    mut row: impl FnMut(usize) -> Value,
) -> Value {
    let mut hash = DefaultHasher::new();
    for field in [
        "view",
        "query",
        "status",
        "account",
        "direction",
        "batch",
        "kind",
    ] {
        arg(args, field).hash(&mut hash);
    }
    let anchor = arg(args, "anchor");
    let mut found = None;
    for (i, key) in keys.enumerate() {
        key.hash(&mut hash);
        if !anchor.is_empty() && anchor == key {
            found = Some(i);
        }
    }
    let revision = format!("{:016x}", hash.finish());
    let size = args["limit"].as_u64().unwrap_or(100).clamp(1, 200) as usize;
    let reset = args["cursor"]["revision"]
        .as_str()
        .is_some_and(|r| r != revision);
    let offset = args["cursor"]["offset"]
        .as_u64()
        .or(args["offset"].as_u64())
        .unwrap_or(0) as usize;
    let start = if reset {
        found.map(|i| i / size * size).unwrap_or(offset)
    } else {
        offset
    }
    .min(len.saturating_sub(1) / size * size);
    let mut items = Vec::with_capacity(size);
    let mut bytes = 0;
    for i in start..len.min(start + size) {
        let item = row(i);
        bytes += item.to_string().len();
        if bytes > 14 * 1024 * 1024 && !items.is_empty() {
            break;
        }
        items.push(item);
    }
    let end = start + items.len();
    json!({"total":len,"items":items,"offset":start,"revision":revision,"reset":reset,
        "next":(end<len).then(||json!({"offset":end,"revision":revision}))})
}

// Only changed identities are projected under the SQL lock. The temporary
// log participates in rollback and is bounded even when the UI stays hidden.
type Rows = Arc<Vec<Arc<Task>>>;
#[derive(Default)]
pub(crate) struct TaskCache(parking_lot::Mutex<Option<Rows>>);

const FULL_REFRESH: usize = 512;
fn watch_tasks(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch("CREATE TEMP TABLE IF NOT EXISTS task_delta(node TEXT PRIMARY KEY)")?;
    for (table, column) in [
        ("nodes", "id"),
        ("uploads", "node"),
        ("blocks", "node"),
        ("transfer_members", "node"),
        ("app_jobs", "node"),
    ] {
        for (action, source) in [("INSERT", "NEW"), ("DELETE", "OLD"), ("UPDATE", "NEW")] {
            c.execute_batch(&format!("CREATE TEMP TRIGGER IF NOT EXISTS watch_{table}_{action}
                AFTER {action} ON main.{table} WHEN (SELECT count(*) FROM task_delta)<{FULL_REFRESH}
                BEGIN INSERT INTO task_delta VALUES({source}.{column}) ON CONFLICT(node) DO NOTHING; END;"))?;
        }
    }
    Ok(())
}

struct Task {
    id: String,
    key: String,
    path: String,
    account: String,
    generation: u64,
    kind: String,
    batch: String,
    binding: String,
    title: String,
    state: String,
    message: String,
    dir: bool,
    size: u64,
    done: u64,
}

impl Task {
    fn failed(&self) -> bool {
        matches!(self.state.as_str(), "failed" | "blocked" | "retry")
    }
    fn direction(&self) -> &'static str {
        if self.dir || matches!(self.state.as_str(), "delete" | "rename" | "restore") {
            "metadata"
        } else if self.kind == "upload" {
            "upload"
        } else {
            "download"
        }
    }
    fn matches(&self, args: &Value, q: &str, active: bool) -> bool {
        for (k, val) in [
            ("batch", &self.batch),
            ("binding_id", &self.binding),
            ("account", &self.account),
            ("kind", &self.kind),
        ] {
            if !arg(args, k).is_empty() && arg(args, k) != val {
                return false;
            }
        }
        let dir = arg(args, "direction");
        if !dir.is_empty() && dir != self.direction() {
            return false;
        }
        let selected = match arg(args, "status") {
            "" | "all" => true,
            "failed" => self.failed(),
            "active" => active,
            "queued" => {
                !active && !self.failed() && self.state != "conflict" && self.state != "done"
            }
            state => state == self.state,
        };
        selected
            && (q.is_empty()
                || self.path.to_lowercase().contains(q)
                || self.title.to_lowercase().contains(q))
    }
}

#[derive(Default)]
struct Group {
    first: usize,
    total: usize,
    matched: usize,
    completed: usize,
    failed: usize,
    conflicts: usize,
    active: usize,
    size: u64,
    done: u64,
    up: u64,
    down: u64,
    avg: u64,
    unknown: bool,
}

struct Rates {
    bg: HashMap<String, Value>,
    manual: HashMap<String, Value>,
    online: bool,
    paused: bool,
}
impl Rates {
    fn active(&self, t: &Task) -> Option<&Value> {
        if t.state == "done" {
            return None;
        }
        let flow = match t.kind.as_str() {
            "pin" => self.manual.get(&t.id),
            "refill" => self.bg.get(&t.id),
            _ => self.bg.get(&t.id).or_else(|| self.manual.get(&t.id)),
        };
        flow.filter(|f| f["generation"] == t.generation)
    }
    fn eta_rate(&self, t: &Task, flow: &Value) -> u64 {
        if !self.online || self.paused && !self.manual.contains_key(&t.id) {
            return 0;
        }
        flow["avg_bps"].as_u64().unwrap_or(0)
    }
}
fn eta(total: u64, done: u64, rate: u64) -> Option<u64> {
    (rate > 0 && total > done).then(|| (total - done).div_ceil(rate))
}
impl Engine {
    fn tasks(&self) -> Result<Rows> {
        let mut snapshot = self.task_cache.0.lock();
        let c = self.db.at("queue");
        if snapshot.is_none() {
            watch_tasks(&c)?;
        }
        let changed = c
            .prepare_cached("SELECT node FROM task_delta")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        if changed.is_empty()
            && let Some(rows) = snapshot.as_ref()
        {
            return Ok(rows.clone());
        }
        let sql = self.db.trace.time("queue", "sql");
        let incremental = snapshot.is_some() && changed.len() < FULL_REFRESH;
        let mut items = Self::query_tasks(&c, incremental)?;
        c.execute("DELETE FROM task_delta", [])?;
        drop(sql);
        drop(c);
        let _sort = self.db.trace.time("queue", "sort");
        let rows = snapshot.get_or_insert_with(Default::default);
        let cache = Arc::make_mut(rows);
        if incremental {
            cache.retain(|row| !changed.contains(&row.id));
            cache.append(&mut items);
        } else {
            *cache = items;
        }
        cache.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        Ok(rows.clone())
    }

    fn query_tasks(c: &rusqlite::Connection, incremental: bool) -> Result<Vec<Arc<Task>>> {
        // The common case scans outstanding rows and pins, never the entire namespace.
        let (start, outstanding, members, pins) = if incremental {
            (
                "WITH affected AS MATERIALIZED (SELECT n.* FROM task_delta d CROSS JOIN nodes n ON n.id=d.node)",
                "affected n",
                "affected n CROSS JOIN transfer_members m ON m.node=n.id",
                "affected n",
            )
        } else {
            (
                "",
                "nodes n INDEXED BY outstanding",
                "transfer_members m JOIN nodes n ON n.id=m.node",
                "nodes n INDEXED BY pins",
            )
        };
        let mut sql=c.prepare_cached(&format!(r#"{start}
            SELECT n.id,json_extract(n.data,'$.path'),coalesce(u.account,n.account),json_extract(n.data,'$.generation'),
             'upload',coalesce(m.batch,j.binding,''),coalesce(m.title,json_extract(folder.data,'$.path'),''),n.state,json_extract(n.data,'$.message'),
             n.dir,n.size,coalesce(u.done,0),coalesce(j.binding,'')
            FROM {outstanding}
            LEFT JOIN uploads u ON u.node=n.id AND u.generation=json_extract(n.data,'$.generation')
            LEFT JOIN transfer_members m ON m.node=n.id AND m.kind='upload'
            LEFT JOIN app_jobs j ON j.node=n.id AND j.generation=json_extract(n.data,'$.generation')
            LEFT JOIN app_roots a ON a.id=j.binding
            LEFT JOIN nodes folder ON folder.id=a.node
            WHERE n.state NOT IN ('clean','trashed','removed','replaced')
            UNION ALL
            SELECT n.id,json_extract(n.data,'$.path'),n.account,m.generation,m.kind,m.batch,m.title,m.state,m.error,
             n.dir,n.size,CASE WHEN m.state='done' THEN n.size ELSE
               (SELECT coalesce(sum(bytes),0) FROM blocks WHERE node=n.id AND version=m.version) END,''
            FROM {members}
            WHERE (m.kind='pin' AND n.state='clean') OR (m.kind='upload' AND m.state='done' AND n.state='clean')
            UNION ALL
            SELECT n.id,json_extract(n.data,'$.path'),n.account,json_extract(n.data,'$.generation'),
             'refill','','','queued','',0,n.size,
             (SELECT coalesce(sum(bytes),0) FROM blocks WHERE node=n.id AND version=json_extract(n.data,'$.version')) cached,''
            FROM {pins} WHERE n.pinned=1 AND n.dir=0 AND n.deleted=0 AND n.state='clean'
             AND NOT EXISTS(SELECT 1 FROM transfer_members WHERE node=n.id AND kind='pin')
             AND json_extract(n.data,'$.mime') NOT LIKE 'application/vnd.google-apps.%' AND n.size>cached
        "#))?;
        let mut items = vec![];
        let mut rows = sql.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let generation = r.get::<_, i64>(3)? as u64;
            let kind: String = r.get(4)?;
            let key = format!("{kind}:{id}:{generation}");
            items.push(Arc::new(Task {
                id,
                key,
                generation,
                kind,
                path: r.get(1)?,
                account: r.get(2)?,
                batch: r.get(5)?,
                binding: r.get(12)?,
                title: r.get(6)?,
                state: r.get(7)?,
                message: r.get(8)?,
                dir: r.get(9)?,
                size: r.get::<_, i64>(10)? as u64,
                done: r.get::<_, i64>(11)? as u64,
            }));
        }
        Ok(items)
    }
    pub(crate) fn transfer_page(&self, args: &Value) -> Result<Value> {
        let _total = self.db.trace.time("queue", "total");
        let config = self.config();
        let rates = Rates {
            bg: self.traffic.files(Lane::Background),
            manual: self.traffic.files(Lane::Manual),
            online: self.online(),
            paused: self.background_paused(),
        };
        let items = self.tasks()?;
        let grouped = arg(args, "view") == "grouped" && arg(args, "batch").is_empty();
        let q = arg(args, "query").trim().replace('\\', "/").to_lowercase();
        // Keep completed siblings as context only while their batch is open.
        // The UI must not depend on the timing of the housekeeping worker.
        let mut batches = HashMap::<&str, (usize, bool)>::new();
        for t in items.iter().filter(|t| !t.batch.is_empty()) {
            let (size, pending) = batches.entry(&t.batch).or_default();
            *size += 1;
            *pending |= t.state != "done";
        }
        let mut groups = HashMap::<&str, Group>::new();
        let mut rows = Vec::new();
        let mut matches = 0;
        for (i, t) in items.iter().enumerate() {
            let batch = batches.get(t.batch.as_str());
            if batch.is_some_and(|(_, pending)| !*pending) {
                continue;
            }
            let flow = rates.active(t);
            let selected = t.matches(args, &q, flow.is_some());
            matches += selected as usize;
            if !grouped || batch.is_none_or(|(size, _)| *size < 2) {
                if selected {
                    rows.push((t.key.as_str(), i, false));
                }
                continue;
            }
            let g = groups.entry(&t.batch).or_default();
            if g.total == 0 {
                g.first = i;
            }
            if selected && g.matched == 0 {
                rows.push((t.batch.as_str(), i, true));
            }
            g.total += 1;
            g.matched += selected as usize;
            g.failed += t.failed() as usize;
            g.conflicts += (t.state == "conflict") as usize;
            g.completed += (t.state == "done") as usize;
            g.unknown |= t.direction() == "metadata";
            g.size += t.size;
            g.done += t.done.min(t.size);
            if let Some(f) = flow {
                g.active += 1;
                g.up += f["up_bps"].as_u64().unwrap_or(0);
                g.down += f["down_bps"].as_u64().unwrap_or(0);
                g.avg += rates.eta_rate(t, f);
            }
        }
        let mut result = page(args, rows.len(), rows.iter().map(|r| r.0), |index| {
            let (key, i, group) = rows[index];
            let t = &items[i];
            if group {
                let g = &groups[key];
                let first = &items[g.first];
                let eta = if g.unknown || g.failed + g.conflicts > 0 {
                    None
                } else {
                    eta(g.size, g.done, g.avg)
                };
                return json!({"key":key,"batch":key,"binding_id":first.binding,"title":first.title,"kind":first.kind,"group":true,
                    "total":g.total,"matched":g.matched,"completed":g.completed,"failed":g.failed,"conflicts":g.conflicts,
                    "active":g.active>0,"size":g.size,"sent":g.done,"up_bps":g.up,"down_bps":g.down,
                    "eta":eta,"direction":first.direction(),"known":!g.unknown});
            }
            let flow = rates.active(t);
            let speed = flow.unwrap_or(&Value::Null);
            let known = t.direction() != "metadata";
            json!({"key":key,"batch":t.batch,"binding_id":t.binding,"id":t.id,"generation":t.generation,"kind":t.kind,
                "path":config.windows_path(&t.path),"account":t.account,"state":t.state,"message":t.message,
                "size":t.size,"sent":t.done.min(t.size),"active":flow.is_some(),"direction":t.direction(),"known":known,
                "failed":t.failed(),"up_bps":speed["up_bps"],"down_bps":speed["down_bps"],
                "eta":if known {eta(t.size,t.done,rates.eta_rate(t,speed))}else{None}})
        });
        result["matched"] = json!(matches);
        Ok(result)
    }
    pub(crate) fn activity_page(&self, args: &Value) -> Result<Value> {
        let config = self.config();
        let mut items: Vec<_> = self.traffic.files(Lane::Foreground).into_iter().collect();
        items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let c = self.db.lock();
        let mut err = None;
        let data = page(args, items.len(), items.iter().map(|r| r.0.as_str()), |i| {
            let (id, item) = &items[i];
            let mut data = item.clone();
            data["id"] = json!(id);
            match db::get(&c, id) {
                Ok(Some(n)) => {
                    data["path"] = json!(config.windows_path(&n.path));
                    data["size"] = json!(n.size);
                }
                Ok(None) => {}
                Err(e) => err = Some(e),
            }
            data
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(data)
    }
}
