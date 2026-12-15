use super::*;
use crate::lab_tests::members;
use rusqlite::{Connection, params};
use std::thread;

fn candidate(
    c: &Connection,
    path: &str,
    a: &str,
    id: &str,
    digest: &str,
    size: u64,
) -> Result<Node> {
    let r = Remote {
        id: id.into(),
        name: leaf(path).into(),
        version: "7".into(),
        mime_type: "application/octet-stream".into(),
        head_revision_id: "head".into(),
        size: Some(size.to_string()),
        sha256_checksum: digest.into(),
        owned_by_me: true,
        ..Default::default()
    };
    db::put_object(c, a, &r, "delta")?;
    let mut n = Node::new(path, false);
    n.account = a.into();
    n.remote = id.into();
    n.size = size;
    n.version = r.version_key();
    db::save(c, &n)?;
    Ok(n)
}
fn page(p: &Engine, id: &Value, args: &Value) -> Result<Value> {
    let start = Instant::now();
    let mut query = args.clone();
    query["report"] = id.clone();
    loop {
        let v = p.report_call("duplicate.page", &query)?;
        if v["state"] == "done" {
            return Ok(v);
        }
        ensure!(
            start.elapsed() < Duration::from_secs(32),
            "report did not finish"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn one_body_per_drive_id_excluding_dirty_retained_unowned_and_stale_objects() -> Result<()> {
    for count in [2, 4] {
        let (_dir, _d, p) = members(count)?;
        let sha = "a".repeat(64);
        let upper = sha.to_ascii_uppercase();
        {
            let c = p.db.lock();
            let tx = c.unchecked_transaction()?;
            let bytes = 5 * MIB;
            for (path, a, id) in [
                ("/a", "A", "1"),
                ("/b", "B", "2"),
                ("/c", "A", "3"),
                ("/shared", "B", "3"),
                ("/@Accounts/A/first", "A", "shadow"),
                ("/retained", "B", "old"),
                ("/later", "B", "defer"),
            ] {
                candidate(
                    &tx,
                    path,
                    a,
                    id,
                    if id == "2" { &upper } else { &sha },
                    bytes,
                )?;
            }
            tx.execute("INSERT INTO retained VALUES('B','old')", [])?;
            tx.execute(
                "INSERT INTO deferred_projections VALUES('B','defer','unused')",
                [],
            )?;
            candidate(&tx, "/none", "A", "no-sha", "", bytes)?;
            candidate(&tx, "/empty", "B", "zero", &sha, 0)?;
            candidate(&tx, "/x (2)", "A", "other", &"b".repeat(64), bytes)?;
            for (i, state) in ["dirty", "uploading", "conflict", "trashed", "blocked"]
                .iter()
                .enumerate()
            {
                let id = format!("skip-{i}");
                let mut n = candidate(&tx, &format!("/{id}"), "B", &id, &sha, bytes)?;
                n.state = state.to_string();
                db::save(&tx, &n)?;
            }
            for id in ["unowned", "moved", "trash", "drive-doc", "link"] {
                let mut n = candidate(&tx, &format!("/{id}"), "A", id, &sha, bytes)?;
                let mut r = db::object(&tx, "A", id)?.unwrap();
                match id {
                    "unowned" => r.owned_by_me = false,
                    "trash" => r.trashed = true,
                    "drive-doc" => r.mime_type = "application/vnd.google-apps.document".into(),
                    "link" => r.mime_type = "application/vnd.google-apps.shortcut".into(),
                    _ => r.name = "changed".into(),
                }
                db::put_object(&tx, "A", &r, "delta")?;
                if id != "moved" {
                    n.version = r.version_key();
                    n.mime = r.mime_type;
                    db::save(&tx, &n)?;
                }
            }
            tx.commit()?;
        }
        p.online.store(false, Relaxed);
        let before = p.metrics.snapshot();
        let job = p.report_call("duplicate.start", &Value::Null)?;
        assert!(p.report_call("duplicate.start", &Value::Null).is_err());
        let id = &job["report"];
        let summary = page(&p, id, &json!({}))?;
        assert_eq!(summary["bytes"], 10 * MIB);
        assert_eq!(summary["items"][0]["count"], 3);
        assert_eq!(summary["groups"], 1);
        assert_eq!(summary["aliases"], 1);
        assert_eq!(summary["empty"], 1);
        assert_eq!(summary["missing"], 1);
        assert_eq!(summary["excluded"], 12);
        assert_eq!(before, p.metrics.snapshot());
        let list = page(&p, id, &json!({"group":0}))?;
        let locate = json!({"report":id,"group":0,"index":0});
        assert_eq!(
            p.report_call("duplicate.locate", &locate)?["path"],
            list["items"][0]["path"]
        );
        let mut changed = p.stat("/a")?;
        changed.version = "new".into();
        db::save(&p.db.lock(), &changed)?;
        assert!(p.report_call("duplicate.locate", &locate).is_err());
        p.reports.0.lock().as_mut().unwrap().since = Instant::now() - TTL;
        assert!(p.report_call("duplicate.page", &job).is_err());
        assert!(p.reports.0.lock().is_none());
    }
    Ok(())
}

#[test]
fn bounded_pages_large_groups_member_cancellation_and_removal() -> Result<()> {
    let (_dir, _d, p) = members(2)?;
    {
        let c = p.db.lock();
        let tx = c.unchecked_transaction()?;
        for i in 0..220 {
            let hash = format!("{:064x}", if i < 110 { 0 } else { i / 2 });
            candidate(
                &tx,
                &format!("/item-{i:04}"),
                "A",
                &format!("file-{i}"),
                &hash,
                100,
            )?;
        }
        tx.commit()?;
    }
    let job = p.report_call("duplicate.start", &Value::Null)?;
    let id = &job["report"];
    let mut found = HashSet::new();
    for offset in [0, 50, 100] {
        let data = page(&p, id, &json!({"group":0,"offset":offset,"limit":999999}))?;
        assert!(serde_json::to_vec(&data)?.len() < 16 * MIB as usize);
        for row in data["items"].as_array().unwrap() {
            assert!(found.insert(row["path"].as_str().unwrap().to_owned()));
        }
    }
    assert_eq!(found.len(), 110);
    assert_eq!(
        page(&p, id, &json!({"offset":50}))?["items"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    p.report_call("duplicate.cancel", &job)?;
    assert!(p.report_call("duplicate.page", &job).is_err());
    let next = p.report_call("duplicate.start", &Value::Null)?;
    p.reports.invalidate();
    let now = Instant::now();
    while p.reports.0.lock().is_some() {
        ensure!(now.elapsed() < Duration::from_secs(2), "cancel timeout");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(p.report_call("duplicate.page", &next).is_err());
    Ok(())
}

pub(crate) fn fixture(p: &Engine) -> Result<()> {
    let c = p.db.lock();
    for group in 0..10 {
        let tx = c.unchecked_transaction()?;
        let folder = format!("/group-{group:02}");
        db::save(&tx, &Node::new(&folder, true))?;
        for i in 0..10000 {
            let number = group * 10000 + i;
            let digest = if number < 20000 { number / 2 } else { number };
            let name = format!("{folder}/文档-{i:05}.dat");
            candidate(
                &tx,
                &name,
                if i % 2 == 0 { "A" } else { "B" },
                &format!("file-{number:08}"),
                &format!("{digest:064x}"),
                1024,
            )?;
        }
        tx.commit()?;
    }
    Ok(())
}
fn memory() -> usize {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    // SAFETY: a writable buffer of the stated size for this process.
    unsafe {
        let mut info: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        assert_ne!(
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut info,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32
            ),
            0
        );
        info.WorkingSetSize
    }
}
#[test]
#[ignore = "100k index and concurrent writer benchmark"]
fn duplicate_report_100k() -> Result<()> {
    let (_dir, _d, p) = members(4)?;
    fixture(&p)?;
    let wal = p.home.join("metadata/pool.db-wal");
    let mut starts = vec![];
    for i in 0..20 {
        let t = Instant::now();
        let token = p.report_call("duplicate.start", &Value::Null)?;
        starts.push(t.elapsed().as_micros());
        thread::sleep(Duration::from_millis(i * 3));
        let t = Instant::now();
        p.report_call("duplicate.cancel", &token)?;
        while p.reports.0.lock().is_some() {
            thread::sleep(Duration::from_millis(1));
        }
        println!("cancel_us={}", t.elapsed().as_micros());
        assert!(t.elapsed() < Duration::from_secs(2));
    }
    starts.sort_unstable();
    println!("start_p95_us={}", starts[18]);
    assert!(starts[18] <= 500000);
    for scanning in [false, true] {
        p.db.lock()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let begin = Instant::now();
        let rss = memory();
        let mut peak = rss;
        let mut peak_wal = 0;
        let token = if scanning {
            p.report_call("duplicate.start", &Value::Null)?
        } else {
            Value::Null
        };
        let mut listings = Vec::new();
        for i in 0..120 {
            let now = Instant::now();
            assert_eq!(p.list("/group-00")?.len(), 10000);
            listings.push(now.elapsed().as_micros());
            p.db.lock().execute(
                "UPDATE nodes SET updated=? WHERE key='/group-00/文档-00000.dat'",
                params![i],
            )?;
            peak = peak.max(memory());
            peak_wal = peak_wal.max(wal_len(&wal)?);
        }
        if scanning {
            let r = page(&p, &token["report"], &json!({}))?;
            println!("report_ms={}", r["elapsed_ms"]);
            assert!(r["elapsed_ms"].as_u64().unwrap() <= 30000);
            assert_eq!(r["groups"], 10000);
            assert_eq!(r["bytes"], 10000 * 1024);
            p.report_call("duplicate.cancel", &token)?;
        }
        listings.sort_unstable();
        println!(
            "scan={scanning} total_ms={} dir_p95_us={} rss_delta={} wal_peak={peak_wal}",
            begin.elapsed().as_millis(),
            listings[113],
            peak - rss
        );
        assert!(peak - rss <= 128 * MIB as usize);
        assert!(peak_wal <= 64 * MIB);
    }
    Ok(())
}
