//! Drive Pool background process. The mounted volume, SQLite and Google sessions share one owner.
use adp::{
    api, db,
    engine::Engine,
    google::Google,
    ipc,
    model::*,
    provider::{Drive, Lab},
    volume,
};
use anyhow::{Result, ensure};
use clap::Parser;
use std::{
    collections::HashMap,
    fs::OpenOptions,
    sync::{Arc, atomic::Ordering},
    thread,
    time::Duration,
};

#[derive(Parser)]
#[command(version, about)]
struct Options {
    /// Expose only the local API (diagnostics and account setup).
    #[arg(long)]
    headless: bool,
}

fn uploader(pool: Arc<Engine>) {
    while !pool.stop.load(Ordering::Relaxed) {
        match pool.sync_next() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => eprintln!("transfer: {e:#}"),
        }
        thread::sleep(Duration::from_millis(350));
    }
}
fn maintenance(pool: Arc<Engine>) {
    let mut last = HashMap::<String, i64>::new();
    let mut tick = now();
    let mut sweep = 0;
    let mut workers = HashMap::<String, thread::JoinHandle<()>>::new();
    while !pool.stop.load(Ordering::Relaxed) {
        let t = now();
        if t - tick > 10000 || t < tick {
            last.clear();
        }
        tick = t;
        if t > sweep {
            if let Err(e) = pool.evict(0).and_then(|_| pool.trim_thumbnails()) {
                eprintln!("cache: {e:#}")
            }
            sweep = t + 60000;
        }
        if pool.online() {
            if let Err(e) = pool.retry_due() {
                eprintln!("retries: {e:#}")
            }
            let accounts = db::accounts(&pool.db.lock());
            match accounts {
                Ok(list) => {
                    for a in list {
                        if !a.active() || workers.contains_key(&a.alias) {
                            continue;
                        }
                        let interval = if t - pool.last_view.load(Ordering::Relaxed) < 60000
                            || a.cursor.is_empty()
                            || matches!(a.status.as_str(), "offline" | "limited")
                        {
                            30000
                        } else {
                            300000
                        };
                        if last.get(&a.alias).is_some_and(|time| t - time < interval) {
                            continue;
                        }
                        last.insert(a.alias.clone(), t);
                        let p = pool.clone();
                        workers.insert(
                            a.alias.clone(),
                            thread::spawn(move || {
                                if let Err(e) = p.sync_account(&a.alias, false) {
                                    eprintln!("sync {}: {e:#}", a.alias);
                                } else if let Err(e) = p.refresh_pins(&a.alias) {
                                    eprintln!("pin {}: {e:#}", a.alias);
                                }
                            }),
                        );
                    }
                }
                Err(e) => eprintln!("account index: {e:#}"),
            }
        } else {
            last.clear();
        }
        workers.retain(|_, w| !w.is_finished());
        thread::sleep(Duration::from_millis(1000));
    }
    for worker in workers.into_values() {
        let _ = worker.join();
    }
}
fn main() -> Result<()> {
    let opt = Options::parse();
    let home = data_home();
    let cfg = api::config(&home)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("session.lock"))?;
    ensure!(lock.try_lock().is_ok(), "pool already running");
    let provider: Arc<dyn Drive> = if cfg.demo {
        Arc::new(Lab::new(&home)?)
    } else {
        Arc::new(Google::new(&home)?)
    };
    let pool = Arc::new(Engine::open(&home, cfg, provider)?);
    let signal = pool.clone();
    ctrlc::set_handler(move || signal.stop.store(true, Ordering::Relaxed))?;
    let mut host = if opt.headless {
        None
    } else {
        Some(volume::mount(pool.clone())?)
    };
    let mut jobs = vec![];
    for _ in 0..3 {
        let p = pool.clone();
        jobs.push(thread::spawn(move || uploader(p)));
    }
    let p = pool.clone();
    jobs.push(thread::spawn(move || p.prefetch_worker()));
    let p = pool.clone();
    jobs.push(thread::spawn(move || maintenance(p)));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(ipc::serve(pool.clone(), !opt.headless));
    pool.stop.store(true, Ordering::Relaxed);
    if let Some(v) = host.as_mut() {
        v.stop();
        v.unmount();
    }
    for job in jobs {
        ensure!(job.join().is_ok(), "background worker panicked");
    }
    pool.flush_all()?;
    result
}
