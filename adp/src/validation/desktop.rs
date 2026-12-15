//! Opt-in performance control using the existing app-specific desktop grant.
//! Uses a new test database, a separate W: volume and random content only.
//! Never registers another managed root or enumerates the user's Drive.
use super::*;
use crate::{google::Google, provider::Drive, volume};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[test]
#[ignore = "manual only: uses an existing ADP desktop account, W: and live Drive bandwidth"]
fn desktop_transfer_control() -> Result<()> {
    ensure!(
        std::env::var("ADP_TEST_LIVE").as_deref() == Ok("desktop-control"),
        "opt in to a desktop control"
    );
    let home = crate::auth::desktop_home()?;
    let cfg = crate::api::config(&home)?;
    ensure!(
        !cfg.demo && !home.join("service.json").exists() && !Path::new("W:\\").try_exists()?,
        "expected the active desktop profile and a free W:"
    );
    let alias = std::env::var("ADP_TEST_MEMBER")?;
    crate::index::check_alias(&alias)?;
    let size: u64 = std::env::var("ADP_TEST_MIB")?.parse()?;
    ensure!((8..=1024).contains(&size), "invalid control size");
    let mut a = {
        let source = rusqlite::Connection::open_with_flags(
            home.join("metadata/pool.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db::account(&source, &alias)?
    };
    ensure!(
        a.eligible() && a.alias == alias && a.available() > 3 * size * MIB,
        "account not ready for control"
    );
    let google = Arc::new(Google::new(&home)?);
    google.verify_member(&alias, &a.sub)?;
    a.full_scope = google.full_scope(&alias)?;
    ensure!(!a.full_scope, "use the service suite for a full grant");
    a.personal_root = google.personal_root(&alias)?;
    a.root = "unused".into();
    a.cursor.clear();
    a.primary = true;
    // Keep a private, recoverable registration on failure, never the grant.
    let dir = tempfile::Builder::new()
        .prefix("adp-control-")
        .tempdir_in(&home)?;
    let resume = std::env::var("ADP_TEST_RESUME").ok();
    let marker = if let Some(id) = &resume {
        uuid::Uuid::parse_str(id)?.to_string()
    } else {
        uuid()
    };
    let journal = home.join(format!("control-{marker}.json"));
    fs::write(dir.path().join("validation.id"), &marker)?;
    let cache = tempfile::Builder::new()
        .prefix("adp-probe-")
        .tempdir_in(cfg.cache.parent().context("no cache volume")?)?;
    let test = Config {
        cache: cache.path().join("cache"),
        letter: 'W',
        ..Config::default()
    };
    let mut engine = Engine::open(dir.path(), test, google.clone())?;
    let t = engine.validation.as_mut().unwrap();
    t.journal = journal.clone();
    if resume.is_some() {
        *t.receipts.lock() = serde_json::from_slice(&fs::read(&journal)?)?;
    }
    let e = Arc::new(engine);
    measure(&e, &a, size, cache.path())?;
    fs::remove_file(journal)?;
    Ok(())
}
fn measure(e: &Arc<Engine>, a: &Account, size: u64, scratch: &Path) -> Result<()> {
    let t = e.validation.as_ref().unwrap();
    let alias = &a.alias;
    let mut rows = t.receipts.lock();
    let resume = !rows.is_empty();
    if resume {
        ensure!(
            rows.len() == 2
                && rows.iter().all(|r| r.account == *alias)
                && rows[0].directory
                && rows[0].parent == a.personal_root
                && rows[0].name == leaf(&t.root)
                && !rows[1].directory
                && rows[1].parent == rows[0].id
                && rows[1].name == "direct.bin"
                && rows[1].digest.len() == 64,
            "expected a registered, interrupted download"
        );
    }
    let before = Instant::now();
    let folder = t.create(e, &mut rows, alias, &a.personal_root, leaf(&t.root), None)?;
    let setup = before.elapsed().as_secs_f64();
    let payload = t.folder.join("payload.bin");
    let (file, direct_up) = if resume {
        let old = &rows[1];
        let file = e
            .drive
            .stat(alias, &old.id)?
            .context("registered file is absent")?;
        ensure!(
            file.id == old.id
                && file.name == old.name
                && file.parent() == folder.id
                && file.owned_by_me
                && !file.trashed
                && !file.dir()
                && file.size() == size * MIB
                && file.sha256_checksum == old.digest
                && file.property("adp").is_empty(),
            "registered file was changed"
        );
        eprintln!(
            "resumed; Drive changed counter since upload = {}",
            !file.matches_version(&old.version)
        );
        (file, 0.)
    } else {
        drop(rows);
        e.validation_call("accept.source", &json!({"mib":size}))?;
        rows = t.receipts.lock();
        let before = Instant::now();
        let file = t.create(
            e,
            &mut rows,
            alias,
            &folder.id,
            "direct.bin",
            Some(&payload),
        )?;
        (file, before.elapsed().as_secs_f64())
    };
    drop(rows);
    let hash = file.sha256_checksum.as_str();
    eprintln!("folder {setup:.2} direct up {direct_up:.2}; starting direct download");
    {
        let c = e.db.lock();
        db::put_account(&c, a)?;
        db::save(&c, &crate::recovery::source_root(a))?;
        for item in [&folder, &file] {
            db::put_object(&c, alias, item, "control")?;
            e.materialize(
                &c,
                a,
                &item.id,
                &mut Default::default(),
                &mut Default::default(),
            )?;
        }
    }
    let mut host = volume::mount(e.clone())?;
    let local = PathBuf::from(e.config().windows_path(&t.root));
    let direct = local.join("direct.bin");
    let via = local.join("mounted.bin");
    let mut workers = vec![];
    for _ in 0..crate::cache::READ_AHEAD_WORKERS {
        let engine = Arc::clone(e);
        workers.push(std::thread::spawn(move || engine.prefetch_worker()));
    }
    let result = (|| -> Result<()> {
        // Extra local cold pairs reuse only the registered immutable cloud sample.
        arke_adp_client::verify_volume('W', &e.config().pool)?;
        let sample = e.stat(direct.to_str().unwrap())?;
        ensure!(
            sample.remote == file.id && e.cache_bytes(&sample)? == 0,
            "expected cold sample"
        );
        let mut out = tempfile::NamedTempFile::new_in(scratch)?;
        let before = Instant::now();
        e.drive.download_full(alias, &file, out.as_file_mut())?;
        out.as_file().sync_all()?;
        let direct_down = before.elapsed().as_secs_f64();
        ensure!(hash_file(out.path())? == hash, "direct checksum");
        if resume {
            fs::copy(out.path(), &payload)?;
        }
        eprintln!("direct down {direct_down:.2}; starting cold mounted download");
        drop(out);
        let mut out = tempfile::NamedTempFile::new_in(scratch)?;
        let before = Instant::now();
        file_copy(&direct, out.as_file_mut()).context("mounted download")?;
        let mounted_down = before.elapsed().as_secs_f64();
        ensure!(hash_file(out.path())? == hash, "mounted download checksum");
        drop(out);
        let repeats = std::env::var("ADP_TEST_COLD_REPEATS")
            .ok()
            .map(|v| v.parse::<u32>())
            .transpose()?
            .unwrap_or(0);
        ensure!(repeats <= 6, "expected at most six extra download pairs");
        let snapshot = e.metrics.snapshot();
        eprintln!(
            "mounted down {mounted_down:.2} (initial pair), streams {} ranges {}",
            snapshot["sequence"]["calls"], snapshot["range_fetch"]["calls"]
        );
        for round in 1..=repeats {
            host.stop();
            host.unmount();
            e.release(&sample.id)?;
            host = volume::mount(e.clone())?;
            arke_adp_client::verify_volume('W', &e.config().pool)?;
            ensure!(
                e.cache_bytes(&sample)? == 0,
                "failed to evict the old sample"
            );
            let measure = |via_disk: bool| -> Result<f64> {
                let mut out = tempfile::NamedTempFile::new_in(scratch)?;
                let network = || e.metrics.snapshot()["download"]["bytes"].as_u64().unwrap();
                let initial = network();
                let start = Instant::now();
                if via_disk {
                    file_copy(&direct, out.as_file_mut())?;
                } else {
                    e.drive.download_full(alias, &file, out.as_file_mut())?;
                    out.as_file().sync_all()?;
                }
                let seconds = start.elapsed().as_secs_f64();
                ensure!(
                    !via_disk || network() - initial >= size * MIB,
                    "expected cold volume traffic"
                );
                ensure!(hash_file(out.path())? == hash, "repeated download checksum");
                Ok(seconds)
            };
            let first_mounted = round % 2 != 0;
            let t1 = measure(first_mounted)?;
            let t2 = measure(!first_mounted)?;
            let (via, straight) = if first_mounted { (t1, t2) } else { (t2, t1) };
            eprintln!(
                "pair {round}: volume {via:.3}s direct {straight:.3}s T3 {:.2}%",
                100. * straight / via
            );
        }
        eprintln!("starting mounted upload");
        let before = Instant::now();
        file_copy(&payload, &mut File::create_new(&via)?).context("mounted write")?;
        let local_s = before.elapsed().as_secs_f64();
        let n = e.stat(via.to_str().unwrap())?;
        while e.get(&n.id)?.state != "clean" {
            ensure!(
                before.elapsed() < Duration::from_secs(1800),
                "control timeout"
            );
            if !e.sync_next()? {
                std::thread::sleep(Duration::from_millis(180));
            }
        }
        let mounted_up = before.elapsed().as_secs_f64();
        let receipt = e.validation_call("accept.receipt", &json!({"id":n.id}))?;
        let uploaded = &receipt["origins"][0];
        ensure!(
            uploaded["hash"] == hash
                && uploaded["parent"] == folder.id
                && uploaded["size"] == size * MIB,
            "mounted upload receipt"
        );
        let metrics = e.metrics.snapshot();
        ensure!(
            metrics["download"]["bytes"].as_u64().unwrap() >= size * MIB,
            "expected real download"
        );
        println!(
            "CONTROL {}",
            json!({"MiB":size,"resumed":resume,"sha256":hash,"create_folder_s":setup,"direct_up_s":direct_up,
            "direct_down_s":direct_down,"mounted_up_s":mounted_up,"mounted_down_s":mounted_down,"local_s":local_s,
            "T3":100.*direct_down/mounted_down,"T4":(!resume).then_some(100.*direct_up/mounted_up),"metrics":metrics})
        );
        for path in [&via, &direct, &local] {
            let node = e.stat(path.to_str().unwrap())?;
            let refs = e.validation_call("accept.receipt", &json!({"id":node.id}))?;
            ensure!(
                refs["origins"].as_array().unwrap().len() == 1
                    && t.receipts
                        .lock()
                        .iter()
                        .any(|r| r.id == refs["origins"][0]["id"] && r.account == *alias),
                "wrong test binding"
            );
            if node.dir {
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }
            e.process(&node.id)?;
            ensure!(
                e.get(&node.id)?.state == "trashed",
                "failed to trash control"
            );
        }
        let done = e.validation_call("accept.complete", &json!({}))?;
        ensure!(done["checked"] == 3, "expected three receipts");
        println!("PASS checked hashes and three individual cloud trash receipts");
        Ok(())
    })();
    if result.is_err() {
        eprintln!("metrics {}", e.metrics.snapshot());
    }
    e.stop.store(true, Ordering::Release);
    e.readers.notify_all();
    for worker in workers {
        worker.join().unwrap();
    }
    host.stop();
    host.unmount();
    drop(host);
    result
}
fn file_copy(source: &Path, out: &mut File) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
        .open(source)?;
    let mut input = std::io::BufReader::with_capacity(MIB as usize, file);
    std::io::copy(&mut input, out)?;
    out.sync_all()?;
    Ok(())
}
