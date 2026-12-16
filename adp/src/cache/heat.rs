//! In-memory tie breaker for ordinary LRU capacity pressure only.
//! A contiguous read on one open handle counts once, even when it takes
//! minutes. Independent readers share a per-version time window.
use super::*;
use std::{
    collections::{BTreeSet, HashMap},
    time::Instant,
};
const MAX: usize = 16_384;
#[derive(Default)]
pub(super) struct Position(parking_lot::Mutex<Option<(String, u64)>>);
impl Position {
    pub(super) fn starts(&self, version: &str, offset: u64, len: u64) -> bool {
        let mut position = self.0.lock();
        if let Some((v, end)) = position.as_mut()
            && v == version
        {
            let new = *end != offset;
            *end = offset + len;
            return new;
        }
        *position = Some((version.to_owned(), offset + len));
        true
    }
}
struct Hit {
    version: String,
    last: Instant,
    hits: u8,
}
impl Hit {
    fn decayed(&self, time: Instant) -> u8 {
        let hours = time.saturating_duration_since(self.last).as_secs() / 3600;
        self.hits >> hours.min(8)
    }
}
#[derive(Default)]
pub(crate) struct Heat {
    by_id: HashMap<String, Hit>,
    oldest: BTreeSet<(Instant, String)>,
}
impl Heat {
    pub(super) fn record(&mut self, n: &Node, time: Instant) {
        let mut hits = 1;
        if let Some(hit) = self.by_id.get(&n.id) {
            if hit.version == n.version {
                if time.saturating_duration_since(hit.last).as_secs() < 30 {
                    return;
                }
                hits = (1 + hit.decayed(time)).min(8);
            }
            self.oldest.remove(&(hit.last, n.id.clone()));
        } else if self.by_id.len() == MAX {
            let (_, old) = self.oldest.pop_first().unwrap();
            self.by_id.remove(&old);
        }
        self.oldest.insert((time, n.id.clone()));
        self.by_id.insert(
            n.id.clone(),
            Hit {
                version: n.version.clone(),
                last: time,
                hits,
            },
        );
    }
    pub(super) fn priority(&self, id: &str, version: &str, time: Instant) -> u8 {
        self.by_id
            .get(id)
            .filter(|h| h.version == version)
            .map_or(0, |h| h.decayed(time).saturating_sub(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab_tests::{members, put};
    use std::time::Duration;
    #[test]
    fn clock_contiguous_reads_decay_and_bound() {
        let mut heat = Heat::default();
        let mut n = Node::new("/a", false);
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let pos = Position::default();
        assert!(pos.starts("1", 77, 10));
        assert!(!pos.starts("1", 87, 20));
        assert!(pos.starts("1", 88, 5));
        assert!(pos.starts("2", 93, 1));
        for i in 0..30 {
            heat.record(&n, at(i));
        }
        assert_eq!(heat.priority(&n.id, &n.version, at(29)), 0);
        heat.record(&n, at(30));
        assert_eq!(heat.priority(&n.id, &n.version, at(30)), 1);
        assert_eq!(heat.priority(&n.id, &n.version, at(3630)), 0);
        n.version = "different".into();
        assert_eq!(heat.priority(&n.id, &n.version, at(30)), 0);
        heat.record(&n, at(31));
        assert_eq!(heat.priority(&n.id, &n.version, at(31)), 0);
        let first = n.id.clone();
        for i in 0..MAX {
            n.id = i.to_string();
            heat.record(&n, at(32 + i as u64));
        }
        assert_eq!(heat.oldest.len(), MAX);
        assert_eq!(heat.by_id.len(), MAX);
        assert!(!heat.by_id.contains_key(&first));
    }
    #[test]
    fn user_only_and_pressure_respects_policy() -> Result<()> {
        for (policy, minimum, retain) in [
            ("lru", 0, true),
            ("lru", 1, false),
            ("week", 0, false),
            ("month", 0, false),
            ("manual", 0, false),
        ] {
            let (_root, _, p) = members(2)?;
            let a = put(&p, "/a", b"aaaa")?;
            let b = put(&p, "/b", b"bbbb")?;
            let mut buf = [0u8; 2];
            p.read_content(&a.id, 1, &mut buf)?;
            p.read_cached(&b, 2, &mut buf)?;
            p.read(&a.id, 99, &mut buf)?;
            assert!(p.heat.lock().by_id.is_empty());
            p.heat
                .lock()
                .record(&a, Instant::now() - Duration::from_secs(31));
            p.read(&a.id, 1, &mut buf)?;
            assert_eq!(p.heat.lock().priority(&a.id, &a.version, Instant::now()), 1);
            p.db.lock().execute(
                "UPDATE blocks SET touched=? WHERE node=?",
                params![now() - 10000, a.id],
            )?;
            {
                let mut config = p.cfg.write();
                let config = std::sync::Arc::make_mut(&mut config);
                config.cleanup = policy.into();
                config.cache_max = 4;
            }
            p.evict(minimum)?;
            assert_eq!(p.cache_bytes(&a)? != 0, retain, "{policy}/{minimum}");
            assert_eq!(p.cache_bytes(&b)? != 0, !retain);
            p.evict(4)?;
            assert_eq!(p.cache_bytes(&a)? + p.cache_bytes(&b)?, 0);
        }
        Ok(())
    }
}
