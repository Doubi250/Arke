use super::*;
use crate::{frozen::WHOLE, lab_tests::lab};
use std::sync::atomic::Ordering;

#[test]
fn closed_version_survives_restart_and_is_not_counted_twice() -> Result<()> {
    let (dir, drive, p) = lab(2)?;
    let n = p.create("/whole.bin", false)?;
    let data = (0..(BLOCK + 71))
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    p.write(&n.id, 0, &data, false, false)?;
    assert!(p.process(&n.id)?);
    let file = p.get(&n.id)?;
    assert_eq!(p.cache_bytes(&file)?, file.size);
    assert_eq!(p.metrics.snapshot()["snapshot_copy"]["bytes"], 0);
    assert_eq!(p.metrics.snapshot()["cache_write"]["bytes"], 0);
    assert_eq!(p.metrics.snapshot()["takeover"]["bytes"], file.size);
    assert!(!p.dirty(&n.id).exists() && !p.frozen(&n.id).exists());
    p.pin(&n.id, true)?;
    let cfg = (*p.config()).clone();
    drop(p);
    let p = Engine::open(dir.path(), cfg.clone(), drive.clone())?;
    p.online.store(false, Ordering::Relaxed);
    let mut out = [0; 64];
    p.read(&n.id, BLOCK - 31, &mut out)?;
    assert_eq!(&out[..], &data[BLOCK as usize - 31..BLOCK as usize + 33]);
    assert_eq!(&p.head(&file)?[..], &data[..65536]);
    p.evict(u64::MAX)?;
    let path = p.cache_file(&file, WHOLE);
    assert!(path.is_file());
    assert_eq!(p.metrics.snapshot()["download"]["bytes"], 0);
    drop(p);
    fs::remove_file(path)?;
    let p = Engine::open(dir.path(), cfg, drive)?;
    assert_eq!(p.info(&p.get(&n.id)?)?["offline_ready"], false);
    assert_eq!(p.transfer_summary()?["refill"], 1);
    p.refresh_pins(&file.account)?;
    assert_eq!(p.info(&p.get(&n.id)?)?["offline_ready"], true);
    assert_eq!(p.cache_bytes(&file)?, file.size);
    p.release(&n.id)?;
    assert_eq!(p.cache_bytes(&file)?, 0);
    Ok(())
}

#[test]
fn editing_frozen_generation_preserves_both_versions_and_receipts() -> Result<()> {
    for (op, expected) in [("edit", "V222"), ("truncate", "V1"), ("append", "V111+x")] {
        let (_dir, drive, p) = lab(1)?;
        let id = p.create("/live.bin", false)?.id;
        p.write(&id, 0, b"V111", false, false)?;
        let n = p.get(&id)?;
        assert!(p.freeze(&n)?);
        let frozen = p.frozen(&id);
        p.reserve(&n, n.size, None)?;
        let mut check = [0; 4];
        p.read(&id, 0, &mut check)?;
        assert_eq!(&check, b"V111");
        match op {
            "edit" => {
                p.write_open(&id, 1, b"222", false, false)?;
                p.close_write(&id)?;
            }
            "truncate" => {
                p.truncate(&id, 2)?;
            }
            _ => {
                let before = p.metrics.snapshot()["space"].clone();
                p.write(&id, 0, b"+x", true, false)?;
                let after = p.metrics.snapshot()["space"].clone();
                // The old four bytes and the two appended bytes must fit together.
                assert_eq!(after["calls"], before["calls"].as_u64().unwrap() + 1);
                assert_eq!(after["bytes"], before["bytes"].as_u64().unwrap() + 6);
            }
        }
        assert_eq!(fs::read(&frozen)?, b"V111");
        assert_eq!(fs::read(p.dirty(&id))?, expected.as_bytes());
        p.submit(&n, &serde_json::Value::Null, Some(&frozen), None)?;
        let newer = p.get(&id)?;
        assert_eq!(newer.state, "dirty");
        assert!(newer.generation > n.generation);
        assert_eq!(drive.range(&newer.account, &newer.remote, 0, 4)?, b"V111");
        assert!(p.process(&id)?);
        let done = p.get(&id)?;
        assert_eq!(done.state, "clean");
        assert_eq!(done.remote, newer.remote);
        assert_eq!(
            drive.range(&done.account, &done.remote, 0, done.size)?,
            expected.as_bytes()
        );
        assert_eq!(p.transfer_summary()?["pending"], 0);
    }
    Ok(())
}

#[test]
fn failed_detach_and_interrupted_handoffs_recover_the_only_copy() -> Result<()> {
    for phase in ["frozen", "registered", "renamed"] {
        let (dir, drive, p) = lab(1)?;
        let id = p.create("/recover", false)?.id;
        p.write(&id, 0, b"safe", false, false)?;
        let mut n = p.get(&id)?;
        let cfg = (*p.config()).clone();
        assert!(p.freeze(&n)?);
        if phase == "frozen" {
            let mut limited = cfg.clone();
            limited.min_free = u64::MAX - 4;
            *p.cfg.write() = std::sync::Arc::new(limited);
            assert!(p.write(&id, 0, b"oops", false, false).is_err());
            assert_eq!(fs::read(p.frozen(&id))?, b"safe");
        } else {
            n.state = "clean".into();
            n.version = "confirmed-version".into();
            let c = p.db.lock();
            let tx = c.unchecked_transaction()?;
            p.register_whole(&tx, &n, true)?;
            db::save(&tx, &n)?;
            tx.commit()?;
            if phase == "renamed" {
                fs::rename(p.frozen(&id), p.cache_file(&n, WHOLE))?;
            }
        }
        drop(p);
        let p = Engine::open(dir.path(), cfg, drive)?;
        let mut data = [0u8; 4];
        p.read(&id, 0, &mut data)?;
        assert_eq!(&data, b"safe");
        assert!(!p.frozen(&id).exists());
        assert_eq!(
            p.db.lock()
                .query_row("SELECT count(*) FROM frozen", [], |r| r.get::<_, i64>(0))?,
            0
        );
        if phase == "frozen" {
            assert!(p.process(&id)?);
        }
    }
    Ok(())
}

#[test]
fn v2_upgrade_preserves_pending_generation_and_backs_up_once() -> Result<()> {
    let (dir, drive, p) = lab(2)?;
    let id = p.create("/pending", false)?.id;
    p.write(&id, 0, b"uncommitted", false, false)?;
    let cfg = (*p.config()).clone();
    p.db.lock()
        .execute_batch("DROP TABLE frozen; PRAGMA user_version=2;")?;
    drop(p);
    for _ in 0..2 {
        let pool = Engine::open(dir.path(), cfg.clone(), drive.clone())?;
        let c = pool.db.lock();
        assert_eq!(
            c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            3
        );
        assert_eq!(db::node(&c, &id)?.state, "dirty");
        assert_eq!(fs::read(pool.dirty(&id))?, b"uncommitted");
    }
    let copies = fs::read_dir(dir.path().join("metadata"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|e| e.file_name().to_string_lossy().starts_with("before-v3-"))
        .collect::<Vec<_>>();
    assert_eq!(copies.len(), 1);
    let old = rusqlite::Connection::open(copies[0].path())?;
    assert_eq!(
        old.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        2
    );
    assert_eq!(db::node(&old, &id)?.state, "dirty");
    Ok(())
}

#[test]
fn hard_exit_during_each_handoff_restarts_twice() -> Result<()> {
    const ENV: &str = "ADP_LAB_TEST_STOP";
    if std::env::var_os(ENV).is_some() {
        let dir = std::env::current_dir()?;
        let cfg: Config = serde_json::from_slice(&fs::read(dir.join("synthetic.json"))?)?;
        ensure!(cfg.demo, "test only");
        let p = Engine::open(&dir, cfg, std::sync::Arc::new(Lab::new(&dir)?))?;
        p.process(&p.stat("/recover.bin")?.id)?;
        bail!("did not hit injection point")
    }
    for point in ["intent", "upload", "ack", "ledger", "takeover"] {
        let (dir, drive, p) = lab(2)?;
        let id = p.create("/recover.bin", false)?.id;
        let expected = vec![91u8; 131_111];
        p.write(&id, 0, &expected, false, false)?;
        let cfg = (*p.config()).clone();
        fs::write(dir.path().join("synthetic.json"), serde_json::to_vec(&cfg)?)?;
        drop(p);
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(dir.path())
            .env(ENV, point)
            .args([
                "--exact",
                "transfer::versions::hard_exit_during_each_handoff_restarts_twice",
                "--nocapture",
            ])
            .output()?;
        assert_eq!(
            child.status.code(),
            Some(75),
            "{point} {}",
            String::from_utf8_lossy(&child.stderr)
        );
        for _ in 0..2 {
            let p = Engine::open(dir.path(), cfg.clone(), drive.clone())?;
            let mut buf = vec![0; expected.len()];
            p.read(&id, 0, &mut buf)?;
            ensure!(buf == expected, "bytes lost at {point}");
            if p.get(&id)?.state != "clean" {
                assert!(p.process(&id)?);
            }
            let final_file = p.get(&id)?;
            assert_eq!(final_file.state, "clean");
            assert_eq!(p.doctor()?["integrity"], "ok");
            assert_eq!(p.transfer_summary()?["pending"], 0);
            assert_eq!(db::account(&p.db.lock(), "A")?.reserved, 0);
            assert_eq!(
                drive
                    .files("A", "", "trashed=false")?
                    .rows
                    .iter()
                    .filter(|v| v.name == "recover.bin")
                    .count(),
                1
            );
            assert_eq!(
                drive.range("A", &final_file.remote, 0, expected.len() as u64)?,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn incompatible_service_stops_before_migration_or_writes() -> Result<()> {
    let (dir, drive, p) = lab(2)?;
    let cfg = (*p.config()).clone();
    let meta = dir.path().join("metadata");
    let db = meta.join("pool.db");
    let marker = meta.join("upgrade.pending");
    fs::write(&marker, "attempt")?;
    let absent = meta.join("not-there.db");
    assert!(db::inspect_schema(&absent).is_err());
    assert!(!absent.exists());
    assert_eq!(db::inspect_schema(&db)?, db::SCHEMA);
    p.db.lock()
        .pragma_update(None, "user_version", db::SCHEMA + 1)?;
    drop(p);
    let original = crate::provider::hash_file(&db)?;
    assert_eq!(db::inspect_schema(&db)?, db::SCHEMA + 1);
    assert!(Engine::open(dir.path(), cfg.clone(), drive.clone()).is_err());
    assert_eq!(fs::read_to_string(&marker)?, "attempt");
    assert_eq!(crate::provider::hash_file(&db)?, original);
    rusqlite::Connection::open(&db)?.pragma_update(None, "user_version", db::SCHEMA)?;
    let reopened = Engine::open(dir.path(), cfg, drive)?;
    assert!(!marker.exists());
    assert_eq!(db::accounts(&reopened.db.lock())?.len(), 2);
    Ok(())
}
