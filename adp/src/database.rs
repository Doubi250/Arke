//! Sampling is opt-in. Production lock traffic pays one relaxed load; the
//! lab retains bounded raw samples so wait and service times are distinguishable.
use parking_lot::{Mutex, MutexGuard};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Instant,
};

#[derive(Default)]
struct Samples {
    count: u64,
    total: u64,
    max: u64,
    values: VecDeque<u64>,
}
impl Samples {
    fn add(&mut self, ns: u64) {
        self.count += 1;
        self.total += ns;
        self.max = self.max.max(ns);
        if self.values.len() == 4096 {
            self.values.pop_front();
        }
        self.values.push_back(ns);
    }
    fn report(&self) -> Value {
        let mut rows = self.values.iter().copied().collect::<Vec<_>>();
        rows.sort_unstable();
        let p = |q: usize| rows[(rows.len() * q).div_ceil(100) - 1];
        json!({"count":self.count,"ns":self.total,"max":self.max,"n":rows.len(),
            "p50":p(50),"p95":p(95),"p99":p(99),"raw_ns":self.values})
    }
}

#[derive(Default)]
pub struct Trace {
    enabled: AtomicBool,
    samples: Mutex<BTreeMap<&'static str, BTreeMap<&'static str, Samples>>>,
}
impl Trace {
    pub fn start(&self) {
        self.samples.lock().clear();
        self.enabled.store(true, Relaxed);
    }
    pub fn finish(&self) -> Value {
        self.enabled.store(false, Relaxed);
        let samples = std::mem::take(&mut *self.samples.lock());
        let mut out = json!({});
        for (name, stages) in samples {
            for (stage, values) in stages {
                out[name][stage] = values.report();
            }
        }
        out
    }
    pub fn time(&self, route: &'static str, stage: &'static str) -> Timer<'_> {
        Timer {
            trace: self,
            route,
            stage,
            start: self.enabled.load(Relaxed).then(Instant::now),
        }
    }
    fn add(&self, route: &'static str, stage: &'static str, ns: u64) {
        self.samples
            .lock()
            .entry(route)
            .or_default()
            .entry(stage)
            .or_default()
            .add(ns);
    }
}
pub struct Timer<'a> {
    trace: &'a Trace,
    route: &'static str,
    stage: &'static str,
    start: Option<Instant>,
}
impl Drop for Timer<'_> {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            self.trace
                .add(self.route, self.stage, start.elapsed().as_nanos() as u64);
        }
    }
}
pub struct Database {
    inner: Mutex<Connection>,
    pub trace: Trace,
}
pub struct Guard<'a> {
    inner: MutexGuard<'a, Connection>,
    // Fields drop in declaration order; record metrics after unlocking.
    _timing: LockTiming<'a>,
}
struct LockTiming<'a> {
    trace: &'a Trace,
    route: &'static str,
    times: Option<(Instant, Instant)>,
}
impl Drop for LockTiming<'_> {
    fn drop(&mut self) {
        if let Some((start, locked)) = self.times {
            let held = locked.elapsed().as_nanos() as u64;
            self.trace
                .add(self.route, "wait", (locked - start).as_nanos() as u64);
            self.trace.add(self.route, "hold", held);
        }
    }
}
impl Deref for Guard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.inner
    }
}
impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.inner
    }
}
impl Database {
    pub fn new(c: Connection) -> Self {
        Self {
            inner: Mutex::new(c),
            trace: Trace::default(),
        }
    }
    pub(crate) fn wait(&self, changed: &parking_lot::Condvar, time: std::time::Duration) {
        // Condvar releases this mutex while asleep. Do not count sleep as held time.
        changed.wait_for(&mut self.inner.lock(), time);
    }
    pub fn lock(&self) -> Guard<'_> {
        self.at("other")
    }
    pub fn at(&self, route: &'static str) -> Guard<'_> {
        let start = self.trace.enabled.load(Relaxed).then(Instant::now);
        let inner = self.inner.lock();
        let times = start.map(|begin| (begin, Instant::now()));
        Guard {
            inner,
            _timing: LockTiming {
                trace: &self.trace,
                route,
                times,
            },
        }
    }
}
