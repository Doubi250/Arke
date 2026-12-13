use super::*;
use crate::provider::Drive;
use serde_json::json;
use std::sync::atomic::AtomicBool;

fn rpc(p: &Engine, method: &str, args: serde_json::Value) -> Result<serde_json::Value> {
    p.dispatch(method, &args, &AtomicBool::new(false))
}
fn original(d: &Lab, a: &str, par: &str, name: &str, dir: bool) -> Result<Remote> {
    d.external(
        a,
        Remote {
            name: name.into(),
            parents: vec![par.into()],
            owned_by_me: true,
            mime_type: if dir {
                FOLDER
            } else {
                "application/octet-stream"
            }
            .into(),
            capabilities: Caps {
                can_edit: true,
                can_rename: true,
                can_move_item_within_drive: true,
                can_add_children: dir,
                can_modify_content: !dir,
                can_trash: true,
                can_download: true,
                can_copy: true,
            },
            ..Default::default()
        },
    )
}

#[test]
fn original_number_survives_rename_restart_and_content_replace() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let a = original(&d, "A", "root", "Invoice.docx", false)?;
    let occupied = original(&d, "A", "root", "Invoice (2).docx", false)?;
    p.sync_account("A", false)?;
    let b = original(&d, "B", "root", "Invoice.docx", false)?;
    p.sync_account("B", false)?;
    let key = p.stat("/Invoice (3).docx")?;
    assert_eq!(key.account, "B");
    assert_eq!(p.stat("/Invoice (2).docx")?.remote, occupied.id);
    assert!(!key.readonly);
    assert!(p.stat("/@Accounts/B/Invoice.docx")?.readonly);
    assert_eq!(p.summary()?["files"], 3);
    assert_eq!(p.list("/")?.len(), 3);
    let temp = p.create("/tmp.data", false)?;
    p.write(&temp.id, 0, b"new", false, false)?;
    p.rename(&temp.id, &key.path, true)?;
    p.process(&temp.id)?;
    let after = d.stat("B", &b.id)?.unwrap();
    assert_eq!(after.name, "Invoice.docx");
    assert_eq!(after.parent(), "root");
    assert_eq!(after.size(), 3);
    d.trash("A", &a.id, true)?;
    p.sync_account("A", false)?;
    p.sync_account("B", true)?;
    let cfg = (*p.config()).clone();
    drop(p);
    let p = Engine::open(tmp.path(), cfg, d)?;
    assert_eq!(p.stat(&key.path)?.remote, b.id);
    assert!(p.stat("/Invoice.docx").is_err());
    Ok(())
}
#[test]
fn change_replay_keeps_trash_until_real_restore() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let n = put(&p, "/traced.bin", b"receipt")?;
    p.delete(&n.id)?;
    p.process(&n.id)?;
    assert!(d.stat(&n.account, &n.remote)?.unwrap().trashed);
    let cfg = (*p.config()).clone();
    drop(p);
    let p = Engine::open(tmp.path(), cfg, d.clone())?;
    // The first changes page contains both the create and later trash reply.
    p.sync_account(&n.account, false)?;
    assert_eq!(p.get(&n.id)?.state, "trashed");
    assert!(p.stat("/traced.bin").is_err());
    assert!(
        db::object(&p.db.lock(), &n.account, &n.remote)?
            .unwrap()
            .trashed
    );
    p.sync_account(&n.account, true)?;
    assert!(p.stat("/traced.bin").is_err());
    p.restore(&n.id)?;
    p.process(&n.id)?;
    p.sync_account(&n.account, false)?;
    assert_eq!(p.stat("/traced.bin")?.remote, n.remote);
    assert!(!d.stat(&n.account, &n.remote)?.unwrap().trashed);
    Ok(())
}

#[test]
fn read_ahead_handle_never_aliases_different_content() -> Result<()> {
    let (_tmp, _d, p) = members(2)?;
    let n = put(&p, "/revision", b"old!")?;
    let reads = crate::cache::OpenReads::default();
    let mut buf = [0; 4];
    for _ in 0..3 {
        p.read_open(&n.id, 0, &mut buf, &reads)?;
        assert_eq!(&buf, b"old!");
    }
    p.write_open(&n.id, 0, b"new!", false, false)?;
    p.read_open(&n.id, 0, &mut buf, &reads)?;
    assert_eq!(&buf, b"new!");
    p.close_write(&n.id)?;
    p.process(&n.id)?;
    p.read_open(&n.id, 0, &mut buf, &reads)?;
    assert_eq!(&buf, b"new!");
    p.write_open(&n.id, 0, b"more", false, false)?;
    p.read_open(&n.id, 0, &mut buf, &reads)?;
    assert_eq!(&buf, b"more");
    p.close_write(&n.id)?;
    Ok(())
}

#[test]
fn overwrite_returns_truncated_eof_before_paging_write() -> Result<()> {
    let (_tmp, _d, p) = members(2)?;
    let f = put(&p, "/overwrite", b"long previous file")?;
    p.hold(&f.id);
    p.resize_open(&f.id, 0)?;
    assert_eq!(p.basic(&f.id, 32, 0, 0)?.size, 0);
    p.resize_open(&f.id, 4)?;
    assert_eq!(p.stat("/overwrite")?.size, 4);
    let (count, _) = p.write_open(&f.id, 0, b"data padding", false, true)?;
    assert_eq!(count, 4);
    p.close_write(&f.id)?;
    p.close(&f.id);
    p.process(&f.id)?;
    p.release(&f.id)?;
    let mut buf = [0; 4];
    p.read(&f.id, 0, &mut buf)?;
    assert_eq!(&buf, b"data");
    Ok(())
}

#[test]
fn move_verifies_staging_and_cleanup_protects_dirty_and_pinned_files() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let hot = put(&p, "/hot", b"cached")?;
    let pinned = put(&p, "/pin", b"pinned")?;
    p.pin(&pinned.id, true)?;
    let pending = p.create("/dirty", false)?;
    p.write(&pending.id, 0, b"unsynced", false, false)?;
    let original = p.config().cache.clone();
    let base = tmp.path().join("new-store");
    p.hold(&pending.id);
    assert!(p.relocate_cache(&base, Some(1)).is_err());
    p.close(&pending.id);
    assert!(p.relocate_cache(&original, None).is_err());
    assert_eq!(p.config().cache, original);
    p.relocate_cache(&base, Some(1))?;
    assert!(!original.join("dirty").join(&pending.id).exists());
    assert_eq!(fs::read(p.dirty(&pending.id))?, b"unsynced");
    let stats = p.clean_cache()?;
    assert_eq!(stats["dirty"], 8);
    assert_eq!(stats["pinned"], 6);
    assert_eq!(p.cache_bytes(&hot)?, 0);
    assert_eq!(p.cache_bytes(&pinned)?, 6);
    let config = crate::api::config(tmp.path())?;
    drop(p);
    let p = Engine::open(tmp.path(), config, d)?;
    p.online.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut buf = [0; 6];
    p.read(&pinned.id, 0, &mut buf)?;
    assert_eq!(&buf, b"pinned");
    assert_eq!(fs::read(p.dirty(&pending.id))?, b"unsynced");
    Ok(())
}
#[test]
fn cloud_flush_commits_while_open_and_close_without_flush_defers() -> Result<()> {
    let (_t, _d, p) = members(2)?;
    rpc(
        &p,
        "settings.apply",
        json!({"patch":{"write_mode":"cloud"}}),
    )?;
    let f = p.create("/flush.dat", false)?;
    p.hold(&f.id);
    p.write_open(&f.id, 0, b"old", false, false)?;
    p.flush_windows(&f.id)?;
    let a = p.get(&f.id)?;
    assert_eq!(a.state, "clean");
    p.write_open(&f.id, 0, b"fresh", false, false)?;
    p.online.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(p.flush_windows(&f.id).is_err());
    assert_eq!(fs::read(p.dirty(&f.id))?, b"fresh");
    p.close_write(&f.id)?;
    p.close(&f.id);
    p.online.store(true, std::sync::atomic::Ordering::Relaxed);
    p.process(&f.id)?;
    assert_eq!(p.get(&f.id)?.remote, a.remote);
    assert_eq!(p.get(&f.id)?.size, 5);
    let second = p.create("/closed", false)?;
    p.hold(&second.id);
    p.write_open(&second.id, 0, b"async", false, false)?;
    p.close_write(&second.id)?;
    p.close(&second.id);
    assert_eq!(p.get(&second.id)?.state, "dirty");
    assert!(p.sync_next()?);
    Ok(())
}

#[test]
fn aliases_reserves_and_switchable_placement_do_not_rekey_objects() -> Result<()> {
    let (_tmp, _d, p) = members(2)?;
    rpc(
        &p,
        "account.rename",
        json!({"alias":"A","display_alias":"归档"}),
    )?;
    assert!(
        rpc(
            &p,
            "account.rename",
            json!({"alias":"B","display_alias":"归档"})
        )
        .is_err()
    );
    assert_eq!(p.summary()?["accounts"][0]["display_alias"], "归档");
    rpc(
        &p,
        "account.reserve",
        json!({"alias":"A","unit":"gib","value":1}),
    )?;
    rpc(
        &p,
        "account.reserve",
        json!({"alias":"B","unit":"percent","value":5}),
    )?;
    let a = db::account(&p.db.lock(), "A")?;
    assert_eq!(a.reserve(), GIB);
    assert_eq!(db::account(&p.db.lock(), "B")?.reserve(), 11 * GIB / 20);
    let file = put(&p, "/existing", b"owner")?;
    assert_eq!(file.account, "A");
    rpc(&p, "settings.apply", json!({"patch":{"placement":"free"}}))?;
    assert_eq!(put(&p, "/new", b"free")?.account, "B");
    rpc(&p, "account.setPrimary", json!({"alias":"B"}))?;
    assert_eq!(
        db::accounts(&p.db.lock())?
            .into_iter()
            .filter(|m| m.primary)
            .map(|m| m.alias)
            .collect::<Vec<_>>(),
        ["B"]
    );
    rpc(
        &p,
        "settings.apply",
        json!({"patch":{"placement":"balanced"}}),
    )?;
    p.write(&file.id, 0, b"update", false, false)?;
    p.process(&file.id)?;
    assert_eq!(p.get(&file.id)?.account, "A");
    let mut all = db::accounts(&p.db.lock())?;
    all[1].used = 3 * GIB;
    assert_eq!(choose_by(&all, "", 1, "balanced")?.alias, "A");
    assert_eq!(choose_by(&all, "B", 1, "balanced")?.alias, "B");
    Ok(())
}
#[test]
fn copy_then_detach_rechecks_work_and_keeps_source_and_verified_target() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let f = put(&p, "/owned.txt", b"keep")?;
    let old = rpc(&p, "account.removePlan", json!({"alias":"A"}))?;
    let dirty = p.create("/staged.txt", false)?;
    p.write(&dirty.id, 0, b"save", false, false)?;
    assert!(
        rpc(
            &p,
            "account.remove",
            json!({"alias":"A","mode":"detach","id":old["id"],"successor":"B"})
        )
        .is_err()
    );
    p.process(&dirty.id)?;
    let plan = p.remove_plan("A")?;
    let done = rpc(
        &p,
        "account.remove",
        json!({"alias":"A","mode":"copy","id":plan["id"],"successor":"B"}),
    )?;
    assert_eq!(done["copied"], 2);
    assert_eq!(p.stat("/owned.txt")?.account, "B");
    assert_eq!(p.stat("/staged.txt")?.account, "B");
    assert!(db::account(&p.db.lock(), "B")?.primary);
    assert!(db::account(&p.db.lock(), "A").is_err());
    assert!(p.check_member("A", "other-person").is_err());
    assert_eq!(p.member_key("A")?, "A");
    assert_eq!(p.member_key("other-person")?, "C");
    assert!(!d.stat("A", &f.remote)?.unwrap().trashed);
    p.release(&f.id)?;
    let mut bytes = [0; 4];
    p.read(&f.id, 0, &mut bytes)?;
    assert_eq!(&bytes, b"keep");
    let plan = p.remove_plan("B")?;
    rpc(
        &p,
        "account.remove",
        json!({"alias":"B","mode":"detach","id":plan["id"]}),
    )?;
    assert!(db::accounts(&p.db.lock())?.is_empty());
    assert!(p.list("/")?.is_empty());
    Ok(())
}

#[test]
fn one_remote_branch_splits_rejoins_and_disappears_independently() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let mut owners = vec![];
    for alias in ["A", "B"] {
        let dir = original(&d, alias, "root", "photos", true)?;
        let sub = original(&d, alias, &dir.id, "collection", true)?;
        original(&d, alias, &sub.id, &format!("{alias}.jpg"), false)?;
        owners.push(dir);
        p.sync_account(alias, false)?;
    }
    assert_eq!(p.list("/photos/collection")?.len(), 2);
    owners[0].name = "travel".into();
    owners[0] = d.external("A", owners[0].clone())?;
    p.sync_account("A", false)?;
    assert_eq!(p.stat("/travel/collection/A.jpg")?.account, "A");
    assert_eq!(p.stat("/photos/collection/B.jpg")?.account, "B");
    assert!(p.stat("/photos/collection/A.jpg").is_err());
    owners[0].name = "photos".into();
    owners[0] = d.external("A", owners[0].clone())?;
    p.sync_account("A", false)?;
    assert_eq!(p.list("/photos/collection")?.len(), 2);
    assert!(p.stat("/travel").is_err());
    d.trash("A", &owners[0].id, true)?;
    p.sync_account("A", false)?;
    assert_eq!(p.list("/photos/collection")?.len(), 1);
    assert!(p.stat("/photos/collection/B.jpg").is_ok());
    assert!(!d.stat("B", &owners[1].id)?.unwrap().trashed);
    Ok(())
}
#[test]
fn merged_folder_retries_only_unfinished_origin_after_restart() -> Result<()> {
    let (tmp, d, p) = members(2)?;
    let a = original(&d, "A", "root", "merge", true)?;
    let b = original(&d, "B", "root", "merge", true)?;
    for owner in ["A", "B"] {
        p.sync_account(owner, false)?;
    }
    let n = p.stat("/merge")?;
    p.rename(&n.id, "/changed", false)?;
    d.fault("B", "remote: offline")?;
    assert!(p.process(&n.id).is_err());
    assert_eq!(
        p.info(&p.get(&n.id)?)?["changes"],
        json!({"done":1,"total":2})
    );
    let first = d.stat("A", &a.id)?.unwrap();
    assert_eq!(first.name, "changed");
    d.fault("B", "")?;
    let cfg = (*p.config()).clone();
    drop(p);
    let p = Engine::open(tmp.path(), cfg, d.clone())?;
    p.retry(&n.id)?;
    p.process(&n.id)?;
    assert_eq!(d.stat("A", &a.id)?.unwrap().version, first.version);
    assert_eq!(d.stat("B", &b.id)?.unwrap().name, "changed");
    let dest = p.create("/archive", true)?;
    p.process(&dest.id)?;
    p.rename(&n.id, "/archive/changed", false)?;
    p.process(&n.id)?;
    for (owner, id) in [("A", &a.id), ("B", &b.id)] {
        let obj = d.stat(owner, id)?.unwrap();
        assert_eq!(d.stat(owner, obj.parent())?.unwrap().name, "archive");
        p.sync_account(owner, false)?;
    }
    assert_eq!(p.stat("/archive/changed")?.id, n.id);
    p.delete(&n.id)?;
    p.process(&n.id)?;
    for (owner, id) in [("A", &a.id), ("B", &b.id)] {
        assert!(d.stat(owner, id)?.unwrap().trashed);
        p.sync_account(owner, false)?;
    }
    p.restore(&n.id)?;
    p.process(&n.id)?;
    for (owner, id) in [("A", &a.id), ("B", &b.id)] {
        assert!(!d.stat(owner, id)?.unwrap().trashed);
    }
    Ok(())
}
#[test]
fn mixed_roots_merge_but_same_source_duplicates_are_numbered() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let legacy = db::account(&p.db.lock(), "A")?.root;
    original(&d, "A", &legacy, "photos", true)?;
    original(&d, "A", "root", "photos", true)?;
    original(&d, "A", "root", "photos", true)?;
    p.sync_account("A", true)?;
    let first = p.stat("/photos")?;
    assert_eq!(db::bindings(&p.db.lock(), &first.id)?.len(), 2);
    assert!(p.stat("/photos (2)")?.dir);
    Ok(())
}
#[test]
fn settings_revision_and_private_data_contract() -> Result<()> {
    let (_tmp, _d, p) = members(2)?;
    let value = rpc(
        &p,
        "settings.apply",
        json!({"revision":1,"patch":{"letter":"t","volume_name":"云盘","show_accounts":true}}),
    )?;
    assert_eq!(value["volume"], r"T:\");
    assert_eq!(p.list("/")?[0].id, ACCOUNTS);
    for bad in [
        json!({"revision":1,"patch":{"letter":"D"}}),
        json!({"patch":{"demo":false}}),
        json!({"patch":{"access":[{"sid":"WD","write":true}]}}),
        json!({"patch":{"volume_name":"can't/rename"}}),
    ] {
        assert!(rpc(&p, "settings.apply", bad).is_err());
    }
    assert_eq!(crate::api::config(&p.home)?.letter, 'T');
    Ok(())
}
