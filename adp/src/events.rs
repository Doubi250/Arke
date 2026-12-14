//! A short, in-memory event history for independent IPC consumers. Consumers
//! refresh authoritative state on a gap or service restart.
use crate::model::uuid;
use parking_lot::{Condvar, Mutex};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const CAPACITY: usize = 1024;

#[derive(Default)]
struct State {
    head: u64,
    items: VecDeque<Value>,
}
pub struct Events {
    epoch: String,
    changed: Condvar,
    state: Mutex<State>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            epoch: uuid(),
            changed: Condvar::new(),
            state: Mutex::default(),
        }
    }
}
impl Events {
    pub(crate) fn cursor(&self) -> (&str, u64) {
        (&self.epoch, self.state.lock().head)
    }
    pub fn publish(&self, kind: &str, data: Value) {
        let mut state = self.state.lock();
        state.head += 1;
        let seq = state.head;
        if state.items.len() == CAPACITY {
            state.items.pop_front();
        }
        state
            .items
            .push_back(json!({"seq":seq,"kind":kind,"data":data}));
        self.changed.notify_all();
    }
    pub fn listen(&self, args: &Value, cancel: &AtomicBool, stop: &AtomicBool) -> Value {
        let wait = Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(15000).min(30000));
        let start = Instant::now();
        let mut state = self.state.lock();
        let since = args["since"].as_u64().unwrap_or(state.head);
        let reset = args["epoch"] != self.epoch
            || since > state.head
            || state.head.saturating_sub(since) > state.items.len() as u64;
        while !reset
            && state.head == since
            && !cancel.load(Ordering::Relaxed)
            && !stop.load(Ordering::Relaxed)
        {
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            self.changed
                .wait_for(&mut state, left.min(Duration::from_millis(250)));
        }
        let gap = reset || state.head.saturating_sub(since) > state.items.len() as u64;
        let items = if gap {
            vec![]
        } else {
            state
                .items
                .iter()
                .skip(state.items.len() - (state.head - since) as usize)
                .take(128)
                .collect::<Vec<_>>()
        };
        let cursor = if gap {
            state.head
        } else {
            since + items.len() as u64
        };
        json!({"epoch":self.epoch,"cursor":cursor,"reset":gap,"events":items})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_across_page_boundary_and_service_restart() {
        let feed = Events::default();
        let flag = AtomicBool::new(false);
        let (epoch, start) = feed.cursor();
        let read = |events: &Events, since: u64| {
            events.listen(
                &json!({"since":since,"epoch":epoch,"timeout_ms":0}),
                &flag,
                &flag,
            )
        };
        for i in 1..=129 {
            feed.publish("transfer.io", json!({"bytes":i}));
        }
        for _ in 0..2 {
            let page = read(&feed, start);
            assert_eq!(page["events"].as_array().unwrap().len(), 128);
            let last = read(&feed, page["cursor"].as_u64().unwrap());
            assert_eq!(last["events"][0]["data"]["bytes"], 129);
            assert_eq!(last["cursor"], 129);
        }
        for _ in 0..=CAPACITY {
            feed.publish("change", Value::Null);
        }
        let gap = read(&feed, 129);
        assert_eq!(gap["reset"], true);
        assert_eq!(gap["cursor"], 129 + CAPACITY + 1);
        assert_eq!(read(&Events::default(), 0)["reset"], true);
    }

    #[test]
    fn subscribers_resume_independently_and_detect_gaps() {
        let feed = Events::default();
        let flag = AtomicBool::new(false);
        let first = feed.listen(&Value::Null, &flag, &flag);
        assert_eq!(first["reset"], true);
        let params = json!({"since":first["cursor"],"epoch":first["epoch"],"timeout_ms":10});
        feed.publish("progress", json!({"sent":99}));
        for _ in 0..2 {
            let r = feed.listen(&params, &flag, &flag);
            assert_eq!(r["events"][0]["data"]["sent"], 99);
            assert_eq!(r["cursor"], 1);
        }
        for _ in 0..CAPACITY {
            feed.publish("change", Value::Null);
        }
        assert_eq!(feed.listen(&params, &flag, &flag)["reset"], true);
        assert_eq!(
            Events::default().listen(&params, &flag, &flag)["reset"],
            true
        );
    }
}
