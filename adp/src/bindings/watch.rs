use super::*;
use notify::{RecursiveMode, Watcher};
use std::{
    collections::BTreeSet,
    sync::mpsc::{RecvTimeoutError, sync_channel},
    time::{Duration, Instant},
};

/// The shell companion runs as the signed-in owner. Portable non-service
/// daemons already run under that token and host their own worker.
pub struct Watch(std::sync::mpsc::SyncSender<()>);
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}
pub fn watch(home: &Path) -> Result<Watch> {
    let dir = state::directory(home)?;
    let db = dir.join("state.sqlite3");
    let home = home.to_owned();
    let (stop, quit) = sync_channel(1);
    std::thread::Builder::new()
        .name("application-sync".into())
        .spawn(move || {
            let (wake, events) = sync_channel(1);
            let mut watched = BTreeSet::new();
            let mut watcher = None;
            let mut next = Instant::now();
            let mut guard = None;
            let refresh = dir.join("refresh");
            let mut idle = false;
            loop {
                let requested = refresh.is_file();
                if db.is_file() && (requested || !idle && next <= Instant::now()) {
                    let mut run = || -> Result<Duration> {
                        if guard.is_none() {
                            let lock = fs::OpenOptions::new()
                                .create(true)
                                .truncate(false)
                                .write(true)
                                .read(true)
                                .open(dir.join("worker.lock"))?;
                            lock.try_lock()?;
                            guard = Some(lock);
                        }
                        let peer = Session(&home);
                        let agent = state::Agent::open(&peer, &home, dir.clone())?;
                        let _exclusive = agent.exclusive()?;
                        let list = agent.active()?;
                        if requested {
                            crate::cache::unlink(&refresh)?;
                        }
                        idle = list.iter().all(|v| v.paused);
                        let roots: BTreeSet<_> = list
                            .iter()
                            .filter(|b| !b.paused && b.mapped.is_none())
                            .map(|b| b.local.clone())
                            .collect();
                        if roots != watched {
                            watcher = None;
                            watched.clear();
                            if !roots.is_empty() {
                                let tx = wake.clone();
                                let mut changes = notify::recommended_watcher(
                                    move |_: notify::Result<notify::Event>| {
                                        // Includes overflow and watcher errors. Authoritative
                                        // state always comes from the next inventory.
                                        let _ = tx.try_send(());
                                    },
                                )?;
                                for root in roots {
                                    if changes.watch(&root, RecursiveMode::Recursive).is_ok() {
                                        watched.insert(root);
                                    }
                                }
                                watcher = Some(changes);
                            }
                        }
                        // Keep the change notification registration alive across scans.
                        let _active = &watcher;
                        let mut wait = if list.is_empty() { 2 } else { 30 };
                        for mut b in list {
                            if b.paused {
                                continue;
                            }
                            agent.process(&mut b)?;
                            wait = wait.min(match b.phase.as_str() {
                                "queued" => 2,
                                "waiting_app" | "blocked" | "offline" => 5,
                                "mapped" => 4,
                                _ => 30,
                            });
                        }
                        Ok(Duration::from_secs(wait))
                    };
                    let delay = match run() {
                        Ok(d) => d,
                        Err(_) => Duration::from_secs(3), // service restart or management owns the journal
                    };
                    next = Instant::now() + delay;
                }
                match quit.recv_timeout(Duration::from_millis(400)) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
                if events.try_recv().is_ok() {
                    next = Instant::now() + Duration::from_millis(850);
                }
            }
        })?;
    Ok(Watch(stop))
}
