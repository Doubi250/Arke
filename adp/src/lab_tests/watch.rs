use super::*;
use notify::{
    EventKind, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires WinFsp and a free lab letter"]
pub(super) fn remote_windows_notifications() -> Result<()> {
    let (_home, d, p) = members(2)?;
    let root = PathBuf::from(format!("{}:\\", p.config().letter));
    ensure!(!root.exists(), "lab drive in use");
    let left = d.external(
        "A",
        Remote {
            name: "资料".into(),
            mime_type: FOLDER.into(),
            parents: vec!["root".into()],
            ..Default::default()
        },
    )?;
    let right = d.external(
        "A",
        Remote {
            name: "archive".into(),
            mime_type: FOLDER.into(),
            parents: vec!["root".into()],
            ..Default::default()
        },
    )?;
    p.sync_account("A", false)?;
    let mut host = volume::mount(p.clone())?;
    let result = (|| -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |e| {
            let _ = tx.send(e);
        })?;
        watcher.watch(&root.join("资料"), RecursiveMode::NonRecursive)?;
        watcher.watch(&root.join("archive"), RecursiveMode::NonRecursive)?;
        let mut times = vec![];
        let mut check = |file: Remote, expected: &[(&str, &str)]| -> Result<Remote> {
            let changed = d.external("A", file)?;
            let detected = Instant::now();
            p.sync_account("A", false)?;
            let start = Instant::now();
            println!("lab_sync_us={}", detected.elapsed().as_micros());
            let mut events = Vec::new();
            while events.len() < expected.len() {
                let e = rx.recv_timeout(Duration::from_secs(3))??;
                let path = e.paths[0]
                    .strip_prefix(&root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                let action = match e.kind {
                    EventKind::Create(_) => "created",
                    EventKind::Remove(_) => "deleted",
                    EventKind::Modify(ModifyKind::Name(RenameMode::From)) => "old",
                    EventKind::Modify(ModifyKind::Name(RenameMode::To)) => "new",
                    EventKind::Modify(_) => "modified",
                    _ => "unexpected",
                };
                println!("{} {} {}ms", action, path, start.elapsed().as_millis());
                events.push((action, path));
            }
            let mut actual = events
                .iter()
                .map(|(a, p)| (*a, p.as_str()))
                .collect::<Vec<_>>();
            // Distinct directory handles may complete in either order.
            let mut wanted = expected.to_vec();
            if wanted.len() > 1 && wanted[0].0 == "deleted" {
                wanted.sort();
                actual.sort();
            }
            assert_eq!(actual, wanted);
            times.push(start.elapsed().as_millis());
            Ok(changed)
        };
        let runs = std::env::var("ADP_WATCH_RUNS").map_or(Ok(1), |s| s.parse::<usize>())?;
        for round in 0..runs {
            let mut file = check(
                Remote {
                    name: "note".into(),
                    parents: vec![left.id.clone()],
                    ..Default::default()
                },
                &[("created", "资料/note")],
            )?;
            if round % 2 == 0 {
                file.name = "Note".into();
                file = check(file, &[("old", "资料/note"), ("new", "资料/Note")])?;
            }
            file.name = "newname".into();
            file = check(
                file,
                &[
                    (
                        "old",
                        if round % 2 == 0 {
                            "资料/Note"
                        } else {
                            "资料/note"
                        },
                    ),
                    ("new", "资料/newname"),
                ],
            )?;
            file.size = Some("10".into());
            file = check(file, &[("modified", "资料/newname")])?;
            file.parents = vec![right.id.clone()];
            file = check(
                file,
                &[("deleted", "资料/newname"), ("created", "archive/newname")],
            )?;
            file.trashed = true;
            check(file, &[("deleted", "archive/newname")])?;
            assert_eq!(fs::read_dir(root.join("archive"))?.count(), 0);
        }
        times.sort();
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        println!("samples={} p95_ms={p95}", times.len());
        ensure!(p95 <= 1000, "notification delay");
        // A single watcher buffer is much smaller than this burst. The
        // application must re-enumerate instead of treating it as a journal.
        let mut burst = crate::changes::Batch::default();
        {
            let c = p.db.lock();
            let tx = c.unchecked_transaction()?;
            for i in 0..10000 {
                let n = Node::new(&format!("/archive/burst-{i:05}"), false);
                db::save(&tx, &n)?;
                burst.record(None, &n);
            }
            tx.commit()?;
        }
        burst.publish(&p);
        let start = Instant::now();
        while p.changes.lock().pending() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        ensure!(!p.changes.lock().pending(), "notifications did not drain");
        std::thread::sleep(Duration::from_millis(550));
        let seen = rx.try_iter().count();
        let index = p.list("/archive")?;
        let names = fs::read_dir(root.join("archive"))?
            .map(|e| e.map(|f| f.file_name()))
            .collect::<std::io::Result<std::collections::HashSet<_>>>()?;
        println!(
            "burst watcher={seen} indexed={} visible={} overflow={}",
            index.len(),
            names.len(),
            p.metrics.snapshot()["notification_overflow"]
        );
        assert_eq!(names.len(), 10000);
        assert!(
            index
                .iter()
                .all(|n| names.contains(std::ffi::OsStr::new(leaf(&n.path))))
        );
        Ok(())
    })();
    host.stop();
    host.unmount();
    drop(host);
    ensure!(!root.exists(), "lab volume left behind");
    result
}

#[test]
fn only_committed_visible_pool_changes() -> Result<()> {
    use crate::changes::Change;
    for count in [2, 4] {
        let (_root, d, p) = members(count)?;
        let mut first = None;
        for i in 0..count {
            let alias = ((b'A' + i as u8) as char).to_string();
            let dir = d.external(
                &alias,
                Remote {
                    name: "merged".into(),
                    mime_type: FOLDER.into(),
                    parents: vec!["root".into()],
                    ..Default::default()
                },
            )?;
            d.external(
                &alias,
                Remote {
                    name: "file.txt".into(),
                    parents: vec!["root".into()],
                    ..Default::default()
                },
            )?;
            first.get_or_insert(dir);
            p.sync_account(&alias, false)?;
        }
        let batch = p.changes.lock().drain();
        assert_eq!(
            batch
                .iter()
                .filter(|c| c.path == "/merged" && c.action == 1 && c.filter == 2)
                .count(),
            1
        );
        assert_eq!(
            batch
                .iter()
                .filter(|c| c.path.ends_with(".txt") && c.action == 1)
                .count(),
            count
        );
        assert!(batch.iter().all(|c| !source(&c.path)));
        for n in p.list("/")?.iter().filter(|n| !n.dir) {
            assert!(batch.contains(&Change::name(&n.path, false, 1)));
        }
        let mut removed = first.unwrap();
        removed.trashed = true;
        d.external("A", removed)?;
        p.sync_account("A", false)?;
        assert!(p.stat("/merged")?.dir);
        assert!(
            p.changes
                .lock()
                .drain()
                .iter()
                .all(|e| e.action != 2 && !source(&e.path))
        );
        d.external(
            "A",
            Remote {
                name: "rollback".into(),
                parents: vec!["root".into()],
                ..Default::default()
            },
        )?;
        p.db.lock().execute_batch("CREATE TEMP TRIGGER rollback_test BEFORE UPDATE ON accounts WHEN EXISTS(SELECT 1 FROM nodes WHERE key='/rollback') BEGIN SELECT RAISE(ABORT,'fail after projection'); END;")?;
        assert!(p.sync_account("A", false).is_err());
        assert!(p.stat("/rollback").is_err());
        assert!(!p.changes.lock().pending());
        p.db.lock().execute_batch("DROP TRIGGER rollback_test")?;
        p.sync_account("A", false)?;
        assert_eq!(
            p.changes.lock().drain(),
            vec![Change::name("/rollback", false, 1)]
        );
    }
    Ok(())
}

#[test]
fn overflow_degrades_whole_pairs_and_invalidates_parents() -> Result<()> {
    use crate::changes::Change;
    let (_root, _drive, p) = lab(1)?;
    let c = Change::name("/a/one", false, 1);
    for total in [4097, 10000] {
        for _ in 0..4095 {
            p.announce(std::slice::from_ref(&c));
        }
        p.announce_move("/a/one", "/a/two", false);
        for _ in 4097..total {
            p.announce(std::slice::from_ref(&c));
        }
        let notices = p.changes.lock().drain();
        // One single event can still fit after the pair was rejected.
        assert_eq!(notices.len(), (total - 2).min(4096) + 1);
        assert_eq!(notices.last(), Some(&Change::modified("/a", 0x1f)));
        assert!(notices.iter().all(|n| n.action < 4));
    }
    p.notify(&format!("/a/{}", "例/".repeat(2100)));
    let long = p.changes.lock().drain();
    assert_eq!(long.len(), 1);
    assert!(long[0].path.encode_utf16().count() < 2048);
    assert_eq!(p.metrics.snapshot()["notification_overflow"]["calls"], 5905);
    Ok(())
}
