//! Drive Pool background process. The mounted volume, SQLite and Google sessions share one owner.
use adp::{
    api, db,
    engine::Engine,
    google::Google,
    ipc,
    model::*,
    provider::{Drive, Lab},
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
    /// Run under the Windows Service Control Manager, with an isolated machine profile.
    #[arg(long,value_parser=["ArkeDrivePool","ArkeDrivePoolLab"])]
    service: Option<String>,
}

fn uploader(pool: Arc<Engine>) {
    while !pool.stop.load(Ordering::Relaxed) {
        let _storage = pool.storage.read();
        match pool.sync_next() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => eprintln!("transfer: {e:#}"),
        }
        drop(_storage);
        thread::sleep(Duration::from_millis(180));
    }
}
fn maintenance(pool: Arc<Engine>) {
    let mut last = HashMap::<String, i64>::new();
    let mut tick = now();
    let mut sweep = 0;
    let mut workers = HashMap::<String, thread::JoinHandle<()>>::new();
    while !pool.stop.load(Ordering::Relaxed) {
        let _storage = pool.storage.read();
        pool.expire_reports();
        if let Err(e) = pool.flush_recents() {
            eprintln!("recent files: {e:#}");
        }
        let t = now();
        if t - tick > 10000 || t < tick {
            last.clear();
        }
        tick = t;
        if t > sweep && pool.config().cleanup != "manual" {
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
                                let _permit = p.storage.read();
                                if let Err(e) = p.sync_account(&a.alias, false) {
                                    eprintln!("sync {}: {e:#}", a.alias);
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
        drop(_storage);
        thread::sleep(Duration::from_millis(1000));
    }
    for worker in workers.into_values() {
        let _ = worker.join();
    }
}
fn refill(pool: Arc<Engine>) {
    while !pool.stop.load(Ordering::Relaxed) {
        if let Err(e) = pool.prune_batches() {
            eprintln!("transfer groups: {e:#}");
        }
        if pool.online() && !pool.background_paused() {
            let members = db::accounts(&pool.db.lock());
            match members {
                Ok(accounts) => {
                    for account in accounts.into_iter().filter(|a| a.active()) {
                        let _storage = pool.storage.read();
                        if let Err(e) = pool.refresh_pins(&account.alias) {
                            eprintln!("pin {}: {e:#}", account.alias);
                        }
                    }
                }
                Err(e) => eprintln!("offline queue: {e:#}"),
            }
        }
        for _ in 0..20 {
            if pool.stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}
fn main() -> Result<()> {
    let opt = Options::parse();
    if let Some(name) = opt.service {
        return service::dispatch(&name);
    }
    let home = data_home();
    ensure!(
        !home.join("service.json").exists(),
        "managed profile; use Windows Services"
    );
    run(home, opt.headless, false)
}
#[path = "../service.rs"]
mod service;
fn run(home: std::path::PathBuf, headless: bool, service: bool) -> Result<()> {
    let started = adp::model::now();
    let cfg = api::config(&home)?;
    if service {
        // Recreating a missing cache on another disk can hide unsent edits.
        ensure!(
            cfg.cache.is_dir(),
            "service cache unavailable at {}",
            cfg.cache.display()
        );
    }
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
    if service {
        ensure!(pool.service, "missing service identity");
        if pool.config().demo && pool.home.join("test.dpapi").is_file() {
            let data = std::fs::read(pool.home.join("test.dpapi"))?;
            ensure!(
                adp::security::crypt(&data, false)? == b"ADP lab roundtrip",
                "service vault failed restart"
            );
        }
        service::attach(&pool);
    } else {
        let signal = pool.clone();
        ctrlc::set_handler(move || signal.stop.store(true, Ordering::Relaxed))?;
    }
    pool.attach(!headless && (!service || (pool.config().auto_mount && pool.online())))?;
    let _applications = (!service)
        .then(|| adp::bindings::watch(&home))
        .transpose()?;
    let mut jobs = vec![];
    for _ in 0..3 {
        let p = pool.clone();
        jobs.push(thread::spawn(move || uploader(p)));
    }
    for _ in 0..adp::cache::READ_AHEAD_WORKERS {
        let p = pool.clone();
        jobs.push(thread::spawn(move || p.prefetch_worker()));
    }
    let p = pool.clone();
    jobs.push(thread::spawn(move || maintenance(p)));
    let p = pool.clone();
    jobs.push(thread::spawn(move || refill(p)));
    for _ in 0..2 {
        let p = pool.clone();
        jobs.push(thread::spawn(move || p.pin_worker()));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(ipc::serve(pool.clone(), || {
        if service {
            service::running(&pool, started)
        } else {
            Ok(())
        }
    }));
    pool.stop.store(true, Ordering::Relaxed);
    pool.shutdown_volume();
    for job in jobs {
        ensure!(job.join().is_ok(), "background worker panicked");
    }
    pool.flush_all()?;
    result
}
