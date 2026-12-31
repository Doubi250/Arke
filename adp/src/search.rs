//! In-memory file name search. SQLite remains authoritative for display and access decisions.
use crate::{db, engine::Engine, model::*};
pub(crate) mod content;
use anyhow::{Context, Result, ensure};
use arke_core::{
    index::PathMatcher,
    index_query::{BestBy, Query},
};
use parking_lot::Mutex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub struct Names {
    rows: Vec<(i64, String)>,
    generation: i64,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct Hit {
    pub path: String,
    pub id: String,
    pub directory: bool,
    pub size: u64,
    pub modified: i64,
    pub account: String,
    pub remote: bool,
    pub sources: Vec<String>,
    pub state: String,
    pub pinned: bool,
    pub readonly: bool,
    pub online_only: bool,
    pub score: u32,
}
#[derive(Default)]
struct Filter {
    words: Vec<memchr::memmem::Finder<'static>>,
    extension: String,
    account: String,
    offline: bool,
    recent: bool,
    pending: bool,
    conflict: bool,
    star: bool,
    shared: bool,
    pool: bool,
    doc: bool,
    kind: Option<bool>,
    content: String,
    min: u64,
    max: Option<u64>,
    modified_after: i64,
}
fn size(value: &str) -> Result<u64> {
    let index = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let n: u64 = value[..index].parse()?;
    n.checked_mul(match &value[index..] {
        "" | "b" => 1,
        "kb" | "kib" | "k" => 1024,
        "mb" | "mib" | "m" => MIB,
        "gb" | "gib" | "g" => GIB,
        "tb" | "tib" | "t" => 1024 * GIB,
        _ => anyhow::bail!("unknown size unit"),
    })
    .context("size overflow")
}
impl Filter {
    fn parse(query: &str) -> Result<Self> {
        let mut f = Self::default();
        for token in query.split_whitespace() {
            let term = lower(token);
            let (key, value) = term.split_once(':').unwrap_or(("", &term));
            match key {
                "cloud" => {
                    if !value.is_empty() {
                        f.words
                            .push(memchr::memmem::Finder::new(value).into_owned())
                    }
                }
                "pool" => {
                    f.pool = true;
                    if !value.is_empty() {
                        f.words
                            .push(memchr::memmem::Finder::new(value).into_owned());
                    }
                }
                "ext" => f.extension = value.trim_start_matches('.').into(),
                "account" => f.account = value.into(),
                "offline" => f.offline = true,
                "recent" => f.recent = true,
                "pending" => f.pending = true,
                "conflict" => f.conflict = true,
                "starred" => f.star = true,
                "shared" => f.shared = true,
                "gdoc" => f.doc = true,
                "gcontent" => f.content = value.into(),
                "folder" | "dir" => f.kind = Some(true),
                "file" => f.kind = Some(false),
                "size" => {
                    if let Some(v) = value.strip_prefix('>') {
                        f.min = size(v)?.saturating_add(1)
                    } else if let Some(v) = value.strip_prefix('<') {
                        f.max = Some(size(v)?.saturating_sub(1))
                    } else {
                        f.min = size(value)?;
                        f.max = Some(f.min)
                    }
                }
                "dm" | "modified" => {
                    let t = jiff::Zoned::now();
                    let day = match value {
                        "today" => t.date(),
                        "yesterday" => t.date().yesterday()?,
                        _ => value.parse::<jiff::civil::Date>()?,
                    };
                    f.modified_after = day
                        .to_zoned(t.time_zone().clone())?
                        .timestamp()
                        .as_millisecond();
                }
                _ => f
                    .words
                    .push(memchr::memmem::Finder::new(term.trim_matches('"')).into_owned()),
            }
        }
        Ok(f)
    }
    fn score(&self, name: &str) -> Option<u32> {
        let mut score = 100;
        for w in &self.words {
            let pos = w.find(name.as_bytes())?;
            score += if name.len() == w.needle().len() {
                900
            } else if pos == 0 {
                500
            } else {
                220
            };
        }
        if !self.extension.is_empty()
            && !name
                .rsplit_once('.')
                .is_some_and(|(_, ext)| self.extension.split([';', ',']).any(|x| x == ext))
        {
            return None;
        }
        Some(score)
    }
    fn matches(&self, n: &Node) -> bool {
        (!self.offline || n.pinned)
            && (!self.pending || n.state != "clean")
            && (!self.conflict || n.state == "conflict")
            && (!self.doc || n.virtual_doc())
            && (!self.pool || !source(&n.path))
            && (self.account.is_empty() || self.account.eq_ignore_ascii_case(&n.account))
            && self.kind.is_none_or(|d| n.dir == d)
            && n.size >= self.min
            && self.max.is_none_or(|v| n.size <= v)
            && n.modified >= self.modified_after
    }
}
impl Names {
    fn refresh(&mut self, c: &Connection) -> Result<()> {
        let revision: i64 =
            c.query_row("SELECT val FROM revisions WHERE id=1", [], |r| r.get(0))?;
        if self.generation == revision && !self.rows.is_empty() {
            return Ok(());
        }
        if self.rows.is_empty() || revision - self.generation > 10000 {
            let mut stmt=c.prepare("SELECT rowid,name FROM nodes WHERE deleted=0 AND key!='/' AND key!='/@accounts' ORDER BY rowid")?;
            self.rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
        } else {
            let mut stmt=c.prepare("SELECT rowid,name,deleted FROM nodes WHERE rowid IN (SELECT row FROM changed WHERE rev>?)")?;
            let mut changes = stmt.query([self.generation])?;
            while let Some(r) = changes.next()? {
                let rowid = r.get(0)?;
                let name: String = r.get(1)?;
                let deleted: bool = r.get(2)?;
                match self.rows.binary_search_by_key(&rowid, |r| r.0) {
                    Ok(i) if deleted => {
                        self.rows.remove(i);
                    }
                    Ok(i) => self.rows[i].1 = name,
                    Err(i) if !deleted => self.rows.insert(i, (rowid, name)),
                    _ => {}
                }
            }
        }
        self.generation = revision;

        Ok(())
    }
}
impl Engine {
    pub fn search(&self, q: &str, limit: usize, cancel: &AtomicBool) -> Result<Vec<Hit>> {
        self.search_under(q, limit, None, true, cancel)
    }
    pub fn search_under(
        &self,
        q: &str,
        limit: usize,
        root: Option<&str>,
        hidden: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<Hit>> {
        self.search_filtered(q, limit, root, hidden, None, cancel)
    }
    pub(crate) fn search_filtered(
        &self,
        q: &str,
        limit: usize,
        root: Option<&str>,
        hidden: bool,
        native: Option<Query>,
        cancel: &AtomicBool,
    ) -> Result<Vec<Hit>> {
        let prefix = root
            .map(|path| content::prefix(&self.config(), path))
            .transpose()?;
        ensure!((1..=5000).contains(&limit), "limit must be in 1..=5000");
        let f = Filter::parse(q)?;
        let mut content = HashSet::new();
        if !f.content.is_empty() {
            ensure!(self.online(), "full text search requires network");
            let accounts = db::accounts(&self.db.lock())?;
            for a in accounts.into_iter().filter(|a| {
                a.active() && (f.account.is_empty() || a.alias.eq_ignore_ascii_case(&f.account))
            }) {
                let window = self.full_text(&a, &f.content, (limit * 4).max(1000), cancel)?;
                content.extend(window.ids.into_iter().map(|id| (a.alias.clone(), id)));
            }
        }
        let best = native.as_ref().map_or(BestBy::Match, |q| q.best);
        // Higher scores first, then catalogue order (most recently opened for recent:).
        // Only retained hits need remote IDs for deduplication.
        let mut found = BTreeMap::<(Reverse<u32>, usize), (String, Hit)>::new();
        let mut seen = HashMap::new();
        let mut candidates = vec![];
        // Score names in the in-memory catalogue before applying the result limit.
        // Queries with a parent component also need the full path from SQLite.
        let mut matcher = native.as_ref().and_then(PathMatcher::new);
        let mut path_matcher = if native
            .as_ref()
            .is_some_and(|q| q.text.contains(['/', '\\']))
        {
            matcher.take()
        } else {
            None
        };
        let mut resolve = |rows: &mut Vec<(usize, i64, u32)>| -> Result<bool> {
            let c = self.db.at("search");
            let mut stmt =
                c.prepare_cached("SELECT data FROM nodes WHERE rowid=? AND deleted=0")?;
            for (idx, row, mut score) in rows.drain(..) {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(true);
                }
                let mut result = stmt.query([row])?;
                let Some(raw) = result.next()? else { continue };
                let n: Node = serde_json::from_str(raw.get_ref(0)?.as_str()?)?;
                let modified = (n.modified / 1000).clamp(0, i64::from(u32::MAX)) as u32;
                let place = best.place(modified, n.size);
                // A later tie cannot displace an earlier row. Avoid even the metadata
                // lookups for items already outside the top results.
                if let Some(value) = place
                    && found.len() == limit
                    && found
                        .last_key_value()
                        .is_some_and(|(_, (_, hit))| value <= hit.score)
                {
                    continue;
                }
                if source(&n.path)
                    && !prefix.as_ref().is_some_and(|p| source(p))
                    && (f.account.is_empty()
                        || db::bound(&c, &n.account, &n.remote)?
                            .is_some_and(|node| node.account == n.account))
                {
                    continue;
                }
                if !content::in_scope(&n.path, prefix.as_deref())
                    || (!hidden && n.attr & 2 != 0)
                    || !f.matches(&n)
                    || native.as_ref().is_some_and(|query| {
                        !query.accepts(n.name(), n.dir, n.size, n.modified / 1000)
                    })
                    || !f.content.is_empty()
                        && !content.contains(&(n.account.clone(), n.remote.clone()))
                {
                    continue;
                }
                let offline_ready = if n.pinned {
                    let (ready, total) = db::offline_counts(&c, &n)?;
                    ready == total
                } else {
                    false
                };
                if f.offline && !offline_ready {
                    continue;
                }
                let path = self.config().windows_path(&n.path);
                if let Some(m) = &mut path_matcher {
                    let Some((value, _)) = m.matches(std::path::Path::new(&path)) else {
                        continue;
                    };
                    score = value;
                }
                if f.star || f.shared {
                    let Some(o) = db::object(&c, &n.account, &n.remote)? else {
                        continue;
                    };
                    if f.star && !o.starred || f.shared && o.owned_by_me {
                        continue;
                    }
                }
                let score = place.unwrap_or(score);
                let rank = (Reverse(score), idx);
                let mut sources = vec![n.account.clone()];
                if !n.remote.is_empty() && f.account.is_empty() {
                    if let Some(&prior) = seen.get(&n.remote) {
                        if prior <= rank {
                            continue;
                        }
                        found.remove(&prior);
                    }
                    seen.insert(n.remote.clone(), rank);
                    let mut origins=c.prepare_cached("SELECT DISTINCT account FROM nodes WHERE remote=? AND deleted=0 AND remote!='' ORDER BY account")?;
                    sources = origins
                        .query_map([&n.remote], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                }
                let hit = Hit {
                    path,
                    id: n.id,
                    directory: n.dir,
                    size: n.size,
                    modified: n.modified,
                    account: n.account,
                    remote: !n.remote.is_empty(),
                    sources,
                    pinned: n.pinned,
                    readonly: n.readonly,
                    online_only: !n.dir && !offline_ready && n.state == "clean",
                    state: n.state,
                    score,
                };
                found.insert(rank, (n.remote, hit));
                if found.len() > limit
                    && let Some((_, (remote, _))) = found.pop_last()
                {
                    seen.remove(&remote);
                }
                // Preserve the early stop for unsorted queries and the CLI.
                if best == BestBy::Match && found.len() == limit {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let _total = self.db.trace.time("search", "total");
        let mut names = self.names.lock();
        let recent;
        let rows = if f.recent {
            self.flush_recents()?;
            let c = self.db.lock();
            recent=c.prepare_cached("SELECT nodes.rowid,name FROM recents JOIN nodes ON recents.node=nodes.id WHERE deleted=0 ORDER BY touched DESC LIMIT 5000")?
              .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            &recent
        } else {
            names.refresh(&self.db.at("search"))?;
            &names.rows
        };
        for (idx, (row, name)) in rows.iter().enumerate() {
            if idx % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                return Ok(vec![]);
            }
            if let Some(mut score) = f.score(name) {
                if let Some(m) = &mut matcher {
                    let Some((value, _)) = m.matches(std::path::Path::new(name)) else {
                        continue;
                    };
                    score = value;
                }
                candidates.push((idx, *row, score));
                if candidates.len() >= 128 && resolve(&mut candidates)? {
                    break;
                }
            }
        }
        if !candidates.is_empty() {
            resolve(&mut candidates)?;
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        Ok(found.into_values().map(|(_, hit)| hit).collect())
    }
    pub fn search_cache() -> Mutex<Names> {
        Mutex::new(Names::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arke_sorts_across_batches_before_limiting_and_deduplicates() -> Result<()> {
        let (_temp, _drive, pool) = crate::lab_tests::lab(2)?;
        assert_eq!(pool.summary()?["arke_sort"], true);
        {
            let db = pool.db.lock();
            let tx = db.unchecked_transaction()?;
            // All four winning rows arrive after a complete batch of 128 ordinary hits.
            let add = |name: &str, account: &str, remote: &str, size: u64, seconds: i64| {
                let mut n = Node::new(&format!("/report-{name}"), false);
                n.account = account.into();
                n.remote = remote.into();
                n.size = size;
                n.modified = seconds * 1000 + 123;
                db::save(&tx, &n)
            };
            for i in 0..128 {
                add(
                    &format!("{i}.txt"),
                    "A",
                    &format!("r{i}"),
                    100,
                    1_700_000_000,
                )?;
            }
            add("largest.txt", "B", "r0", 1000, 1_700_000_000)?;
            add("smallest.txt", "A", "small", 1, 1_700_000_000)?;
            add("newest.txt", "A", "new", 100, 1_800_000_000)?;
            add("oldest.txt", "A", "old", 100, 1_600_000_000)?;
            add("excluded.bin", "A", "skip", 2000, 1_900_000_000)?;
            tx.commit()?;
        }
        let cancel = AtomicBool::new(false);
        let query = |best: Option<&str>| {
            let mut args = json!({"query":"cloud:", "arke":"report ext:txt", "limit":2});
            if let Some(best) = best {
                args["best"] = json!(best);
            }
            pool.dispatch("search.query", &args, &cancel)
        };
        assert_eq!(query(None)?, query(Some("match"))?);
        for (order, expected) in [
            ("newest", BestBy::Newest.place(1_800_000_000, 100)),
            ("oldest", BestBy::Oldest.place(1_600_000_000, 100)),
            ("largest", BestBy::Largest.place(1_700_000_000, 1000)),
            ("smallest", BestBy::Smallest.place(1_700_000_000, 1)),
        ] {
            let hits = query(Some(order))?;
            assert_eq!(hits.as_array().unwrap().len(), 2);
            assert!(
                hits[0]["path"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("report-{order}.txt"))
            );
            assert_eq!(hits[0]["score"], json!(expected));
            if order == "largest" {
                assert_eq!(hits[0]["sources"], json!(["A", "B"]));
                assert!(hits[1]["path"].as_str().unwrap().ends_with("report-1.txt"));
            }
        }
        assert!(query(Some("not-a-sort")).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(query(Some("largest"))?, json!([]));
        Ok(())
    }

    #[test]
    fn case_size_and_extension() -> Result<()> {
        let f = Filter::parse("cloud: Hello ext:pdf;png size:>1gb")?;
        assert!(f.score("hello world.pdf").is_some());
        assert!(f.score("hello world.docx").is_none());
        assert_eq!(f.min, GIB + 1);
        Ok(())
    }
}
