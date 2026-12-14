//! Offline conversion of an exclusive, user-scoped v1 profile. Keep original
//! data, credentials and program files for rollback. Only operate on a copy.
use crate::{api, db, engine::persist, model::*, provider::hash_file, security};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

const PARKED: &str = "config.pre-service.toml";

pub fn prior(source: &Path) -> Result<Config> {
    let parked = source.join(PARKED);
    if !parked.exists() {
        return api::config(source);
    }
    let config: Config = toml::from_str(&fs::read_to_string(parked)?)?;
    config.validate()?;
    Ok(config)
}

fn backup(source: &Path, destination: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.backup(rusqlite::MAIN_DB, destination, None)?;
    let snapshot = Connection::open_with_flags(destination, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = snapshot.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(check == "ok", "invalid database backup: {check}");
    Ok(snapshot)
}

fn copy_set(source: &Path, destination: &Path, lab: bool) -> Result<Value> {
    fs::create_dir(destination)?;
    let mut records = vec![];
    if !source.try_exists()? {
        return Ok(json!(records));
    }
    ensure!(
        fs::symlink_metadata(source)?.file_attributes() & 0x400 == 0,
        "unexpected cache link"
    );
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & 0x400 == 0,
            "unexpected profile item"
        );
        let name = entry.file_name();
        if lab
            && matches!(
                name.to_str(),
                Some("remote.db" | "remote.db-wal" | "remote.db-shm" | "remote.db-journal")
            )
        {
            continue;
        }
        let dest = destination.join(&name);
        let digest = hash_file(&entry.path())?;
        let count = fs::copy(entry.path(), &dest)?;
        fs::File::options().write(true).open(&dest)?.sync_all()?;
        ensure!(
            count == meta.len() && hash_file(&dest)? == digest,
            "failed to verify a migrated file"
        );
        records.push(json!({"file":name.to_string_lossy(),"length":count,"sha256":digest}));
    }
    Ok(json!(records))
}

pub fn prepare(
    home: &Path,
    source: &Path,
    letter: Option<char>,
    cache: Option<PathBuf>,
    lab: bool,
) -> Result<Value> {
    ensure!(
        home.is_absolute() && source.is_absolute() && !home.exists(),
        "use a new, absolute service directory"
    );
    ensure!(
        !source.join("service.json").exists() && !source.join(PARKED).exists(),
        "source must be an active desktop profile"
    );
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(source.join("session.lock"))?;
    ensure!(
        lock.try_lock().is_ok(),
        "stop the previous daemon before upgrading"
    );
    let mut cfg = api::config(source)?;
    ensure!(
        cfg.demo == lab,
        "refusing to mix simulated and live profiles"
    );
    let previous = cfg.cache.clone();
    if let Some(letter) = letter {
        cfg.letter = letter.to_ascii_uppercase();
    }
    let cache = if lab {
        home.join("lab-cache")
    } else {
        let base = cache.unwrap_or_else(|| {
            previous
                .parent()
                .map_or_else(|| home.join("cache"), Path::to_path_buf)
        });
        ensure!(base.is_absolute(), "choose an absolute cache parent");
        base.join(format!("{}-service", cfg.pool))
    };
    crate::cache_move::validate_destination(&cache, &cfg)?;
    ensure!(!cache.exists(), "service cache already exists");
    cfg.cache = cache;
    cfg.auto_mount = true;
    cfg.validate()?;
    fs::create_dir_all(home)?;
    security::restrict(home, None)?;
    fs::create_dir_all(&cfg.cache)?;
    security::restrict(&cfg.cache, None)?;
    let metadata = home.join("metadata");
    fs::create_dir(&metadata)?;
    let index = metadata.join("pool.db");
    let copy = backup(&source.join("metadata/pool.db"), &index)?;
    let version = copy.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
    ensure!(version <= db::SCHEMA, "unsupported database");
    let accounts = db::accounts(&copy)?.len();
    let files: i64 = copy.query_row(
        "SELECT count(*) FROM nodes WHERE deleted=0 AND dir=0",
        [],
        |r| r.get(0),
    )?;
    let outstanding: i64 = copy.query_row(
        "SELECT count(*) FROM nodes WHERE state NOT IN ('clean','trashed','removed','replaced')",
        [],
        |r| r.get(0),
    )?;
    let changes: Vec<Node> = db::many(
        &copy,
        "SELECT data FROM nodes WHERE state IN ('dirty','uploading') AND dir=0",
        [],
    )?;
    for node in &changes {
        ensure!(
            previous.join("dirty").join(&node.id).is_file()
                || version >= 3
                    && previous
                        .join("staging")
                        .join(format!("frozen-{}", node.id))
                        .is_file(),
            "missing legacy write data"
        );
    }
    let mut manifest = json!({
        "pool":cfg.pool,"schema":version,"accounts":accounts,"files":files,"writes":changes.len(),
        "config":hash_file(&source.join("config.toml"))?,"database":hash_file(&index)?,
        "cache":{}
    });
    drop(copy);
    let mut copied = 0;
    for sub in ["dirty", "clean", "staging", "thumbnails", "recovery"] {
        let name = previous.join(sub);
        let records = copy_set(&name, &cfg.cache.join(sub), false)
            .with_context(|| format!("verify cache: {sub}"))?;
        copied += records.as_array().unwrap().len();
        manifest["cache"][sub] = records;
    }
    if cfg.demo {
        let old = source.join("lab-drive");
        let new = home.join("lab-drive");
        manifest["lab"] = copy_set(&old, &new, true)?;
        backup(&old.join("remote.db"), &new.join("remote.db"))?;
    } else {
        persist(&home.join("handoff.pending"), cfg.pool.as_bytes())?;
    }
    api::init(home, &cfg)?;
    persist(
        &home.join("upgrade.json"),
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    // Even the old binary now refuses to start, including its login shortcut.
    fs::rename(source.join("config.toml"), source.join(PARKED))?;
    Ok(
        json!({"pool":cfg.pool,"cache":cfg.cache,"letter":cfg.letter,"verified":copied,
        "schema":version,"accounts":accounts,"files":files,"dirty":changes.len(),"outstanding":outstanding}),
    )
}
