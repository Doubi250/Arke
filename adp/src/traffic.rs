//! File traffic only. Local I/O, provider acknowledgements and metadata are not wire bytes.
//! A synchronous provider call inherits its caller's lane. Streaming readers carry
//! an explicit clone across thread boundaries (and never depend on thread identity).
use crate::{engine::Engine, model::Node};
use anyhow::{Context, Result, ensure};
use parking_lot::{Condvar, Mutex};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Policy {
    pub revision: u64,
    pub paused: bool,
    pub up_bps: u64,
    pub down_bps: u64,
}
#[derive(Debug)]
pub(crate) struct Parked;
impl std::fmt::Display for Parked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("background synchronization paused")
    }
}
impl std::error::Error for Parked {}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum Lane {
    Background,
    Manual,
    Foreground,
}
impl Lane {
    pub fn name(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Manual => "manual",
            Self::Foreground => "foreground",
        }
    }
}

#[derive(Default)]
struct Window {
    // Bin by monotonic quarter-seconds. A ten second sample is also kept for ETA.
    samples: VecDeque<(u64, [u64; 2])>,
    total: [u64; 2],
    observed_ms: [i64; 2],
}
impl Window {
    fn add(&mut self, t: u64, up: bool, bytes: u64) {
        if self.samples.back().is_none_or(|v| v.0 != t) {
            self.samples.push_back((t, [0, 0]));
            while self
                .samples
                .front()
                .is_some_and(|v| t.saturating_sub(v.0) >= 40)
            {
                self.samples.pop_front();
            }
        }
        let i = up as usize;
        self.samples.back_mut().unwrap().1[i] += bytes;
        self.total[i] += bytes;
    }
    fn rate(&self, t: u64, span: u64) -> [u64; 2] {
        let mut result = [0; 2];
        for (_, bytes) in self
            .samples
            .iter()
            .rev()
            .take_while(|(then, _)| t.saturating_sub(*then) < span)
        {
            for i in 0..2 {
                result[i] += bytes[i];
            }
        }
        result.map(|n| n * 4 / span.min(t + 1))
    }
    fn json(&self, t: u64) -> Value {
        let [down, up] = self.rate(t, 12);
        let [down_bytes, up_bytes] = self.total;
        json!({"down_bps":down,"up_bps":up,"down_bytes":down_bytes,"up_bytes":up_bytes})
    }
}
#[derive(Default)]
struct Record {
    bytes: Window,
    notified: [Option<Instant>; 2],
    last: u64,
    open: usize,
    writing: bool,
    generation: u64,
    start: u64,
}
impl Record {
    fn restart_estimate(&mut self, tick: u64) {
        self.bytes.samples.clear();
        self.start = tick;
    }
    fn estimate(&self, t: u64) -> u64 {
        let span = t.saturating_sub(self.start) + 1;
        if span < 12 || self.bytes.samples.len() < 3 {
            return 0;
        }
        let direction = self.writing as usize;
        let recent = self.bytes.rate(t, 12)[direction];
        let average = self.bytes.rate(t, span.min(40))[direction];
        // An interrupted flow or a step change needs fresh samples. Never
        // extrapolate the pre-interruption speed into a new estimate.
        if recent == 0 || recent > average.saturating_mul(2) || average > recent.saturating_mul(2) {
            return 0;
        }
        average
    }
}
#[derive(Default)]
struct Stats {
    files: HashMap<(Lane, String), Record>,
    totals: [Window; 3],
    swept: u64,
}
impl Stats {
    fn sweep(&mut self, t: u64) {
        if t > self.swept + 3 {
            self.files
                .retain(|_, r| r.open > 0 || t.saturating_sub(r.last) < 12);
            self.swept = t;
        }
    }
}
struct Budget {
    at: Instant,
    available: f64,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            at: Instant::now(),
            available: 0.,
        }
    }
}
#[derive(Default)]
struct Control {
    policy: Policy,
    budgets: [Budget; 2],
    ticket: u64,
    waiters: [VecDeque<u64>; 2],
    // A reader waiting on a background block or a Windows cloud flush can take it over.
    demand: HashMap<String, usize>,
}
pub(crate) struct Monitor {
    events: Arc<crate::events::Events>,
    start: Instant,
    stats: Mutex<Stats>,
    control: Mutex<Control>,
    changed: Condvar,
    online: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Monitor {
    pub fn load(
        c: &Connection,
        online: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        events: Arc<crate::events::Events>,
    ) -> Result<Arc<Self>> {
        let policy = c.query_row(
            "SELECT revision,paused,up_bps,down_bps FROM transfer_policy WHERE id=1",
            [],
            |r| {
                Ok(Policy {
                    revision: r.get::<_, i64>(0)? as u64,
                    paused: r.get(1)?,
                    up_bps: r.get::<_, i64>(2)? as u64,
                    down_bps: r.get::<_, i64>(3)? as u64,
                })
            },
        )?;
        Ok(Arc::new(Self {
            events,
            start: Instant::now(),
            stats: Mutex::default(),
            control: Mutex::new(Control {
                policy,
                ..Default::default()
            }),
            changed: Condvar::new(),
            online,
            stop,
        }))
    }
    pub fn policy(&self) -> Policy {
        self.control.lock().policy
    }
    pub fn wake(&self) {
        self.changed.notify_all();
    }
    pub(crate) fn reset_rates(&self, background_only: bool, directions: [bool; 2]) {
        let t = self.tick();
        let mut stats = self.stats.lock();
        for ((lane, _), r) in &mut stats.files {
            if (!background_only || *lane == Lane::Background) && directions[r.writing as usize] {
                r.restart_estimate(t);
            }
        }
        for (index, window) in stats.totals.iter_mut().enumerate() {
            if !background_only || index == Lane::Background as usize {
                for (_, rates) in &mut window.samples {
                    for i in 0..2 {
                        if directions[i] {
                            rates[i] = 0;
                        }
                    }
                }
            }
        }
    }
    fn tick(&self) -> u64 {
        (self.start.elapsed().as_millis() / 250) as u64
    }
    pub fn demand(&self, id: &str) -> Demand<'_> {
        let key = id.to_owned();
        *self.control.lock().demand.entry(key.clone()).or_default() += 1;
        self.wake();
        Demand { monitor: self, key }
    }
    // No SQLite reads for a local WinFsp callback.
    pub fn local(&self, id: &str, write: bool) {
        let mut s = self.stats.lock();
        let t = self.tick();
        s.sweep(t);
        let r = s
            .files
            .entry((Lane::Foreground, id.to_owned()))
            .or_default();
        r.last = t;
        r.writing = write;
    }
    pub fn run<T>(
        self: &Arc<Self>,
        lane: Lane,
        n: &Node,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let flow = Flow {
            hub: self.clone(),
            key: Arc::new((lane, n.id.clone())),
            generation: n.generation,
        };
        let t = self.tick();
        {
            let mut s = self.stats.lock();
            s.sweep(t);
            let r = s.files.entry((*flow.key).clone()).or_default();
            if r.generation != n.generation && r.open == 0 {
                *r = Record::default();
            }
            if r.open == 0 {
                if lane != Lane::Foreground {
                    r.restart_estimate(t);
                } else {
                    r.start = t;
                }
            }
            r.last = t;
            r.open += 1;
            r.generation = n.generation;
        }
        let before = CURRENT.replace(Some(flow.clone()));
        let _guard = Scope { flow, before };
        checkpoint()?;
        work()
    }
    pub fn summary(&self) -> Value {
        let policy = self.policy();
        let t = self.tick();
        let mut s = self.stats.lock();
        s.sweep(t);
        let mut out = json!({"policy":policy});
        for lane in [Lane::Background, Lane::Manual, Lane::Foreground] {
            let rows = s.files.iter().filter(|((l, _), r)| {
                *l == lane
                    && (r.open > 0 || lane == Lane::Foreground && t.saturating_sub(r.last) < 12)
            });
            let mut data = s.totals[lane as usize].json(t);
            data["active"] = json!(rows.count());
            data["observed_ms"] = json!(s.totals[lane as usize].observed_ms);
            out[lane.name()] = data;
        }
        out["pausing"] = json!(policy.paused && out["background"]["active"] != 0);
        out
    }
    pub fn files(&self, lane: Lane) -> HashMap<String, Value> {
        let t = self.tick();
        let mut s = self.stats.lock();
        s.sweep(t);
        s.files
            .iter()
            .filter(|((l, _), r)| {
                *l == lane
                    && (r.open > 0 || lane == Lane::Foreground && t.saturating_sub(r.last) < 12)
            })
            .map(|((_, id), r)| {
                let mut data = r.bytes.json(t);
                data["avg_bps"] = json!(r.estimate(t));
                data["write"] = json!(r.writing);
                data["age_ms"] = json!(t.saturating_sub(r.last) * 250);
                data["generation"] = json!(r.generation);
                (id.clone(), data)
            })
            .collect()
    }
}
pub(crate) struct Demand<'a> {
    monitor: &'a Monitor,
    key: String,
}
impl Drop for Demand<'_> {
    fn drop(&mut self) {
        let mut c = self.monitor.control.lock();
        if let Some(count) = c.demand.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                c.demand.remove(&self.key);
            }
        }
    }
}
#[derive(Clone)]
struct Flow {
    hub: Arc<Monitor>,
    key: Arc<(Lane, String)>,
    generation: u64,
}
struct Scope {
    flow: Flow,
    before: Option<Flow>,
}
thread_local! {static CURRENT:RefCell<Option<Flow>>=const{RefCell::new(None)};}
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set(self.before.take());
        let mut stats = self.flow.hub.stats.lock();
        if let Some(r) = stats.files.get_mut(self.flow.key.as_ref()) {
            r.open -= 1;
            r.last = self.flow.hub.tick();
        }
    }
}
impl Flow {
    fn charge(&self, up: bool, n: u64) -> Result<()> {
        if self.key.0 != Lane::Background {
            return Ok(());
        }
        let mut remaining = n as f64;
        let mut c = self.hub.control.lock();
        let dir = up as usize;
        let mut ticket = None;
        let result = loop {
            if self.hub.stop.load(Ordering::Relaxed) || !self.hub.online.load(Ordering::Relaxed) {
                break Err(Parked.into());
            }
            if c.demand.contains_key(&self.key.1) {
                break Ok(());
            }
            if c.policy.paused {
                break Err(Parked.into());
            }
            let rate = if up {
                c.policy.up_bps
            } else {
                c.policy.down_bps
            } as f64;
            if rate == 0. || remaining == 0. {
                break Ok(());
            }
            // Queue per request, rather than letting four sleeping workers take
            // tiny partial grants from each other and then burst simultaneously.
            let pos = *ticket.get_or_insert_with(|| {
                c.ticket += 1;
                let pos = c.ticket;
                c.waiters[dir].push_back(pos);
                pos
            });
            if c.waiters[dir].front() != Some(&pos) {
                self.hub
                    .changed
                    .wait_for(&mut c, Duration::from_millis(100));
                continue;
            }
            let b = &mut c.budgets[dir];
            let now = Instant::now();
            b.available = (b.available + now.duration_since(b.at).as_secs_f64() * rate).min(rate);
            b.at = now;
            let grant = remaining.min(b.available);
            b.available -= grant;
            remaining -= grant;
            if remaining < 0.5 {
                break Ok(());
            }
            self.hub.changed.wait_for(
                &mut c,
                Duration::from_secs_f64((remaining / rate).clamp(0.001, 0.1)),
            );
        };
        if let Some(ticket) = ticket {
            c.waiters[dir].retain(|v| *v != ticket);
            self.hub.changed.notify_all();
        }
        result
    }
    fn record(&self, up: bool, n: u64) {
        if n == 0 {
            return;
        }
        let mut s = self.hub.stats.lock();
        let t = self.hub.tick();
        let lane = if self.key.0 == Lane::Background
            && self.hub.control.lock().demand.contains_key(&self.key.1)
        {
            Lane::Foreground
        } else {
            self.key.0
        };
        let totals = &mut s.totals[lane as usize];
        totals.add(t, up, n);
        totals.observed_ms[up as usize] = crate::model::now();
        let r = s.files.entry((lane, self.key.1.clone())).or_default();
        if self.generation < r.generation {
            // The bytes still count against the lane, never against a newer edit.
            return;
        }
        r.generation = self.generation;
        r.last = t;
        r.writing = up;
        r.bytes.add(t, up, n);
        let i = up as usize;
        let now = Instant::now();
        if r.notified[i].is_none_or(|last| now.duration_since(last) >= Duration::from_millis(50)) {
            r.notified[i] = Some(now);
            let bytes = r.bytes.total[i];
            drop(s);
            // This is measured I/O, never a resumable upload acknowledgement.
            self.hub.events.publish(
                "transfer.io",
                json!({
                    "id": self.key.1, "generation": self.generation, "lane": lane.name(),
                    "direction": if up {"upload"} else {"download"}, "bytes":bytes,
                    "observed_ms":crate::model::now()
                }),
            );
        }
    }
}
pub(crate) fn background() -> bool {
    CURRENT.with_borrow(|v| v.as_ref().is_some_and(|f| f.key.0 == Lane::Background))
}
pub(crate) fn scoped() -> bool {
    CURRENT.with_borrow(Option::is_some)
}
pub(crate) fn limit(up: bool) -> u64 {
    CURRENT.with_borrow(|v| {
        let Some(f) = v.as_ref().filter(|f| f.key.0 == Lane::Background) else {
            return 0;
        };
        let c = f.hub.control.lock();
        if c.demand.contains_key(&f.key.1) {
            0
        } else if up {
            c.policy.up_bps
        } else {
            c.policy.down_bps
        }
    })
}
pub(crate) fn checkpoint() -> Result<()> {
    charge(false, 0)
}
pub(crate) fn charge(up: bool, n: u64) -> Result<()> {
    CURRENT.with_borrow(|v| v.as_ref().map_or(Ok(()), |f| f.charge(up, n)))
}
pub(crate) fn meter(up: bool) -> impl Fn(u64) + Send + Sync + 'static {
    let flow = CURRENT.with_borrow(Clone::clone);
    move |n| {
        if let Some(f) = &flow {
            f.record(up, n);
        }
    }
}
pub(crate) fn record(up: bool, n: u64) {
    CURRENT.with_borrow(|v| {
        if let Some(f) = v {
            f.record(up, n)
        }
    })
}
// Limit small requests before occupying a network slot. A throttled read must
// not time out waiting for an entire cache block's budget.
pub(crate) fn ranges(
    offset: u64,
    size: u64,
    mut fetch: impl FnMut(u64, u64) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while (out.len() as u64) < size {
        let left = size - out.len() as u64;
        let rate = limit(false);
        let take = if rate == 0 {
            left
        } else {
            left.min(rate.max(16 * 1024))
        };
        charge(false, take)?;
        let data = fetch(offset + out.len() as u64, take)?;
        ensure!(data.len() as u64 == take, "invalid download size");
        if take == size {
            return Ok(data);
        }
        out.extend_from_slice(&data);
    }
    Ok(out)
}
pub(crate) fn measured<R: Read>(reader: R, up: bool) -> impl Read {
    let flow = CURRENT.with_borrow(Clone::clone);
    Measured { reader, flow, up }
}
struct Measured<R> {
    reader: R,
    flow: Option<Flow>,
    up: bool,
}
impl<R: Read> Read for Measured<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let got = self.reader.read(out)?;
        if let Some(f) = &self.flow {
            f.record(self.up, got as u64)
        }
        Ok(got)
    }
}

impl Engine {
    pub fn background_paused(&self) -> bool {
        self.traffic.policy().paused
    }
    pub(crate) fn change_policy(&self, method: &str, args: &Value) -> Result<Value> {
        ensure!(args["pool"] == self.config().pool, "pool changed");
        let db = self.db.lock();
        let mut guard = self.traffic.control.lock();
        let mut next = guard.policy;
        let revision = args["revision"]
            .as_u64()
            .context("missing transfer revision")?;
        if method == "transfer.control" {
            next.paused = args["paused"].as_bool().context("paused must be boolean")?;
        } else {
            let patch = args["transfer"]
                .as_object()
                .context("expected a transfer patch")?;
            ensure!(!patch.is_empty(), "empty transfer patch");
            for (name, v) in patch {
                let value = v.as_u64().context("speed must be integer bytes/s")?;
                ensure!(value <= i64::MAX as u64, "speed out of range");
                match name.as_str() {
                    "up_bps" => next.up_bps = value,
                    "down_bps" => next.down_bps = value,
                    _ => anyhow::bail!("invalid transfer setting"),
                }
            }
        }
        if next != guard.policy {
            ensure!(
                revision == next.revision,
                "settings changed; refresh and retry"
            );
            next.revision += 1;
            if method != "settings.preview" {
                db.execute(
                    "UPDATE transfer_policy SET revision=?,paused=?,up_bps=?,down_bps=? WHERE id=1",
                    params![
                        next.revision as i64,
                        next.paused,
                        next.up_bps as i64,
                        next.down_bps as i64
                    ],
                )?;
                for (i, (old, new)) in [
                    (guard.policy.down_bps, next.down_bps),
                    (guard.policy.up_bps, next.up_bps),
                ]
                .into_iter()
                .enumerate()
                {
                    if old != new {
                        guard.budgets[i] = Budget::default();
                    }
                }
                let pause_changed = guard.policy.paused != next.paused;
                let reset = [
                    pause_changed || guard.policy.down_bps != next.down_bps,
                    pause_changed || guard.policy.up_bps != next.up_bps,
                ];
                guard.policy = next;
                drop(guard);
                self.traffic.reset_rates(true, reset);
                self.traffic.wake();
                self.events.publish("transfer.policy", json!(next));
            }
        }
        Ok(json!({"policy":next,"remount":false}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_eta_then_speed_change_gap_and_recovery() {
        for up in [false, true] {
            let mut flow = Record {
                writing: up,
                ..Default::default()
            };
            for t in 0..40 {
                flow.bytes.add(t, up, 25000);
                if t < 11 {
                    assert_eq!(flow.estimate(t), 0);
                }
            }
            // 5 MB remaining at 100 kB/s. Repeat over 30 sliding windows.
            for t in 40..70 {
                flow.bytes.add(t, up, 25000);
                let seconds = 5_000_000.0 / flow.estimate(t) as f64;
                assert!((seconds / 50. - 1.).abs() <= 0.15);
            }
            for t in 70..82 {
                flow.bytes.add(t, up, 2500);
            }
            assert_eq!(flow.estimate(81), 0);
            for t in 82..110 {
                flow.bytes.add(t, up, 2500);
            }
            assert_eq!(flow.estimate(109), 10_000);
            assert_eq!(flow.estimate(121), 0);
            let bytes = flow.bytes.total;
            flow.restart_estimate(122);
            assert_eq!(flow.bytes.total, bytes);
            for t in 122..133 {
                flow.bytes.add(t, up, 1000);
            }
            assert_eq!(flow.estimate(132), 0);
            flow.bytes.add(133, up, 1000);
            assert_eq!(flow.estimate(133), 4000);
        }
    }
}
