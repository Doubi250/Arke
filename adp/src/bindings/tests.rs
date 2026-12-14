use super::*;
use crate::engine::Engine;
impl Peer for Engine {
    fn call(&self, method: &str, a: &Value) -> Result<Value> {
        crate::bridge::client(&self.home, method, a, |p| {
            self.dispatch(method, p, &std::sync::atomic::AtomicBool::new(false))
        })
    }
}

use crate::lab_tests::lab;
use state::Agent;
fn open<'a>(p: &'a Engine, root: &Path) -> Result<Agent<'a>> {
    Agent::open(p, &p.home, root.join("journal"))
}
fn bind(a: &Agent, local: &Path, mode: &str, name: &str) -> Result<Value> {
    let v = a.invoke(
        "binding.preview",
        &json!({"local":local,"cloud":name,"mode":mode}),
    )?;
    assert_eq!(v["delete"], 0);
    let args = json!({"token":v["token"],"kit":local.with_extension("kit"),"passphrase":"laboratory-only-test"});
    let enabled = a.invoke("binding.apply", &args)?;
    assert_eq!(a.invoke("binding.apply", &args)?, enabled);
    Ok(enabled)
}
fn flush(p: &Engine) -> Result<()> {
    for _ in 0..500 {
        if !p.sync_next()? {
            return Ok(());
        }
    }
    bail!("queue did not drain")
}
fn settle(p: &Engine, a: &Agent, id: &Value) -> Result<Value> {
    for _ in 0..12 {
        flush(p)?;
        a.invoke("binding.watch", &json!({}))?;
        let v = a.invoke("binding.status", id)?;
        if v["phase"] != "queued" {
            return Ok(v);
        }
    }
    bail!(
        "binding did not settle: {}",
        a.invoke("binding.status", id)?
    )
}
fn check_phase(v: &Value, expected: &str) {
    assert_eq!(v["phase"], expected, "{:?}", v["detail"]);
}
fn control(a: &Agent, id: &Value, action: &str) -> Result<Value> {
    let args = json!({"id":id["id"],"action":action,"op":uuid(),"revision":id["revision"],"confirm":id["detail"]["confirm"]});
    let v = a.invoke("binding.control", &args)?;
    assert_eq!(a.invoke("binding.control", &args)?, v);
    Ok(v)
}
#[test]
#[ignore = "requires installed WinFsp and a free W: drive"]
fn windows_mount_reopen_after_binding_replace() -> Result<()> {
    let (_pool, _, p) = crate::lab_tests::members(1)?;
    let root = PathBuf::from(format!("{}:\\", p.config().letter));
    ensure!(!root.exists(), "test letter already in use");
    let mut host = crate::volume::mount(p.clone())?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("synthetic");
    fs::create_dir(&dir)?;
    let local = dir.join("reopen.dat");
    let mounted = root.join("Folder").join("reopen.dat");
    p.create("/Folder", true)?;
    let original = p.create("/Folder/reopen.dat", false)?;
    p.write(&original.id, 0, b"paused-change", false, false)?;
    flush(&p)?;
    assert_eq!(fs::read(&mounted)?, b"paused-change");
    let a = open(&p, temp.path())?;
    let id = bind(&a, &dir, "sync", "/Folder")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert_eq!(fs::read(&mounted)?, b"paused-change");
    // The binding writes through the service, outside the Windows cache.
    // Reopen immediately, before the next filesystem notification tick.
    for bytes in [&b"offline-change"[..], b"short", b"again", b"", b"restored"] {
        fs::write(&local, bytes)?;
        check_phase(&settle(&p, &a, &id)?, "ready");
        assert_eq!(fs::read(&mounted)?, bytes);
        assert_eq!(
            fs::File::open(&mounted)?.metadata()?.len(),
            bytes.len() as u64
        );
    }
    p.pin(&original.id, true)?;
    let large = vec![0x57; BLOCK as usize + 3];
    fs::write(&local, &large)?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert!(p.get(&original.id)?.pinned);
    let reader = fs::File::open(&mounted)?;
    assert!(p.mount.cached.contains(&original.id));
    assert_eq!(fs::read(&mounted)?, large);
    drop(reader);
    fs::write(&local, b"pinned replacement")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert_eq!(fs::read(&mounted)?, b"pinned replacement");
    assert_eq!(fs::metadata(&mounted)?.len(), 18);
    fs::write(&local, &large)?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    let file = p.get(&original.id)?;
    let cloud = temp.path().join("remote-copy");
    fs::write(&cloud, b"remote replacement")?;
    let target = crate::provider::Target {
        alias: file.account.clone(),
        id: file.remote,
        existing: true,
        name: "reopen.dat".into(),
        parent: p.stat("/Folder")?.remote,
        pool: p.config().pool.clone(),
        node: file.id,
        version: file.version,
        ..Default::default()
    };
    assert_eq!(fs::read(&mounted)?, large);
    p.drive.put(&target, Some(&cloud), "", &|_, _| Ok(()))?;
    p.sync_account(&file.account, false)?;
    assert_eq!(p.stat("/Folder/reopen.dat")?.size, 18);
    assert_eq!(fs::metadata(&mounted)?.len(), 18);
    let bytes = fs::read(&mounted)?;
    assert_eq!(bytes.len(), 18);
    assert_eq!(bytes, b"remote replacement");
    control(&a, &id, "detach")?;
    assert_eq!(fs::read(&mounted)?, b"remote replacement");
    host.stop();
    host.unmount();
    drop(host);
    assert!(!p.mount.cached.contains(&original.id));
    Ok(())
}

#[test]
fn preview_metadata_only_replay_and_convergence() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("synthetic");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    let params = json!({"local":dir,"cloud":"/folder"});
    let first = a.invoke("binding.preview", &params)?;
    assert_eq!(first["local"], 0);
    assert!(p.stat("/folder").is_err());
    fs::write(dir.join("note"), b"hello")?;
    assert!(a.invoke("binding.apply", &first).is_err());
    let preview = a.invoke("binding.preview", &params)?;
    assert_eq!(preview["upload"], 5);
    assert_eq!(preview["placement"][0][1], "A");
    let id = bind(&a, &dir, "sync", "/folder")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    let n = p.stat("/folder/note")?;
    assert_eq!(n.account, "A");
    let nested = dir.join("inner");
    fs::create_dir(&nested)?;
    for (path, cloud) in [(nested.as_path(), "/other"), (temp.path(), "/parent")] {
        let preview = a.invoke("binding.preview", &json!({"local":path,"cloud":cloud}));
        assert!(preview.is_err());
    }
    fs::remove_dir(&nested)?;
    for _ in 0..3 {
        check_phase(&settle(&p, &a, &id)?, "ready");
        assert_eq!(p.stat("/folder/note")?.version, n.version);
        assert_eq!(p.summary()?["pending"], 0);
    }
    let pause = control(&a, &id, "pause")?;
    assert_eq!(pause["paused"], true);
    fs::write(dir.join("note"), b"after pause")?;
    check_phase(&settle(&p, &a, &id)?, "paused");
    let resume = control(&a, &pause, "resume")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert_eq!(p.stat("/folder/note")?.size, 11);
    control(&a, &resume, "detach")?;
    assert!(dir.join("note").is_file());
    assert_eq!(p.stat("/folder/note")?.size, 11);
    assert!(a.active()?.is_empty());
    Ok(())
}
#[test]
fn background_pause_is_distinct_from_disconnect_and_folder_pause() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let mut agent = open(&p, temp.path())?;
    let mut ids = Vec::new();
    for mode in ["sync", "hana"] {
        let path = temp.path().join(mode);
        fs::create_dir(&path)?;
        fs::write(path.join("data"), b"start")?;
        let b = bind(&agent, &path, mode, &format!("/{mode}"))?;
        check_phase(&settle(&p, &agent, &b)?, "ready");
        ids.push(b);
    }
    let before = p.stat("/sync/data")?.version;
    agent.status["transfer_policy"]["paused"] = json!(true);
    for mode in ["sync", "hana"] {
        fs::write(temp.path().join(mode).join("data"), b"local changes")?;
    }
    for v in agent.cycle()?["items"].as_array().unwrap() {
        check_phase(v, "background_paused");
        assert_eq!(v["paused"], false);
    }
    agent.status["online"] = json!(false);
    for v in agent.cycle()?["items"].as_array().unwrap() {
        check_phase(v, "offline");
    }
    assert_eq!(p.stat("/sync/data")?.version, before);
    assert_eq!(p.summary()?["pending"], 0);
    agent.status["online"] = json!(true);
    agent.status["transfer_policy"]["paused"] = json!(false);
    for b in &ids {
        check_phase(&settle(&p, &agent, b)?, "ready");
    }
    let current = p.stat("/sync/data")?;
    assert_eq!(current.size, 13);
    assert_ne!(current.version, before);
    for b in &ids {
        check_phase(&settle(&p, &agent, b)?, "ready");
    }
    assert_eq!(p.stat("/sync/data")?.version, current.version);
    assert_eq!(
        agent.versions(&agent.one(&ids[1])?)?["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    Ok(())
}
#[test]
fn external_rename_conflict_history_and_deletions() -> Result<()> {
    let (_pool, _, p) = lab(4)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("unicode-文档");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    fs::write(dir.join("a.txt"), b"local")?;
    p.create("/two", true)?;
    let n = p.create("/two/a.txt", false)?;
    p.write(&n.id, 0, b"right", false, false)?;
    flush(&p)?;
    let id = bind(&a, &dir, "sync", "/two")?;
    let conflict = settle(&p, &a, &id)?;
    check_phase(&conflict, "conflict");
    control(&a, &conflict, "keep_both")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert_eq!(fs::read(dir.join("a.txt"))?, b"right");
    assert_eq!(fs::read(dir.join("a (2).txt"))?, b"local");
    p.rename(&n.id, "/two/renamed", false)?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert!(!dir.join("a.txt").exists());
    assert_eq!(fs::read(dir.join("renamed"))?, b"right");
    p.write(&n.id, 0, b"cloud", false, false)?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert_eq!(fs::read(dir.join("renamed"))?, b"cloud");
    let b = a.one(&id)?;
    assert_eq!(local::history(&b)?.read_dir()?.count(), 1);
    fs::remove_file(dir.join("renamed"))?;
    fs::remove_file(dir.join("a (2).txt"))?;
    let bulk = settle(&p, &a, &id)?;
    check_phase(&bulk, "deletions");
    assert!(p.stat("/two/renamed").is_ok());
    control(&a, &bulk, "approve")?;
    check_phase(&settle(&p, &a, &id)?, "ready");
    assert!(p.stat("/two/renamed").is_err());
    Ok(())
}
#[test]
fn hana_whole_tree_incremental_and_kit_recovery() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join(".hanako-cn");
    fs::create_dir_all(dir.join("助手/空"))?;
    fs::write(dir.join("助手/image.png"), [123; 2048])?;
    fs::write(dir.join(".sample"), b"fictional-secret")?;
    let db = rusqlite::Connection::open(dir.join("data.sqlite"))?;
    db.execute_batch("CREATE TABLE chat(value TEXT);INSERT INTO chat VALUES('synthetic');")?;
    drop(db);
    let a = open(&p, temp.path())?;
    let id = bind(&a, &dir, "hana", "/versions")?;
    fs::write(dir.with_extension("running"), [])?;
    check_phase(&settle(&p, &a, &id)?, "waiting_app");
    fs::remove_file(dir.with_extension("running"))?;
    let v1 = settle(&p, &a, &id)?;
    check_phase(&v1, "ready");
    assert_eq!(v1["detail"]["versions"], 1);
    fs::write(dir.with_extension("running"), [])?;
    let waiting = settle(&p, &a, &id)?;
    check_phase(&waiting, "waiting_app");
    assert_eq!(waiting["detail"]["versions"], 1);
    assert_eq!(waiting["detail"]["bytes"], v1["detail"]["bytes"]);
    assert_eq!(waiting["last_success"], v1["last_success"]);
    fs::remove_file(dir.with_extension("running"))?;
    let tree1 = catalog(&*p, &a.one(&id)?.remote())?;
    assert!(tree1.items.keys().all(|k| package::object_id(k).is_ok()));
    for _ in 0..2 {
        check_phase(&settle(&p, &a, &id)?, "ready");
    }
    assert_eq!(tree1.items, catalog(&*p, &a.one(&id)?.remote())?.items);
    fs::write(dir.join(".sample"), b"new")?;
    let v2 = settle(&p, &a, &id)?;
    check_phase(&v2, "ready");
    assert_eq!(v2["detail"]["versions"], 2);
    let another = tempfile::tempdir()?;
    let fresh = open(&p, another.path())?;
    let mut import = json!({"cloud":"/versions","kit":dir.with_extension("kit"),"passphrase":"deliberately-wrong"});
    assert!(fresh.invoke("binding.recover", &import).is_err());
    import["passphrase"] = json!("laboratory-only-test");
    let recovered = fresh.invoke("binding.recover", &import)?;
    assert_eq!(recovered["binding"]["id"], id["id"]);
    for (name, expected, v) in [("before", "fictional-secret", &v1), ("after", "new", &v2)] {
        let target = another.path().join(name);
        let plan = fresh.invoke(
            "binding.restorePreview",
            &json!({"id":id["id"],"version":v["detail"]["version"],"target":target}),
        )?;
        let report = fresh.invoke("binding.restore", &plan)?;
        assert_eq!(report["databases"], 1);
        assert_eq!(fs::read(target.join(".sample"))?, expected.as_bytes());
        assert_eq!(fs::read(target.join("助手/image.png"))?, [123; 2048]);
        assert!(target.join("助手/空").is_dir());
    }
    Ok(())
}

#[test]
#[ignore = "dedicated WinFsp test letter required"]
fn mapping_pin_remount_wrong_volume_and_restore() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("ordinary");
    fs::create_dir(&dir)?;
    fs::write(dir.join("note.txt"), b"mapped")?;
    let drive = PathBuf::from(format!("{}:\\", p.config().letter));
    ensure!(!drive.try_exists()?, "test drive in use");
    p.attach(true)?;
    ensure!(p.mounted(), "{}", p.mount_error());
    let a = open(&p, temp.path())?;
    let id = bind(&a, &dir, "mapping", "/test-mapping")?;
    let v = settle(&p, &a, &id)?;
    check_phase(&v, "mapped");
    assert!(p.stat("/test-mapping/note.txt")?.pinned);
    assert_eq!(fs::read(dir.join("note.txt"))?, b"mapped");
    assert!(p.mount_control("mount.stop", &json!({})).is_err());
    let args = json!({"mappings":[id["id"]]});
    let preview = p.mount_control(
        "settings.preview",
        &json!({"patch":{"mount_type":"network"}}),
    )?;
    assert_eq!(preview["mappings"], args["mappings"]);
    assert!(
        p.mount_control(
            "settings.apply",
            &json!({"patch":{"mount_type":"network"},"mappings":args["mappings"]})
        )
        .is_err()
    );
    p.mount_control("mount.stop", &args)?;
    assert!(fs::read(dir.join("note.txt")).is_err());
    {
        let (_other, _, q) = lab(2)?;
        q.attach(true)?;
        ensure!(q.mounted(), "{}", q.mount_error());
        fs::create_dir(drive.join("test-mapping"))?;
        assert!(fs::write(dir.join("wrong"), b"not this volume").is_err());
        check_phase(&settle(&p, &a, &id)?, "blocked");
        assert!(!drive.join("test-mapping/wrong").exists());
        q.shutdown_volume();
    }
    p.mount_control("mount.start", &json!({}))?;
    check_phase(&settle(&p, &a, &id)?, "mapped");
    fs::write(dir.join("new.txt"), b"saved")?;
    flush(&p)?;
    assert_eq!(fs::read(drive.join("test-mapping/new.txt"))?, b"saved");
    let err = a
        .restore_on_volume(&mut a.one(&id)?, |_| Ok(0))
        .unwrap_err();
    assert!(err.to_string().contains("not enough local space"));
    assert_eq!(fs::read(dir.join("new.txt"))?, b"saved");
    assert!(a.one(&id)?.mapped.is_some());
    let previous = p.config().letter;
    let other_letter = ('T'..='Z')
        .rev()
        .find(|ch| {
            *ch != previous && matches!(Path::new(&format!("{}:\\", ch)).try_exists(), Ok(false))
        })
        .context("need a second free drive letter")?;
    let patch = json!({"letter":other_letter});
    let preview = p.mount_control("settings.preview", &json!({"patch":patch}))?;
    assert_eq!(preview["mappings"], args["mappings"]);
    assert!(
        p.mount_control("settings.apply", &json!({"patch":patch}))
            .is_err()
    );
    p.mount_control(
        "settings.apply",
        &json!({"patch":patch,"mappings":args["mappings"]}),
    )?;
    assert!(!drive.try_exists()?);
    let a = open(&p, temp.path())?;
    check_phase(&settle(&p, &a, &id)?, "mapped");
    assert_eq!(fs::read(dir.join("note.txt"))?, b"mapped");
    fs::write(dir.join("remounted.txt"), b"remounted")?;
    flush(&p)?;
    let moved = PathBuf::from(format!("{other_letter}:\\"));
    assert_eq!(
        fs::read(moved.join("test-mapping/remounted.txt"))?,
        b"remounted"
    );
    control(&a, &id, "detach")?;
    assert_eq!(fs::read(dir.join("remounted.txt"))?, b"remounted");
    p.shutdown_volume();
    local::plain(&dir)?;
    assert_eq!(fs::read(dir.join("new.txt"))?, b"saved");
    assert_eq!(fs::read(dir.join("note.txt"))?, b"mapped");
    assert!(!drive.try_exists()?);
    Ok(())
}

#[test]
fn replays_missing_receipt_then_saves_latest_once() -> Result<()> {
    struct Lost<'a>(&'a Engine, std::cell::Cell<bool>);
    impl Peer for Lost<'_> {
        fn call(&self, method: &str, a: &Value) -> Result<Value> {
            let v = self.0.call(method, a)?;
            if method == "binding.put" && !self.1.replace(true) {
                bail!("injected lost response");
            }
            Ok(v)
        }
    }
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("changes");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    let b = bind(&a, &dir, "sync", "/changes")?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    let dest = dir.join("note.txt");
    fs::write(&dest, b"first")?;
    let peer = Lost(&p, std::cell::Cell::new(false));
    let disconnected = Agent::open(&peer, &p.home, a.dir.clone())?;
    let interrupted = disconnected.cycle()?;
    check_phase(&interrupted["items"][0], "blocked");
    drop(disconnected);
    let pending = p.stat("/changes/note.txt")?;
    for i in 0..100 {
        fs::write(dir.join("save.tmp"), format!("save-{i}"))?;
        fs::rename(dir.join("save.tmp"), &dest)?;
    }
    let a = open(&p, temp.path())?;
    let list = p.call("transfer.page", &json!({"binding_id":b["id"]}))?;
    assert_eq!(list["matched"], 1);
    assert_eq!(
        p.call("transfer.summary", &json!({}))?["bindings"][0]["id"],
        b["id"]
    );
    check_phase(&settle(&p, &a, &b)?, "ready");
    let final_file = p.stat("/changes/note.txt")?;
    assert_eq!(final_file.id, pending.id);
    assert_eq!(fs::read_to_string(&dest)?, "save-99");
    let remote = catalog(&*p, &a.one(&b)?.remote())?;
    assert_eq!(remote.items.len(), 1);
    assert_eq!(remote.items["note.txt"].digest, hash_file(&dest)?);
    assert_eq!(
        a.db.query_row("SELECT count(*) FROM jobs", [], |r| r.get::<_, i64>(0))?,
        0
    );
    let another = open(&p, temp.path())?;
    check_phase(&settle(&p, &another, &b)?, "ready");
    assert_eq!(final_file.version, p.stat("/changes/note.txt")?.version);
    Ok(())
}
#[test]
fn fixed_roots_rename_case_rebind_and_account_controls() -> Result<()> {
    let (_pool, _, p) = lab(4)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("local");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    fs::write(dir.join("initial.txt"), b"first")?;
    let mut account = crate::db::account(&p.db.lock(), "A")?;
    account.reserve_percent = Some(100);
    crate::db::put_account(&p.db.lock(), &account)?;
    let preview = a.preview(&json!({"local":dir,"cloud":"/test"}))?;
    assert_eq!(preview["placement"][0][1], "D");
    let b = a.invoke("binding.apply", &preview)?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    let v = p.stat("/test/initial.txt")?;
    assert_eq!(v.account, "D");
    assert!(
        a.preview(&json!({"local":dir,"cloud":"/elsewhere"}))
            .is_err()
    );
    assert!(
        a.preview(&json!({"local":temp.path(),"cloud":"/@Accounts/X"}))
            .is_err()
    );
    fs::create_dir(dir.join("nested"))?;
    fs::rename(dir.join("initial.txt"), dir.join("nested/Initial.txt"))?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    let after = p.stat("/test/nested/Initial.txt")?;
    assert_eq!(v.id, after.id);
    p.rename(&v.id, "/test/nested/INITIAL.txt", false)?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    assert_eq!(
        fs::read_dir(dir.join("nested"))?
            .next()
            .unwrap()?
            .file_name(),
        "INITIAL.txt"
    );
    let new = temp.path().join("next");
    fs::rename(&dir, &new)?;
    check_phase(&settle(&p, &a, &b)?, "blocked");
    fs::create_dir(&dir)?;
    check_phase(&settle(&p, &a, &b)?, "blocked");
    assert_eq!(p.stat("/test/nested/Initial.txt")?.id, v.id);
    let moved = a.invoke(
        "binding.rebind",
        &json!({"id":b["id"],"revision":1,"local":new,"op":uuid()}),
    )?;
    assert_eq!(moved["id"], b["id"]);
    check_phase(&settle(&p, &a, &b)?, "ready");
    account.policy = "paused".into();
    crate::db::put_account(&p.db.lock(), &account)?;
    fs::remove_file(new.join("nested/INITIAL.txt"))?;
    check_phase(&settle(&p, &a, &b)?, "missing_member");
    assert_eq!(p.stat("/test/nested/Initial.txt")?.id, v.id);
    Ok(())
}
#[test]
fn coalesced_wakes_and_overflow_errors_reconcile_the_complete_folder() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("documents");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    let b = bind(&a, &dir, "sync", "/overflow")?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    let (wake, events) = std::sync::mpsc::sync_channel(1);
    let signal = watch::on_change(wake);
    fs::write(dir.join("not-reported.txt"), b"no hint")?;
    signal(Err(notify::Error::generic("buffer overflow")));
    for _ in 0..1025 {
        signal(Ok(notify::Event::default()));
    }
    fs::write(dir.join("latest.txt"), b"last")?;
    events.try_recv()?;
    assert!(events.try_recv().is_err());
    check_phase(&settle(&p, &a, &b)?, "ready");
    let original = p.stat("/overflow/not-reported.txt")?;
    assert_eq!(original.size, 7);
    assert_eq!(p.stat("/overflow/latest.txt")?.size, 4);
    fs::rename(&dir, temp.path().join("removed"))?;
    signal(Err(notify::Error::generic("root unavailable")));
    events.try_recv()?;
    check_phase(&settle(&p, &a, &b)?, "blocked");
    assert_eq!(
        p.stat("/overflow/not-reported.txt")?.version,
        original.version
    );
    Ok(())
}

#[test]
fn guarded_delivery_and_dual_edit_no_silent_loss() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("ordinary");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    let path = dir.join("doc.txt");
    fs::write(&path, b"initial")?;
    let b = bind(&a, &dir, "sync", "/protected")?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    let n = p.stat("/protected/doc.txt")?;
    let backup = temp.path().join("outside");
    let malicious = json!({"pool":p.config().pool,"id":b["id"],"revision":1,"source":path,"relative":"../outside","to":backup});
    for m in ["binding.put", "binding.fetch"] {
        assert!(
            p.dispatch(m, &malicious, &std::sync::atomic::AtomicBool::new(false))
                .is_err()
        );
    }
    assert!(!backup.exists());
    p.write(&n.id, 0, b"changed", false, false)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)?;
    check_phase(&settle(&p, &a, &b)?, "blocked");
    drop(lock);
    assert_eq!(fs::read(&path)?, b"initial");
    fs::write(&path, b"mine")?;
    let c = settle(&p, &a, &b)?;
    check_phase(&c, "conflict");
    control(&a, &c, "keep_both")?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    assert_eq!(fs::read(&path)?, b"changed");
    assert_eq!(fs::read(dir.join("doc (2).txt"))?, b"mine");
    fs::write(&path, b"only-local")?;
    p.delete(&n.id)?;
    let c = settle(&p, &a, &b)?;
    check_phase(&c, "conflict");
    control(&a, &c, "keep_both")?;
    check_phase(&settle(&p, &a, &b)?, "ready");
    assert_eq!(fs::read(&path)?, b"only-local");
    Ok(())
}

#[test]
#[ignore = "25,000 synthetic files and full authenticated restore; dedicated disk"]
fn hana_scale_benchmark() -> Result<()> {
    use std::time::Instant;
    let (_pool, drive, p) = lab(2)?;
    // Match cached and live quota. A >=64 MiB upload requests fresh quota,
    // and the generic lab otherwise changes just that member to 5 TiB.
    drive.set_limit("A", 10 * GIB)?;
    drive.set_limit("B", 11 * GIB)?;
    std::sync::Arc::make_mut(&mut p.cfg.write()).placement = "balanced".into();
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("synthetic-cn");
    fs::create_dir(&dir)?;
    for group in 0..100 {
        let folder = dir.join(format!("data{group:03}"));
        fs::create_dir(&folder)?;
        for id in 0..250 {
            let mut data = vec![id as u8; 1024];
            data[..4].copy_from_slice(&(group as u32).to_le_bytes());
            fs::write(folder.join(format!("item{id:03}.json")), &data)?;
        }
    }
    let big = dir.join("attachment.bin");
    fs::File::create_new(&big)?.set_len(64 * MIB)?;
    let a = open(&p, temp.path())?;
    let start = Instant::now();
    let b = bind(&a, &dir, "hana", "/versions")?;
    let preview = start.elapsed().as_millis();
    eprintln!("HANA previews complete in {preview} ms");
    flush(&p)?;
    let begun = Instant::now();
    let initial = a.cycle()?;
    check_phase(&initial["items"][0], "queued");
    let encrypt = begun.elapsed().as_millis();
    let spool = a.dir.join("versions").join(b["id"].as_str().unwrap());
    let space = || -> Result<u64> {
        let mut len = 0;
        for f in fs::read_dir(&spool)? {
            len += f?.metadata()?.len();
        }
        Ok(len)
    };
    let initial_peak = space()?;
    let v1 = settle(&p, &a, &b)?;
    check_phase(&v1, "ready");
    let full_ms = begun.elapsed().as_millis();
    eprintln!("HANA first confirmed in {full_ms} ms");
    let before = catalog(&*p, &a.one(&b)?.remote())?.items;
    let bytes = before.values().map(|v| v.bytes).sum::<u64>();
    let members = before
        .values()
        .map(|v| &v.account)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    assert_eq!(members, 2);
    let mut idle = vec![];
    for _ in 0..3 {
        let start = Instant::now();
        let now = settle(&p, &a, &b)?;
        check_phase(&now, "ready");
        idle.push(start.elapsed().as_millis());
        assert_eq!(now["detail"]["versions"], 1);
        assert_eq!(before, catalog(&*p, &a.one(&b)?.remote())?.items);
    }
    let mut changes = vec![];
    let mut times = vec![];
    let mut prior = before;
    for i in 1..=10 {
        let start = Instant::now();
        fs::write(dir.join("data042/item042.json"), format!("item-value-{i}"))?;
        let state = settle(&p, &a, &b)?;
        check_phase(&state, "ready");
        times.push(start.elapsed().as_millis());
        let next = catalog(&*p, &a.one(&b)?.remote())?.items;
        assert_eq!(next.len(), prior.len() + 2);
        assert!(prior.iter().all(|(n, obj)| next[n] == *obj));
        let extra = next
            .iter()
            .filter(|(n, _)| !prior.contains_key(*n))
            .map(|(_, e)| e.bytes)
            .sum::<u64>();
        assert!(extra < 16 * MIB);
        changes.push(extra);
        prior = next;
    }
    eprintln!("HANA deltas {times:?}");
    let history = a.invoke("binding.versions", &b)?;
    let versions = history["items"].as_array().unwrap();
    assert_eq!(versions.len(), 11);
    assert!(versions.iter().all(|v| v["ready"] == true));
    let root = temp.path().join("verified-copy");
    let start = Instant::now();
    let ticket = a.invoke(
        "binding.restorePreview",
        &json!({"id":b["id"],"version":versions[0]["id"],"target":root}),
    )?;
    let restored = a
        .invoke("binding.restore", &ticket)
        .context("restoring the 25,000-file fixture")?;
    assert_eq!(restored["files"], 25101);
    let restored_ms = start.elapsed().as_millis();
    assert_eq!(hash_file(&big)?, hash_file(&root.join("attachment.bin"))?);
    assert_eq!(
        fs::read(root.join("data042/item042.json"))?,
        b"item-value-10"
    );
    let result = json!({"seed":42,"files":25001,"directory_count":100,"members":members,
        "group_bytes":package::GROUP,"source":64*MIB+25_600_000,"preview_and_key_ms":preview,
        "pack_and_deliver_ms":encrypt,"first_ms":full_ms,"first_bytes":bytes,"initial_local_sealed_bytes":initial_peak,
        "idle_ms":idle,"idle_uploads":0,"incremental_bytes":changes,"incremental_ms":times,
        "history":versions.len(),"retained_bytes":space()?,"restore_ms":restored_ms,"verified":true});
    println!("HANA_BENCH {result}");
    Ok(())
}

#[test]
fn protected_archive_offline_wal_tamper_and_retained_history() -> Result<()> {
    let (_pool, drive, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("cn");
    fs::create_dir(&dir)?;
    let source = temp.path().join("wal-fixture");
    let db = rusqlite::Connection::open(&source)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE notes(v); INSERT INTO notes VALUES(42)",
    )?;
    fs::copy(&source, dir.join("messages.db"))?;
    fs::copy(
        temp.path().join("wal-fixture-wal"),
        dir.join("messages.db-wal"),
    )?;
    drop(db);
    let secret = "synthetic-token-NOT-A-REAL-KEY";
    fs::write(dir.join("fixture-only-marker.txt"), secret)?;
    let a = open(&p, temp.path())?;
    let id = bind(&a, &dir, "hana", "/archive")?;
    flush(&p)?;
    let mut offline = open(&p, temp.path())?;
    offline.status["online"] = json!(false);
    check_phase(&offline.cycle()?["items"][0], "offline");
    let b = offline.one(&id)?;
    assert!(catalog(&*p, &b.remote())?.items.is_empty());
    let versions = offline.invoke("binding.versions", &id)?;
    assert_eq!(versions["items"][0]["ready"], false);
    let saved = offline.invoke("binding.backup", &json!({}))?;
    let vault = Path::new(argument(&saved, "path")?)
        .join("versions")
        .join(&b.id);
    assert!(!vault.join("key.dpapi").exists());
    assert!(saved["encrypted_files"].as_u64().unwrap() >= 2);
    drop(offline);
    check_phase(&settle(&p, &a, &id)?, "ready");
    let meta = catalog(&*p, &b.remote())?;
    use crate::provider::Drive;
    for (key, entry) in &meta.items {
        let bytes = drive.range(&entry.account, &entry.remote, 0, entry.bytes)?;
        assert!(bytes.starts_with(b"age-encryption.org/v1\n"));
        assert!(memchr::memmem::find(&bytes, secret.as_bytes()).is_none());
        assert!(memchr::memmem::find(&bytes, b"fixture-only-marker").is_none());
        let path = child("/archive", key);
        let n = p.stat(&path)?;
        assert!(p.write(&n.id, 0, b"overwrite", false, false).is_err());
        assert!(p.delete(&n.id).is_err());
        assert!(p.rename(&n.id, "/new", false).is_err());
    }
    assert!(p.create("/archive/external", false).is_err());
    let topology = temp.path().join("topology.json");
    p.export_map(&topology)?;
    let exported = fs::read_to_string(&topology)?;
    assert!(
        !exported.contains(secret)
            && !exported.contains("passphrase")
            && !exported.contains("key.dpapi")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&exported)?["applications"][0]["mode"],
        "hana"
    );
    let target = temp.path().join("restore");
    let request = json!({"id":b.id,"target":target,"version":versions["items"][0]["id"]});
    let plan = a.invoke("binding.restorePreview", &request)?;
    a.invoke("binding.restore", &plan)?;
    let copy = rusqlite::Connection::open(target.join("messages.db"))?;
    assert_eq!(
        copy.query_row("SELECT v FROM notes", [], |r| r.get::<_, i64>(0))?,
        42
    );
    drop(copy);
    assert!(a.invoke("binding.restorePreview", &request).is_err());
    let marker = meta
        .items
        .keys()
        .find(|n| n.ends_with(".commit.age"))
        .unwrap();
    let path = a.dir.join("versions").join(&b.id).join(marker);
    let keys = crypto::Keys::load(&path.with_file_name("key.dpapi"), &b)?;
    let mut m: package::Manifest = keys.verify(&path)?;
    assert!(m.validate(&keys, &uuid()).is_err());
    let malicious = m.files["fixture-only-marker.txt"].clone();
    m.files.insert("../outside".into(), malicious);
    assert!(m.validate(&keys, &m.id).is_err());
    let mut bytes = fs::read(&path)?;
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    fs::write(&path, &bytes)?;
    assert!(keys.verify::<package::Manifest>(&path).is_err());
    let unsafe_target = temp.path().join("malicious");
    assert!(
        a.invoke(
            "binding.restorePreview",
            &json!({"id":b.id,"target":unsafe_target,"version":m.id})
        )
        .is_err()
    );
    assert!(!unsafe_target.exists());
    assert_eq!(
        fs::read_to_string(dir.join("fixture-only-marker.txt"))?,
        secret
    );
    Ok(())
}
#[test]
fn hostile_names_wrong_pool_secret_plaintext_and_post_commit_replay() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("cn");
    fs::create_dir(&dir)?;
    let a = open(&p, temp.path())?;
    let path = dir.join("hidden.sample");
    fs::write(&path, b"fixture")?;
    let id = bind(&a, &dir, "hana", "/archive")?;
    flush(&p)?;
    let b = a.one(&id)?;
    let data = local::inspect(&path, true)?;
    let name = format!("{}.age", uuid());
    assert!(tasks::send(&*p, &b, &name, &path, &data, None, &uuid()).is_err());
    assert!(catalog(&*p, &b.remote())?.items.is_empty());
    for name in [
        "../x",
        "x/../../y",
        "NUL.txt",
        "D:/other",
        "/absolute",
        "bad\\nested",
        "file:stream",
        "./file",
        "..",
        "folder/",
    ] {
        assert!(relative(name).is_err(), "{name}");
    }
    let mut wrong = b.remote();
    wrong["pool"] = json!(uuid());
    assert!(catalog(&*p, &wrong).is_err());
    let version = settle(&p, &a, &id)?;
    check_phase(&version, "ready");
    fs::write(&path, b"new value")?;
    check_phase(&a.cycle()?["items"][0], "queued");
    let during = a.invoke("binding.versions", &id)?;
    assert_eq!(during["items"][0]["phase"], "staged");
    flush(&p)?;
    check_phase(&a.cycle()?["items"][0], "queued");
    flush(&p)?;
    let before = catalog(&*p, &b.remote())?;
    let restarted = open(&p, temp.path())?;
    check_phase(&settle(&p, &restarted, &id)?, "ready");
    assert_eq!(before.items, catalog(&*p, &b.remote())?.items);
    let commits = before
        .items
        .keys()
        .filter(|k| k.ends_with(".commit.age"))
        .count();
    assert_eq!(commits, 2);
    let selected = before.items.values().next().unwrap();
    let mut account = crate::db::account(&p.db.lock(), &selected.account)?;
    account.status = "auth".into();
    crate::db::put_account(&p.db.lock(), &account)?;
    check_phase(&settle(&p, &a, &id)?, "missing_member");
    assert!(
        a.versions(&b)?["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ready"] == false)
    );
    assert_eq!(fs::read_to_string(&path)?, "new value");
    Ok(())
}

#[test]
fn disconnected_devices_keep_both_histories_and_explicit_choice() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let local = tempfile::tempdir()?;
    let peer = tempfile::tempdir()?;
    let first = local.path().join("cn");
    let second = peer.path().join("other-cn");
    fs::create_dir(&first)?;
    fs::write(first.join("record"), b"base")?;
    let a = open(&p, local.path())?;
    let id = bind(&a, &first, "hana", "/history")?;
    let parent = settle(&p, &a, &id)?;
    check_phase(&parent, "ready");
    let other = open(&p, peer.path())?;
    let receipt=other.invoke("binding.recover",&json!({"cloud":"/history","kit":first.with_extension("kit"),"passphrase":"laboratory-only-test"}))?;
    let preview = other.invoke(
        "binding.restorePreview",
        &json!({"id":id["id"],"target":second,"version":parent["detail"]["version"]}),
    )?;
    other.invoke("binding.restore", &preview)?;
    // Model the same previously verified base with independent endpoint
    // journals. Do not share a local SQLite database between the two writers.
    let mut fork = other.one(&receipt["binding"])?;
    fork.local = second.clone();
    fork.identity = local::inspect(&second, false)?.id;
    fork.recovery_only = false;
    fork.paused = false;
    other.save(&fork)?;
    fs::write(first.join("record"), b"desktop")?;
    fs::write(second.join("record"), b"other")?;
    let left = settle(&p, &a, &id)?;
    check_phase(&left, "ready");
    let right = settle(&p, &other, &id)?;
    check_phase(&right, "branches");
    let branched = settle(&p, &a, &id)?;
    check_phase(&branched, "branches");
    assert_eq!(branched["detail"]["heads"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read(first.join("record"))?, b"desktop");
    let mut chosen = PathBuf::new();
    for (alias, version) in [("desktop", &left), ("other", &right)] {
        let target = local.path().join(alias);
        let preview = a.invoke(
            "binding.restorePreview",
            &json!({"id":id["id"],"target":target,"version":version["detail"]["version"]}),
        )?;
        a.invoke("binding.restore", &preview)?;
        assert_eq!(fs::read_to_string(target.join("record"))?, alias);
        chosen = target;
    }
    a.invoke(
        "binding.rebind",
        &json!({"id":id["id"],"revision":id["revision"],"op":uuid(),
        "local":chosen,"version":right["detail"]["version"]}),
    )?;
    let resolved = settle(&p, &a, &id)?;
    check_phase(&resolved, "ready");
    assert_eq!(resolved["detail"]["versions"], 4);
    assert_eq!(fs::read(first.join("record"))?, b"desktop");
    assert_eq!(fs::read(chosen.join("record"))?, b"other");
    Ok(())
}

thread_local! {
    static INTERRUPT:std::cell::Cell<Option<&'static str>>=const{std::cell::Cell::new(None)};
}
pub(super) fn interrupt_chunk(b: &Binding, name: &str) -> Result<()> {
    match INTERRUPT.take() {
        Some("restart") => fs::write(b.local.with_extension("running"), [])?,
        Some("truncate") => fs::OpenOptions::new()
            .write(true)
            .open(local::file(b, name)?)?
            .set_len(13)?,
        None => {}
        _ => unreachable!(),
    }
    Ok(())
}

#[test]
fn restart_or_truncate_while_packing_never_replaces_a_verified_version() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let owner = tempfile::tempdir()?;
    let dir = owner.path().join(".hanako-cn");
    fs::create_dir(&dir)?;
    let source = dir.join("notes.bin");
    fs::write(&source, b"initial")?;
    let a = open(&p, owner.path())?;
    let b = bind(&a, &dir, "hana", "/Hana-CN")?;
    let first = settle(&p, &a, &b)?;
    check_phase(&first, "ready");
    let remote = a.one(&b)?.remote();
    let count = catalog(&*p, &remote)?.items.len();
    let id = &first["detail"]["version"];
    let last = first["last_success"].as_i64().unwrap();
    for failure in ["restart", "truncate"] {
        fs::write(&source, vec![42; 192 * 1024])?;
        INTERRUPT.set(Some(failure));
        let stopped = settle(&p, &a, &b)?;
        assert_eq!(INTERRUPT.get(), None);
        check_phase(&stopped, "blocked");
        assert!(
            stopped["detail"]["reason"]
                .as_str()
                .unwrap()
                .contains("application changed")
        );
        assert_eq!(stopped["last_success"], last);
        if failure == "restart" {
            check_phase(&settle(&p, &a, &b)?, "waiting_app");
            fs::remove_file(dir.with_extension("running"))?;
        } else {
            assert_eq!(fs::metadata(&source)?.len(), 13);
        }
        assert_eq!(catalog(&*p, &remote)?.items.len(), count);
        let versions = a.invoke("binding.versions", &b)?;
        assert_eq!(versions["items"].as_array().unwrap().len(), 1);
        assert_eq!(&versions["items"][0]["id"], id);
        assert_eq!(versions["items"][0]["ready"], true);
    }
    let target = owner.path().join("prior");
    let preview = a.invoke(
        "binding.restorePreview",
        &json!({"id":b["id"],"version":id,"target":target}),
    )?;
    a.invoke("binding.restore", &preview)?;
    assert_eq!(fs::read(target.join("notes.bin"))?, b"initial");
    fs::write(source, b"final")?;
    let done = settle(&p, &a, &b)?;
    check_phase(&done, "ready");
    assert_eq!(done["detail"]["versions"], 2);
    Ok(())
}

#[test]
fn ordinary_and_mapped_folders_cannot_ingest_nested_profiles() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("folder");
    let a = open(&p, temp.path())?;
    for profile in [".HANAKO-CN", ".hanako"] {
        let nested = source.join(profile);
        fs::create_dir_all(nested.join("sessions"))?;
        fs::write(nested.join("sessions/data.txt"), b"synthetic")?;
        for mode in ["sync", "mapping"] {
            for path in [&source, &nested, &nested.join("sessions")] {
                let preview = a.invoke(
                    "binding.preview",
                    &json!({"local":path,"cloud":"/ordinary","mode":mode}),
                );
                assert!(
                    preview.is_err(),
                    "{mode} should reject a profile in the selected tree"
                );
            }
        }
        fs::remove_file(nested.join("sessions/data.txt"))?;
        fs::remove_dir(nested.join("sessions"))?;
        fs::remove_dir(nested)?;
    }
    assert_eq!(p.summary()?["pending"], 0);
    assert!(p.stat("/ordinary").is_err());
    Ok(())
}

#[test]
fn older_agent_never_downgrades_a_new_journal() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let a = open(&p, temp.path())?;
    a.db.pragma_update(None, "user_version", 2)?;
    drop(a);
    assert!(open(&p, temp.path()).is_err());
    let db = rusqlite::Connection::open(temp.path().join("journal/state.sqlite3"))?;
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
#[ignore = "reads only the currently installed CN locator and registered version, requires ADP_EXPECT_HANA"]
fn cn_locator_selects_only_active_home() -> Result<()> {
    let expected = PathBuf::from(std::env::var_os("ADP_EXPECT_HANA").context("ADP_EXPECT_HANA")?);
    let config = Config::default();
    let mut sample = Binding {
        mode: Mode::Hana,
        local: expected.clone(),
        ..Default::default()
    };
    let version = hana::check_selection(&sample, &config)?;
    ensure!(!version.is_empty(), "missing application version");
    let fallback =
        PathBuf::from(std::env::var_os("USERPROFILE").context("USERPROFILE")?).join(".hanako-cn");
    let mut others = 0;
    for other in [expected.with_file_name(".hanako"), fallback] {
        if other != expected {
            sample.local = other;
            assert!(hana::check_selection(&sample, &config).is_err());
            others += 1;
        }
    }
    println!(
        "CN {version} matched the requested location. Rejected {others} alternate locations. No file enumeration of profiles."
    );
    Ok(())
}

#[test]
fn long_unicode_backup_paths_survive_sealing_restoring_and_replacement() -> Result<()> {
    let (_pool, _, p) = lab(2)?;
    let temp = tempfile::tempdir()?;
    let name = "测".repeat(85);
    let journal = temp.path().join(&name).join("根".repeat(44));
    fs::create_dir_all(&journal)?;
    let a = open(&p, &journal)?;
    let dir = temp.path().join("test-cn");
    let suffix = PathBuf::from(&name).join(&name).join(format!("{name}.txt"));
    let sample = dir.join(&suffix);
    fs::create_dir_all(sample.parent().unwrap())?;
    fs::write(&sample, b"long directory test")?;
    let keydir = temp.path().join(&name).join(&name).join(&name);
    fs::create_dir_all(&keydir)?;
    let kit = keydir.join("recover.age");
    let preview = a.invoke(
        "binding.preview",
        &json!({"local":dir,"cloud":"/archive","mode":"hana"}),
    )?;
    let mut request = json!({"token":preview["token"],"kit":dir.join("nested.age"),"passphrase":"laboratory-only-test"});
    assert!(a.invoke("binding.apply", &request).is_err());
    assert!(!dir.join("nested.age").exists());
    request["kit"] = json!(kit);
    let v = a.invoke("binding.apply", &request)?;
    assert!(kit.is_file());
    let confirmed = settle(&p, &a, &v)?;
    check_phase(&confirmed, "ready");
    let dest = temp.path().join("restored");
    let plan = a.invoke(
        "binding.restorePreview",
        &json!({"id":v["id"],"version":confirmed["detail"]["version"],"target":dest}),
    )?;
    a.invoke("binding.restore", &plan)?;
    assert_eq!(fs::read(dest.join(&suffix))?, b"long directory test");
    let moved = temp.path().join(&name).join(&name).join(&name);
    fs::create_dir_all(&moved)?;
    let next = moved.join("moved.txt");
    local::move_new(&sample, &next)?;
    assert_eq!(fs::read(next)?, b"long directory test");
    Ok(())
}
