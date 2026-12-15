use crate::{db, engine::Engine, model::*, provider::Lab, volume};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
};
pub fn lab(count: usize) -> Result<(tempfile::TempDir, Arc<Lab>, Arc<Engine>)> {
    let temp = tempfile::tempdir()?;
    let cfg = Config {
        cache: temp.path().join("cache"),
        demo: true,
        min_free: 0,
        settle_ms: 0,
        letter: std::env::var("ADP_TEST_DRIVE")
            .unwrap_or("W".into())
            .chars()
            .next()
            .unwrap(),
        ..Default::default()
    };
    let drive = Arc::new(Lab::new(temp.path())?);
    let pool = Arc::new(Engine::open(temp.path(), cfg, drive.clone())?);
    for i in 0..count {
        let alias = ((b'A' + i as u8) as char).to_string();
        db::put_account(
            &pool.db.lock(),
            &Account {
                full_scope: true,
                personal_root: "root".into(),
                display_alias: String::new(),
                reserve_bytes: None,
                reserve_percent: None,
                alias: alias.clone(),
                sub: alias.clone(),
                root: "root".into(),
                primary: i == 0,
                policy: String::new(),
                email: String::new(),
                status: "ready".into(),
                limited_until: 0,
                failures: 0,
                capacity: (10 + i as u64) * GIB,
                used: 0,
                reserved: 0,
                checked: now(),
                cursor: String::new(),
                message: String::new(),
            },
        )?;
    }
    Ok((temp, drive, pool))
}
#[test]
fn disk_write_survives_restart() -> Result<()> {
    let (dir, drive, pool) = lab(2)?;
    pool.create("/Test", true)?;
    let f = pool.create("/test/你好.txt", false)?;
    pool.write(&f.id, 0, b"abcdef", false, false)?;
    pool.write(&f.id, 2, b"XYZ", false, false)?;
    pool.flush(&f.id)?;
    let cfg = pool.config().as_ref().clone();
    drop(pool);
    let p = Engine::open(dir.path(), cfg, drive)?;
    assert_eq!(
        p.stat(&format!(
            "{}:\\TEST\\你好.txt",
            p.config().letter.to_ascii_lowercase()
        ))?
        .path,
        "/Test/你好.txt"
    );
    let mut out = [0; 6];
    assert_eq!(p.read(&f.id, 0, &mut out)?, 6);
    assert_eq!(&out, b"abXYZf");
    assert!(p.release(&f.id).is_err());
    assert!(p.delete(&p.stat("/test")?.id).is_err());
    assert!(p.create("/@accounts/fake", false).is_err());
    Ok(())
}
#[path = "center_tests.rs"]
mod center;
mod heat;
#[path = "v2_tests.rs"]
mod v2;
mod watch;
#[test]
#[ignore = "requires installed WinFsp and a free W: drive"]
fn windows_mount() -> Result<()> {
    let (_dir, _drive, pool) = lab(2)?;
    let root = PathBuf::from(format!("{}:\\", pool.config().letter));
    ensure!(!root.exists(), "test letter already in use");
    let mut host = volume::mount(pool.clone())?;
    let base = root.join("中文 Office");
    fs::create_dir(&base).context("create directory")?;
    let report = base.join("report.docx");
    fs::write(&report, b"original").context("first save")?;
    assert_eq!(fs::read(&report)?, b"original");
    let tmp = base.join("~save.tmp");
    {
        let mut f = fs::File::create_new(&tmp)?;
        f.write_all(b"updated contents")?;
        f.seek(SeekFrom::Start(1))?;
        f.write_all(b"P")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &report).context("replace original with temporary file")?;
    assert_eq!(fs::read(base.join("REPORT.docX"))?, b"uPdated contents");
    let listing = fs::read_dir(&base)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].file_name(), "report.docx");
    drop(listing);
    let saved = pool.stat("/中文 Office")?;
    let snapshot = pool.directory(&saved)?;
    assert!(snapshot.formatted.as_ref().unwrap().get().is_some());
    let extra = base.join("second.txt");
    fs::write(&extra, b"second")?;
    assert_eq!(
        fs::read_dir(&base)?
            .collect::<std::io::Result<Vec<_>>>()?
            .len(),
        2
    );
    assert_eq!(snapshot.len(), 1);
    fs::remove_file(extra)?;
    let new = root.join("renamed");
    fs::rename(&base, &new)?;
    assert_eq!(fs::read(new.join("report.docx"))?, b"uPdated contents");
    fs::remove_file(new.join("report.docx"))?;
    fs::remove_dir(new)?;
    host.stop();
    host.unmount();
    drop(host);
    ensure!(!root.exists(), "volume left behind");
    ensure!(
        !pool.changes.lock().pending(),
        "kernel operation announced twice"
    );
    watch::remote_windows_notifications()
}

pub(super) fn members(count: usize) -> Result<(tempfile::TempDir, Arc<Lab>, Arc<Engine>)> {
    let (tmp, d, p) = lab(0)?;
    for i in 0..count {
        let a = ((b'A' + i as u8) as char).to_string();
        d.set_limit(&a, (10 + i as u64) * GIB)?;
        p.register(&a, &a, i == 0)?;
        p.sync_account(&a, true)?;
    }
    Ok((tmp, d, p))
}
pub(super) fn put(p: &Engine, path: &str, data: &[u8]) -> Result<Node> {
    let n = p.create(path, false)?;
    p.write(&n.id, 0, data, false, false)?;
    p.flush(&n.id)?;
    assert!(p.process(&n.id)?);
    p.get(&n.id)
}
#[test]
fn pool_offline_cache_and_rebuild() -> Result<()> {
    let (_tmp, _d, p) = members(2)?;
    let folder = p.create("/Documents", true)?;
    p.process(&folder.id)?;
    let file = put(&p, "/Documents/笔记.txt", b"hello")?;
    assert_eq!(file.account, "A");
    assert!(!file.remote.is_empty());
    p.release(&file.id)?;
    assert_eq!(p.cache_bytes(&file)?, 0);
    p.pin(&file.id, true)?;
    p.online.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut out = [0; 5];
    p.read(&file.id, 0, &mut out)?;
    assert_eq!(&out, b"hello");
    p.write(&file.id, 0, b"world", false, false)?;
    assert!(!p.sync_next()?);
    p.online.store(true, std::sync::atomic::Ordering::Relaxed);
    p.process(&file.id)?;
    p.sync_account("A", false)?;
    assert_eq!(p.get(&file.id)?.state, "clean");
    assert_eq!(p.get(&file.id)?.remote, file.remote);
    p.release(&file.id)?;
    p.read(&file.id, 0, &mut out)?;
    assert_eq!(&out, b"world");
    p.delete(&file.id)?;
    p.process(&file.id)?;
    p.sync_account("A", false)?;
    assert_eq!(p.get(&file.id)?.state, "trashed");
    p.restore(&file.id)?;
    p.process(&file.id)?;
    p.sync_account("A", false)?;
    assert_eq!(p.stat(&file.path)?.id, file.id);
    p.rename(&folder.id, "/Renamed", false)?;
    p.process(&folder.id)?;
    p.sync_account("A", false)?;
    assert_eq!(p.stat("/Renamed/笔记.txt")?.remote, file.remote);
    let db2 = tempfile::tempdir()?;
    let rebuilt = Engine::open(db2.path(), p.config().as_ref().clone(), p.drive.clone())?;
    rebuilt.register("A", "A", true)?;
    rebuilt.sync_account("A", true)?;
    assert_eq!(rebuilt.stat("/Renamed/笔记.txt")?.id, file.id);
    Ok(())
}
#[test]
fn spillover_keeps_existing_and_next_files_together() -> Result<()> {
    let (_tmp, d, p) = members(4)?;
    let dir = p.create("/documents", true)?;
    p.process(&dir.id)?;
    let first = put(&p, "/documents/a", b"one")?;
    d.set_limit("A", 256 * MIB)?;
    p.quota("A")?;
    let next = put(&p, "/documents/b", b"two")?;
    assert_eq!(next.account, "D");
    d.set_limit("A", 20 * GIB)?;
    p.quota("A")?;
    let third = put(&p, "/documents/c", b"three")?;
    assert_eq!(third.account, "D");
    let tmp = p.create("/documents/office.tmp", false)?;
    p.write(&tmp.id, 0, b"replacement", false, false)?;
    p.rename(&tmp.id, &first.path, true)?;
    p.process(&tmp.id)?;
    let saved = p.stat(&first.path)?;
    assert_eq!(saved.account, "A");
    assert_eq!(saved.remote, first.remote);
    assert_eq!(saved.logical_id(), first.id);
    assert_eq!(db::accounts(&p.db.lock())?.len(), 4);
    assert!(p.register("E", "E", false).is_err());
    assert!(p.register("Different", "A", false).is_err());
    Ok(())
}
#[test]
fn independent_failures_and_conflicts() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let f = put(&p, "/edit", b"version one")?;
    let mut o = d.stat("A", &f.remote)?.unwrap();
    p.write(&f.id, 0, b"saved", false, false)?;
    o.name = "externally changed".into();
    d.external("A", o)?;
    p.sync_account("A", false)?;
    assert_eq!(p.get(&f.id)?.state, "conflict");
    assert!(p.dirty(&f.id).exists());
    d.fault("A", "auth: revoked")?;
    assert!(p.sync_account("A", false).is_err());
    assert_eq!(db::account(&p.db.lock(), "A")?.status, "auth");
    let second = put(&p, "/another", b"healthy")?;
    assert_eq!(second.account, "B");
    p.migrate(&second.id, "A", true).unwrap_err();
    assert!(d.stat("B", &second.remote)?.is_some());
    Ok(())
}
#[test]
fn failed_migration_retains_original_then_retries() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let f = put(&p, "/migrate", b"important")?;
    p.migrate(&f.id, "B", true)?;
    d.fault("B", "remote: timeout")?;
    assert!(p.process(&f.id).is_err());
    assert!(!d.stat("A", &f.remote)?.unwrap().trashed);
    d.fault("B", "")?;
    p.retry(&f.id)?;
    p.process(&f.id)?;
    assert!(d.stat("A", &f.remote)?.unwrap().trashed);
    assert_eq!(p.stat(&f.path)?.account, "B");
    Ok(())
}
#[test]
fn simultaneous_view_of_shared_objects_is_read_only() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    for a in ["A", "B"] {
        for remote in ["shared", "same-name"] {
            d.external(
                a,
                Remote {
                    id: remote.into(),
                    parents: vec!["root".into()],
                    name: "name?.txt".into(),
                    ..Default::default()
                },
            )?;
        }
        p.sync_account(a, false)?;
        let files = p.list(&format!("/@Accounts/{a}"))?;
        assert_eq!(files.len(), 2);
        assert_ne!(files[0].path, files[1].path);
        assert!(p.write(&files[0].id, 0, b"x", false, false).is_err());
    }
    let flag = std::sync::atomic::AtomicBool::new(false);
    let files = p.search("shared: ext:txt", 50, &flag)?;
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|f| f.sources == ["A", "B"]));
    let a = p.list("/@Accounts/A")?.remove(0);
    let mut o = db::object(&p.db.lock(), "A", &a.remote)?.unwrap();
    o.trashed = true;
    d.external("A", o)?;
    p.sync_account("A", false)?;
    assert!(p.stat(&a.path).is_err());
    let after = p.search("shared: ext:txt", 50, &flag)?;
    assert_eq!(after.len(), 2);
    assert!(after.iter().any(|f| f.sources == ["B"]));
    Ok(())
}

/// Real SQLite indexes, metadata payloads, cold population, warm name lookups and WinFsp.
/// Run separately from correctness tests so CI runner load does not decide the latency result.
#[test]
#[ignore = "one million generated files, 2 GiB of temporary disk and a free drive letter"]
fn million_names() -> Result<()> {
    use std::time::Instant;
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let (_tmp, _d, p) = members(2)?;
    let started = Instant::now();
    for num in 0..100 {
        let dir = format!("/group-{num:02}");
        let c = p.db.lock();
        let tx = c.unchecked_transaction()?;
        db::save(&tx, &Node::new(&dir, true))?;
        for i in 0..10_000 {
            let mut entry = Node::new(&format!("{dir}/文档-{num:02}-{i:04}-archive.dat"), false);
            entry.account = if num % 2 == 0 { "A" } else { "B" }.into();
            entry.remote = format!("object-{num}-{i}");
            entry.size = (i + 1) * 1024;
            db::save(&tx, &entry)?;
        }
        tx.commit()?;
    }
    eprintln!("Wrote 1,000,000 names in {:?}", started.elapsed());
    let query = |s: &str| p.search(s, 250, &std::sync::atomic::AtomicBool::new(false));
    let started = Instant::now();
    assert_eq!(query("99-9999-archive")?.len(), 1);
    eprintln!("Cold name index and query {:?}", started.elapsed());
    let mut timings = vec![];
    for i in 0..31 {
        let word = format!("{:02}-{:04}-archive", i * 3, i * 320);
        let start = Instant::now();
        let hits = query(&word)?;
        timings.push(start.elapsed());
        assert_eq!(hits.len(), 1);
    }
    timings.sort_unstable();
    let started = Instant::now();
    assert_eq!(p.list("/group-86")?.len(), 10000);
    let listing = started.elapsed();
    let root = PathBuf::from(format!("{}:\\", p.config().letter));
    ensure!(!root.exists(), "test letter busy");
    let mut host = volume::mount(p.clone())?;
    let started = Instant::now();
    let mut rows = fs::read_dir(root.join("group-85"))?;
    rows.next().context("empty directory")??;
    let first = started.elapsed();
    assert_eq!(rows.collect::<std::io::Result<Vec<_>>>()?.len(), 9999);
    let all = started.elapsed();
    let mut list_time = vec![];
    let mut first_time = vec![];
    let mut status_time = vec![];
    for num in 0..31 {
        let path = format!("group-{num:02}");
        let start = Instant::now();
        assert_eq!(p.list(&format!("/{path}"))?.len(), 10000);
        list_time.push(start.elapsed());
        let start = Instant::now();
        let _one = fs::read_dir(root.join(&path))?
            .next()
            .context("expected first result")??;
        first_time.push(start.elapsed());
        let start = Instant::now();
        assert_eq!(p.summary()?["files"], 1_000_000);
        status_time.push(start.elapsed());
    }
    list_time.sort_unstable();
    first_time.sort_unstable();
    status_time.sort_unstable();
    eprintln!(
        "31 distinct 10k directories P95: SQLite {:?}, WinFsp first {:?}, pool summary {:?}",
        list_time[29], first_time[29], status_time[29]
    );
    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    // SAFETY: the pseudo-handle refers to this test process and the counter buffer is writable.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut memory,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    ensure!(ok != 0, "could not measure process");
    eprintln!(
        "Warm 31 samples p50 {:?}, p95 {:?}, max {:?}. 10k SQLite {:?}, WinFsp first {:?}, all {:?}. Working set {} MiB, peak {} MiB",
        timings[15],
        timings[29],
        timings[30],
        listing,
        first,
        all,
        memory.WorkingSetSize >> 20,
        memory.PeakWorkingSetSize >> 20
    );
    host.stop();
    host.unmount();
    Ok(())
}

#[test]
fn lost_success_response_after_restart_reuses_the_committed_object() -> Result<()> {
    use crate::provider::Drive;
    let (tmp, d, p) = members(2)?;
    let n = p.create("/ack.bin", false)?;
    p.write(&n.id, 0, b"commit once", false, false)?;
    p.flush(&n.id)?;
    d.fault("A", "after-commit")?;
    assert!(p.process(&n.id).is_err());
    let remote = d
        .files("A", "", "trashed=false")?
        .rows
        .into_iter()
        .find(|o| o.property("node") == n.id)
        .unwrap();
    let cfg = p.config().as_ref().clone();
    drop(p);
    let p = Engine::open(tmp.path(), cfg, d.clone())?;
    p.sync_account("A", false)?;
    assert_eq!(p.stat(&n.path)?.state, "retry");
    p.retry(&n.id)?;
    p.process(&n.id)?;
    let final_file = p.get(&n.id)?;
    assert_eq!(final_file.remote, remote.id);
    assert_eq!(final_file.version, remote.version);
    assert_eq!(final_file.state, "clean");
    assert_eq!(
        d.files("A", "", "trashed=false")?
            .rows
            .into_iter()
            .filter(|o| o.name == "ack.bin")
            .count(),
        1
    );
    assert_eq!(db::account(&p.db.lock(), "A")?.reserved, 0);
    Ok(())
}

#[test]
fn resumable_migration_does_not_trash_a_changed_source() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let n = put(&p, "/important", b"original content")?;
    p.migrate(&n.id, "B", true)?;
    d.fault("B", "after-commit")?;
    assert!(p.process(&n.id).is_err());
    let mut old = d.stat("A", &n.remote)?.unwrap();
    old.name = "newer content on A".into();
    let newer = d.external("A", old)?;
    p.retry(&n.id)?;
    assert!(p.process(&n.id).is_err());
    let source = d.stat("A", &n.remote)?.unwrap();
    assert_eq!(source.version, newer.version);
    assert!(!source.trashed);
    assert_eq!(p.get(&n.id)?.state, "conflict");
    p.conflicts(&n.id)?;
    assert_eq!(p.stat("/newer content on A")?.id, n.id);
    assert_eq!(db::account(&p.db.lock(), "B")?.reserved, 0);
    p.migrate(&n.id, "B", false)?;
    assert!(p.process(&n.id)?);
    assert_eq!(p.get(&n.id)?.account, "B");
    Ok(())
}

#[test]
fn read_only_policy_survives_an_outage_and_new_writes_use_other_members() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let n = put(&p, "/old", b"existed")?;
    p.account_status("A", "readonly", "")?;
    d.fault("A", "remote: unavailable")?;
    assert!(p.sync_account("A", false).is_err());
    d.fault("A", "")?;
    p.sync_account("A", false)?;
    assert_eq!(db::account(&p.db.lock(), "A")?.mode(), "readonly");
    assert!(p.write(&n.id, 0, b"bad", false, false).is_err());
    assert!(p.rename(&n.id, "/new", false).is_err());
    assert!(p.delete(&n.id).is_err());
    let m = put(&p, "/new", b"new content")?;
    assert_eq!(m.account, "B");
    p.account_status("B", "paused", "")?;
    assert!(p.create("/nowhere", false).is_err());
    p.account_status("A", "ready", "")?;
    p.write(&n.id, 0, b"ok", false, false)?;
    Ok(())
}

#[test]
fn import_can_be_read_pending_and_never_modifies_a_changed_external_source() -> Result<()> {
    let (tmp, _d, p) = members(2)?;
    let path = tmp.path().join("input");
    fs::write(&path, b"bytes")?;
    let n = p.import(&path, "/new")?;
    let mut data = [0; 4];
    assert_eq!(p.read(&n.id, 1, &mut data)?, 4);
    assert_eq!(&data, b"ytes");
    assert!(p.write(&n.id, 0, b"mine", false, false).is_err());
    fs::write(&path, b"other")?;
    assert!(p.process(&n.id).is_err());
    assert_eq!(p.get(&n.id)?.state, "conflict");
    p.conflicts(&n.id)?;
    assert!(p.stat("/new").is_err());
    assert!(db::import_source(&p.db.lock(), &n.id)?.is_none());
    assert_eq!(fs::read(path)?, b"other");
    Ok(())
}
#[test]
fn volume_flush_waits_for_upload_snapshot_but_reports_external_sharing_errors() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let (_dir, _, p) = lab(1)?;
    let file = p.create("/active.bin", false)?;
    p.write(&file.id, 0, b"snapshot", false, false)?;
    let path = p.dirty(&file.id);
    let read_only = || {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
    };
    let external = read_only()?;
    let error = p.flush_all().unwrap_err().downcast::<std::io::Error>()?;
    assert_eq!(error.raw_os_error(), Some(32));
    drop(external);

    let worker = p.clone();
    let (ready, wait) = std::sync::mpsc::sync_channel(0);
    let snapshot = std::thread::spawn(move || -> Result<()> {
        let _lock = worker.writes[crate::engine::bucket(&file.id)].lock();
        let _file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(worker.dirty(&file.id))?;
        ready.send(())?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        Ok(())
    });
    wait.recv()?;
    let result = p.flush_all();
    snapshot.join().expect("snapshot reader")?;
    result?;
    assert_eq!(fs::read(path)?, b"snapshot");
    Ok(())
}

#[test]
fn unmount_drains_a_delayed_cleanup_but_refuses_a_held_handle() -> Result<()> {
    let (_dir, _, p) = lab(1)?;
    p.hold("test");
    p.hold("test");
    p.close("test");
    assert!(p.wait_closed().is_err());
    let other = p.clone();
    let close = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        other.close("test");
    });
    p.wait_closed()?;
    close.join().unwrap();
    Ok(())
}

#[test]
fn cold_partial_edit_keeps_one_recoverable_copy_and_checks_revision() -> Result<()> {
    use crate::provider::Drive;
    let (tmp, d, p) = members(1)?;
    let bytes = vec![17u8; (BLOCK + 8192) as usize];
    let n = put(&p, "/partial.bin", &bytes)?;
    p.release(&n.id)?;
    let mut remote = d.stat("A", &n.remote)?.unwrap();
    remote.name = "changed.bin".into();
    d.external("A", remote)?;
    assert!(p.write(&n.id, BLOCK - 1, b"replace", false, false).is_err());
    assert_eq!(p.get(&n.id)?.state, "clean");
    assert!(!p.dirty(&n.id).exists());
    p.sync_account("A", false)?;
    let current = p.stat("/changed.bin")?;
    p.release(&current.id)?;
    let before = p.metrics.snapshot();
    p.write(&current.id, BLOCK - 1, b"replace", false, false)?;
    p.flush(&current.id)?;
    let after = p.metrics.snapshot();
    assert_eq!(
        after["download"]["calls"].as_u64().unwrap()
            - before["download"]["calls"].as_u64().unwrap(),
        1
    );
    assert_eq!(p.cache_bytes(&current)?, 0);
    let cfg = (*p.config()).clone();
    drop(p);
    let pool = Engine::open(tmp.path(), cfg, d)?;
    pool.online
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let mut restored = [0; 9];
    pool.read(&current.id, BLOCK - 2, &mut restored)?;
    assert_eq!(&restored, b"\x11replace\x11");
    pool.read(&current.id, 0, &mut restored)?;
    assert_eq!(restored, [17; 9]);
    Ok(())
}

#[test]
fn pin_failure_rolls_back_and_changed_remote_bytes_are_not_cached() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let n = put(&p, "/uncached", b"do not mix versions")?;
    p.release(&n.id)?;
    p.online.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(p.pin(&n.id, true).is_err());
    assert!(!p.get(&n.id)?.pinned);
    p.online.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut o = d.stat("A", &n.remote)?.unwrap();
    o.name = "renamed".into();
    d.external("A", o)?;
    let mut data = [0; 4];
    assert!(p.read(&n.id, 0, &mut data).is_err());
    assert_eq!(p.cache_bytes(&n)?, 0);
    p.sync_account("A", false)?;
    p.read(&n.id, 0, &mut data)?;
    assert_eq!(&data, b"do n");
    Ok(())
}

#[test]
fn native_cloud_search_matches_before_limit_and_never_recalls() -> Result<()> {
    use serde_json::json;
    let (_tmp, _d, p) = members(2)?;
    put(&p, "/unrelated.txt", b"skip")?;
    let n = put(&p, "/项目报告.txt", b"remote")?;
    p.release(&n.id)?;
    let a = std::sync::atomic::AtomicBool::new(false);
    let search = |text: &str, similar: bool| {
        p.dispatch(
            "search.query",
            &json!({"query":"cloud:", "arke":text, "similar":similar, "limit":1}),
            &a,
        )
    };
    for text in ["项目报告", "xmbg", "xiangmubaogao", "XMBG ext:txt"] {
        assert_eq!(search(text, false)?[0]["id"], n.id, "{text}");
        assert_eq!(search(text, true)?, json!([]));
    }
    assert_eq!(search("xmbg ext:pdf", false)?, json!([]));
    assert_eq!(search("xbg", false)?, json!([]));
    assert_eq!(search("xbg", true)?[0]["id"], n.id);
    assert_eq!(p.cache_bytes(&n)?, 0);
    Ok(())
}

#[test]
fn scoped_queries_and_directory_badges_do_not_hydrate_content() -> Result<()> {
    use serde_json::json;
    let (_tmp, _d, p) = members(2)?;
    let dir = p.create("/A", true)?;
    p.process(&dir.id)?;
    put(&p, "/report.txt", b"outside")?;
    let n = put(&p, "/A/Report.TXT", b"inside")?;
    p.release(&n.id)?;
    let a = std::sync::atomic::AtomicBool::new(false);
    let hits = p.search_under("report ext:txt", 10, Some("/a"), true, &a)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, n.id);
    assert_eq!(p.cache_bytes(&n)?, 0);
    p.create("/A/Pending.txt", false)?;
    let rows = p.dispatch("directory.states", &json!({"path":"/a"}), &a)?;
    assert_eq!(rows, json!([{"name":"Pending.txt","state":"dirty"}]));
    let page = p.dispatch("directory.entries", &json!({"path":"/a"}), &a)?;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0]["remote"], false);
    assert_eq!(page["items"][1]["name"], "Report.TXT");
    assert_eq!(page["items"][1]["state"], "clean");
    assert_eq!(page["items"][1]["remote"], true);
    assert_eq!(page["items"][1]["account"], hits[0].account);
    assert_eq!(p.cache_bytes(&n)?, 0);
    Ok(())
}

#[test]
fn parent_delete_waits_for_a_retrying_child_and_checks_the_cloud_again() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let root = p.create("/batch", true)?;
    p.process(&root.id)?;
    let child = p.create("/batch/A", true)?;
    p.process(&child.id)?;
    let file = put(&p, "/batch/A/test.bin", b"test")?;
    p.delete(&file.id)?;
    p.delete(&child.id)?;
    p.delete(&root.id)?;
    d.fault("A", "remote: interrupted")?;
    assert!(p.process(&file.id).is_err());
    d.fault("A", "")?;
    assert_eq!(p.get(&file.id)?.state, "retry");
    assert!(!p.sync_next()?);
    assert_eq!(p.get(&child.id)?.state, "delete");
    assert_eq!(p.get(&root.id)?.state, "delete");
    p.retry(&file.id)?;
    for id in [&file.id, &child.id, &root.id] {
        assert!(p.sync_next()?);
        assert_eq!(p.get(id)?.state, "trashed");
    }
    assert!(p.pending()?.is_empty());
    Ok(())
}

#[test]
fn concurrent_cloud_child_prevents_recursive_trash() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let dir = p.create("/photos", true)?;
    p.process(&dir.id)?;
    let id = p.get(&dir.id)?.remote;
    p.delete(&dir.id)?;
    d.external(
        "A",
        Remote {
            name: "mobile.jpg".into(),
            parents: vec![id.clone()],
            ..Default::default()
        },
    )?;
    assert!(p.process(&dir.id).is_err());
    assert_eq!(p.get(&dir.id)?.state, "conflict");
    assert!(!d.stat("A", &id)?.unwrap().trashed);
    p.conflicts(&dir.id)?;
    p.sync_account("A", false)?;
    assert!(p.stat("/photos/mobile.jpg")?.readonly);
    Ok(())
}

#[test]
fn keep_both_after_cloud_change_commits_the_exact_local_version() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let n = put(&p, "/source.txt", b"one")?;
    p.write(&n.id, 0, b"two", false, false)?;
    let mut remote = d.stat("A", &n.remote)?.unwrap();
    remote.name = "mobile.txt".into();
    d.external("A", remote)?;
    p.sync_account("A", false)?;
    let result = p.conflicts(&n.id)?;
    let copy = p.stat(result["retained_local_copy"].as_str().unwrap())?;
    assert_ne!(copy.id, n.id);
    assert!(p.process(&copy.id)?);
    let mut buf = [0; 3];
    p.release(&copy.id)?;
    p.read(&copy.id, 0, &mut buf)?;
    assert_eq!(&buf, b"two");
    p.read(&p.stat("/mobile.txt")?.id, 0, &mut buf)?;
    assert_eq!(&buf, b"one");
    Ok(())
}

#[test]
fn lost_database_restores_members_roots_preferences_and_content() -> Result<()> {
    use std::sync::atomic::AtomicBool;
    let (tmp, d, p) = members(2)?;
    let dir = p.create("/books", true)?;
    p.process(&dir.id)?;
    let doc = put(&p, "/books/a.txt", b"first")?;
    p.bind_folder("/books", "B")?;
    let next = put(&p, "/books/b.txt", b"second")?;
    let map = tmp.path().join("topology.json");
    p.export_map(&map)?;
    assert!(p.export_map(&map).is_err());
    let text = fs::read_to_string(&map)?;
    for key in [
        "\"sub\"", "cursor", "token", "session", "message", "ticket", "secret",
    ] {
        assert!(!text.contains(key));
    }
    assert_eq!(p.reconcile_map(&map, false)?["files"], 2);
    let backup = p.backup_index()?;
    assert_eq!(
        db::accounts(&rusqlite::Connection::open(&backup)?)?.len(),
        2
    );
    let cfg = p.config().as_ref().clone();
    p.release(&doc.id)?;
    drop(p);
    let root = tmp.path().join("metadata");
    fs::rename(root.join("pool.db"), root.join("lost.db"))?;
    let p = Engine::open(tmp.path(), cfg, d)?;
    assert_eq!(p.summary()?["files"], 0);
    let result = p.dispatch(
        "pool.rebuild",
        &serde_json::Value::Null,
        &AtomicBool::new(false),
    )?;
    assert_eq!(result["files"], 2);
    let report = p.reconcile_map(&map, true)?;
    assert_eq!(report["directories"], 1);
    assert_eq!(p.stat("/books")?.account, "B");
    assert_eq!(p.stat("/books/a.txt")?.id, doc.id);
    assert_eq!(p.stat("/books/b.txt")?.id, next.id);
    let mut buf = [0; 5];
    p.read(&doc.id, 0, &mut buf)?;
    assert_eq!(&buf, b"first");
    Ok(())
}

#[test]
fn pinned_directory_receives_new_cloud_versions_offline() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let dir = p.create("/offline", true)?;
    p.process(&dir.id)?;
    p.pin(&dir.id, true)?;
    let n = put(&p, "/offline/document", b"pinned")?;
    let mut cloud = d.stat("A", &n.remote)?.unwrap();
    cloud.name = "updated".into();
    d.external("A", cloud)?;
    p.sync_account("A", false)?;
    let updated = p.stat("/offline/updated")?;
    assert!(updated.pinned);
    assert_eq!(p.cache_bytes(&updated)?, 0);
    p.refresh_pins("A")?;
    p.online.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut buf = [0; 6];
    p.read(&n.id, 0, &mut buf)?;
    assert_eq!(&buf, b"pinned");
    Ok(())
}
#[test]
fn rate_limit_defers_the_assigned_job_without_switching_identities() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let n = p.create("/rate", false)?;
    p.write(&n.id, 0, b"write", false, false)?;
    d.fault("A", "limited: HTTP 429")?;
    assert!(p.process(&n.id).is_err());
    let a = db::account(&p.db.lock(), "A")?;
    assert!(a.rate_limited());
    d.fault("A", "")?;
    p.retry(&n.id)?;
    assert!(p.process(&n.id).is_err());
    assert_eq!(p.get(&n.id)?.account, "A");
    let mut a = db::account(&p.db.lock(), "A")?;
    a.limited_until = now() - 1;
    db::put_account(&p.db.lock(), &a)?;
    p.sync_account("A", false)?;
    p.retry(&n.id)?;
    p.process(&n.id)?;
    assert_eq!(p.get(&n.id)?.account, "A");
    Ok(())
}

#[test]
fn snapshot_survives_remote_round_trip_diff_and_history_free_export() -> Result<()> {
    let (tmp, _, p) = members(2)?;
    let source = tmp.path().join("project");
    fs::create_dir(&source)?;
    fs::write(source.join("notes.txt"), "round trip")?;
    fs::write(source.join(".env"), "skip")?;
    let (n, _) = p.snapshot(&source)?;
    while p.sync_next()? {}
    p.release(&n.id)?;
    let dest = tmp.path().join("restored");
    p.restore_snapshot(&n.id, &dest)?;
    assert_eq!(fs::read_to_string(dest.join("notes.txt"))?, "round trip");
    assert!(!dest.join(".env").exists());
    fs::write(source.join("notes.txt"), "new")?;
    let (next, _) = p.snapshot(&source)?;
    while p.sync_next()? {}
    let diff = p.diff_snapshots(&n.id, &next.id)?;
    assert_eq!(diff["added_or_changed"][0], "files/notes.txt");
    let path = tmp.path().join("deliverables.zip");
    assert_eq!(p.export_snapshot(&next.id, &path)?, 1);
    assert!(p.export_snapshot(&next.id, &path).is_err());
    let mut zip = zip::ZipArchive::new(fs::File::open(path)?)?;
    assert_eq!(zip.len(), 1);
    assert_eq!(zip.by_index(0)?.name()?, "notes.txt");
    Ok(())
}

#[test]
fn bounded_text_preview_and_recent_filters_do_not_trigger_bulk_reads() -> Result<()> {
    use std::sync::atomic::AtomicBool;
    let (_tmp, _, p) = members(2)?;
    let n = put(&p, "/notes.md", &vec![b'x'; 512 * 1024])?;
    p.release(&n.id)?;
    assert_eq!(p.head(&n)?.len(), 65536);
    assert_eq!(p.cache_bytes(&n)?, 0);
    let cancel = AtomicBool::new(false);
    assert!(
        p.search_under("recent:", 20, None, true, &cancel)?
            .is_empty()
    );
    p.read(&n.id, 0, &mut [0; 3])?;
    assert_eq!(
        p.search_under("recent:", 20, None, true, &cancel)?[0].id,
        n.id
    );
    Ok(())
}

#[test]
fn low_space_keeps_dirty_bytes_and_rejects_growth() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let n = p.create("/pending", false)?;
    p.write(&n.id, 0, b"protected", false, false)?;
    p.flush(&n.id)?;
    let mut cfg = p.config().as_ref().clone();
    drop(p);
    cfg.min_free = u64::MAX;
    let p = Engine::open(tmp.path(), cfg, d)?;
    assert_eq!(p.cache_stats()?["local_writable"], 0);
    let err = p.write(&n.id, 0, b"growing", true, false).unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
        Some(112)
    );
    assert!(p.release(&n.id).is_err());
    assert_eq!(fs::read(p.dirty(&n.id))?, b"protected");
    Ok(())
}

#[test]
fn changes_after_start_cursor_repair_a_paginated_listing() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    d.fault("A", "between-pages")?;
    p.sync_account("A", true)?;
    let n = p.stat("/@Accounts/A/arrived-between-pages.txt")?;
    assert!(n.readonly);
    let flag = std::sync::atomic::AtomicBool::new(false);
    assert_eq!(p.search("account:A gcontent:between", 10, &flag)?.len(), 1);
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(p.search("gcontent:between", 10, &flag)?.is_empty());
    Ok(())
}
#[test]
fn removed_remote_revokes_its_cached_content() -> Result<()> {
    use crate::provider::Drive;
    let (_tmp, d, p) = members(2)?;
    let n = put(&p, "/access.txt", b"protected")?;
    p.pin(&n.id, true)?;
    assert_eq!(p.cache_bytes(&n)?, 9);
    d.trash("A", &n.remote, true)?;
    p.sync_account("A", false)?;
    assert!(p.stat(&n.path).is_err());
    assert!(p.read(&n.id, 0, &mut [0; 1]).is_err());
    assert_eq!(p.cache_bytes(&n)?, 0);
    Ok(())
}

#[test]
fn retained_migration_has_one_writable_path_even_after_rebuild() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let original = put(&p, "/keep.bin", b"move without deleting")?;
    p.migrate(&original.id, "B", false)?;
    assert!(p.process(&original.id)?);
    let check = |p: &Engine| -> Result<()> {
        let f = p.stat("/keep.bin")?;
        assert_eq!(f.account, "B");
        assert_eq!(f.id, original.id);
        assert_eq!(p.list("/")?.iter().filter(|n| !n.dir).count(), 1);
        let old = p.stat("/@Accounts/A/keep.bin")?;
        assert_eq!(old.remote, original.remote);
        assert!(old.readonly);
        assert!(p.delete(&old.id).is_err());
        Ok(())
    };
    for a in ["A", "B"] {
        p.sync_account(a, true)?;
    }
    check(&p)?;
    let cfg = p.config().as_ref().clone();
    drop(p);
    let dir = tmp.path().join("metadata");
    fs::rename(dir.join("pool.db"), dir.join("original.db"))?;
    let p = Engine::open(tmp.path(), cfg, d)?;
    p.prepare_rebuild()?;
    for a in ["A", "B"] {
        p.sync_account(a, true)?;
    }
    check(&p)
}

#[test]
fn headless_download_uses_cached_data_and_never_overwrites() -> Result<()> {
    let (tmp, _d, p) = members(1)?;
    let n = put(&p, "/local.bin", b"headless")?;
    let local = tmp.path().join("download.bin");
    let params = serde_json::json!({"path":n.path,"to":local});
    let cancel = std::sync::atomic::AtomicBool::new(false);
    p.online.store(false, std::sync::atomic::Ordering::Release);
    p.dispatch("file.download", &params, &cancel)?;
    assert_eq!(fs::read(&local)?, b"headless");
    fs::write(&local, b"prior data")?;
    assert!(p.dispatch("file.download", &params, &cancel).is_err());
    assert_eq!(fs::read(local)?, b"prior data");
    assert!(p.dispatch("file.revisions", &params, &cancel).is_err());
    Ok(())
}

#[test]
fn large_new_file_reselects_account_after_live_quota_check() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let n = p.create("/large", false)?;
    p.truncate(&n.id, 64 * MIB)?;
    d.set_limit("A", 270 * MIB)?;
    assert!(p.process(&n.id)?);
    let f = p.get(&n.id)?;
    assert_eq!(f.account, "B");
    assert_eq!(f.size, 64 * MIB);
    Ok(())
}

#[test]
fn abrupt_exit_on_either_side_of_sqlite_commit_is_atomic() -> Result<()> {
    const CHILD: &str = "ADP_TEST_SQLITE_EXIT";
    if let Some(phase) = std::env::var_os(CHILD) {
        let dir = std::env::current_dir()?;
        let db = db::open(&dir.join("metadata").join("pool.db"))?;
        let tx = db.unchecked_transaction()?;
        let mut n = db::resolve(&tx, "/before")?;
        db::relocate(&tx, &mut n, "/after")?;
        db::record(&tx, &n.id, "rename", "/before")?;
        if phase == "commit" {
            tx.commit()?;
        }
        // Bypass all SQLite and Rust destructors, including Transaction::drop.
        std::process::exit(74);
    }
    for (phase, retained, absent) in [
        ("rollback", "/before", "/after"),
        ("commit", "/after", "/before"),
    ] {
        let (tmp, d, p) = members(2)?;
        let n = p.create("/before", false)?;
        p.write(&n.id, 0, b"saved", false, false)?;
        p.flush(&n.id)?;
        let cfg = p.config().as_ref().clone();
        drop(p);
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(tmp.path())
            .env(CHILD, phase)
            .args([
                "--exact",
                "lab_tests::abrupt_exit_on_either_side_of_sqlite_commit_is_atomic",
            ])
            .output()?;
        assert_eq!(child.status.code(), Some(74), "{child:?}");
        let p = Engine::open(tmp.path(), cfg, d)?;
        assert_eq!(p.stat(retained)?.id, n.id);
        assert!(p.stat(absent).is_err());
        assert_eq!(p.doctor()?["integrity"], "ok");
        assert!(p.process(&n.id)?);
        p.release(&n.id)?;
        let mut data = [0; 5];
        p.read(&n.id, 0, &mut data)?;
        assert_eq!(&data, b"saved");
    }
    Ok(())
}

#[test]
fn cache_headroom_only_charges_unwritten_part_of_copies() -> Result<()> {
    let (_root, _drive, p) = members(2)?;
    let temporary = p.config().cache.join("staging").join("copy");
    let claim = p.allocating.track(&temporary, 128);
    assert_eq!(p.cache_stats()?["pending_copies"], 128);
    fs::write(&temporary, [1; 48])?;
    let now = p.cache_stats()?;
    assert_eq!(now["retained"], 48);
    assert_eq!(now["pending_copies"], 80);
    assert_eq!(now["local_writable"], now["free"].as_u64().unwrap() - 80);
    drop(claim);
    let after = p.cache_stats()?;
    assert_eq!(after["pending_copies"], 0);
    assert_eq!(after["local_writable"], after["free"]);
    Ok(())
}
