//! Blocking permits used by the HTTP and transfer workers. Waiting never owns
//! a database transaction, and a failed request returns its permits on drop.
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;

pub struct Gate<const N: usize> {
    used: Mutex<usize>,
    ready: Condvar,
}
impl<const N: usize> Default for Gate<N> {
    fn default() -> Self {
        Self {
            used: Mutex::default(),
            ready: Condvar::new(),
        }
    }
}
pub struct Permit<'a, const N: usize>(&'a Gate<N>);
pub struct StreamSlot<const N: usize>(std::sync::Arc<Gate<N>>);
impl<const N: usize> Drop for StreamSlot<N> {
    fn drop(&mut self) {
        *self.0.used.lock() -= 1;
        self.0.ready.notify_one();
    }
}
impl<const N: usize> Gate<N> {
    // Leave one permit for foreground ranges even if readers pause.
    pub fn stream(self: &std::sync::Arc<Self>) -> Option<StreamSlot<N>> {
        let mut used = self.used.lock();
        if *used + 1 >= N {
            return None;
        }
        *used += 1;
        Some(StreamSlot(self.clone()))
    }
    pub fn enter(&self) -> Permit<'_, N> {
        self.enter_reserving(0)
    }
    fn enter_reserving(&self, reserved: usize) -> Permit<'_, N> {
        let mut used = self.used.lock();
        self.ready
            .wait_while(&mut used, |count| *count >= N - reserved);
        *used += 1;
        Permit(self)
    }
}
impl<const N: usize> Drop for Permit<'_, N> {
    fn drop(&mut self) {
        *self.0.used.lock() -= 1;
        self.0.ready.notify_all();
    }
}
#[derive(Default)]
pub struct Uploads {
    global: Gate<3>,
    accounts: Mutex<HashMap<String, std::sync::Arc<Gate<2>>>>,
}
impl Uploads {
    pub fn run<T>(&self, alias: &str, job: impl FnOnce() -> T) -> T {
        let account = self
            .accounts
            .lock()
            .entry(alias.to_owned())
            .or_default()
            .clone();
        let reserved = usize::from(crate::traffic::background() && crate::traffic::limit(true) > 0);
        let _local = account.enter_reserving(reserved);
        let _global = self.global.enter_reserving(reserved);
        job()
    }
}
