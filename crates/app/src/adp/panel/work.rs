// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Keep blocking Windows calls off the GPUI thread. Replacing the task
//! cancels the IPC request and discards any reply from the previous selection.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) struct Work {
    cancel: Arc<AtomicBool>,
    _task: gpui::Task<()>,
}
impl Drop for Work {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) fn request(
    method: &str,
    args: &Value,
    cancel: &AtomicBool,
    timeout: Duration,
) -> io::Result<Value> {
    let home = arke_adp_client::home().ok_or(io::ErrorKind::NotFound)?;
    let session = arke_adp_client::runtime(&home)?;
    arke_adp_client::call(&session, method, args, cancel, timeout)
}
pub(super) fn run<R: Send + 'static>(
    cx: &mut Context<Panel>,
    job: impl FnOnce(&AtomicBool) -> io::Result<R> + Send + 'static,
    finish: impl FnOnce(&mut Panel, io::Result<R>, &mut Context<Panel>) + 'static,
) -> Work {
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = Arc::clone(&cancel);
    let (tx, rx) = flume::bounded(1);
    crate::explorer::spawn_thread("cloud-inspect", move || {
        if !worker.load(Ordering::Relaxed) {
            let _ = tx.send(job(&worker));
        }
    });
    let guard = Arc::clone(&cancel);
    let task = cx.spawn(async move |this, cx| {
        if let Ok(result) = rx.recv_async().await
            && !guard.load(Ordering::Relaxed)
        {
            let _ = this.update(cx, |panel, cx| {
                finish(panel, result, cx);
                cx.notify();
            });
        }
    });
    Work {
        cancel,
        _task: task,
    }
}
