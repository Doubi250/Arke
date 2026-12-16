use super::*;
use crate::{
    lab_tests::{members, put},
    provider::Drive,
};

fn args(p: &Engine, n: &Node) -> Value {
    json!({"pool":p.config().pool,"path":n.path,"id":n.id,"remote":n.remote,
        "account":n.account,"folder":"/","name":"资料","operation":uuid()})
}
fn call(p: &Engine, m: &str, a: &Value) -> Result<Value> {
    p.dispatch(&format!("shortcut.{m}"), a, &AtomicBool::new(false))
}
fn confirm(p: &Engine, a: &mut Value) -> Result<Value> {
    let preview = call(p, "preview", a)?;
    a["signature"] = preview["signature"].clone();
    call(p, "create", a)
}
fn folder(name: &str) -> Remote {
    Remote {
        name: name.into(),
        mime_type: FOLDER.into(),
        parents: vec!["root".into()],
        owned_by_me: true,
        is_app_authorized: true,
        capabilities: Caps {
            can_edit: true,
            can_add_children: true,
            ..Default::default()
        },
        ..Default::default()
    }
}
#[test]
fn lost_reply_duplicate_previews_and_restart_keep_only_one_link() -> Result<()> {
    let (dir, d, p) = members(2)?;
    let file = put(&p, "/报告.pdf", b"unchanged")?;
    p.release(&file.id)?;
    let before = d.stat("A", &file.remote)?.unwrap();
    let mut a = args(&p, &file);
    assert!(call(&p, "create", &a).is_err());
    let preview = call(&p, "preview", &a)?;
    a["signature"] = preview["signature"].clone();
    let mut changed = a.clone();
    changed["name"] = json!("changed");
    assert!(call(&p, "create", &changed).is_err());
    d.fault("A", "after-commit")?;
    let reply = call(&p, "create", &a)?;
    assert_eq!(reply["state"], "confirmed");
    let shortcut = p.stat(reply["path"].as_str().unwrap())?;
    assert!(shortcut.readonly && shortcut.virtual_doc() && shortcut.path.ends_with(".url"));
    assert_eq!(shortcut.mime, SHORTCUT);
    assert!(call(&p, "preview", &args(&p, &shortcut)).is_err());
    let mut link = args(&p, &shortcut);
    assert_eq!(
        call(&p, "resolve", &link)?["path"],
        p.config().windows_path(&file.path)
    );
    assert_eq!(call(&p, "create", &a)?["remote"], reply["remote"]);
    changed["signature"] = Value::Null;
    assert!(confirm(&p, &mut changed).is_err());
    let cfg = p.config().as_ref().clone();
    drop(p);
    let p = Engine::open(dir.path(), cfg, d.clone())?;
    a["operation"] = json!(uuid());
    assert_eq!(call(&p, "preview", &a)?["existing"], true);
    assert_eq!(confirm(&p, &mut a)?["remote"], reply["remote"]);
    assert_eq!(
        p.list("/")?.iter().filter(|n| n.mime == SHORTCUT).count(),
        1
    );
    assert_eq!(p.cache_bytes(&file)?, 0);
    let mut remote = d.stat("A", &file.remote)?.unwrap();
    assert_eq!(remote.version, before.version);
    remote.name = "改名.pdf".into();
    d.external("A", remote)?;
    p.sync_account("A", false)?;
    assert_eq!(
        call(&p, "resolve", &link)?["path"],
        p.config().windows_path("/改名.pdf")
    );
    d.trash("A", &file.remote, true)?;
    assert_eq!(call(&p, "resolve", &link)?["state"], "inaccessible");
    d.trash("A", &file.remote, false)?;
    assert_eq!(call(&p, "resolve", &link)?["state"], "available");
    p.online.store(false, Ordering::Release);
    assert_eq!(call(&p, "resolve", &link)?["state"], "unverified");
    assert!(call(&p, "preview", &a).is_err());
    p.online.store(true, Ordering::Release);
    d.fault("A", "limited")?;
    assert_eq!(call(&p, "resolve", &link)?["state"], "unverified");
    d.fault("A", "")?;
    link["id"] = json!(file.id);
    assert!(call(&p, "resolve", &link).is_err());
    Ok(())
}

#[test]
fn merged_physical_folder_cross_account_access_and_cycles() -> Result<()> {
    let (_tmp, d, p) = members(2)?;
    let one = d.external("A", folder("合并"))?;
    let mut shared = folder("合并");
    shared
        .app_properties
        .insert("lab_shared".into(), "1".into());
    let two = d.external("B", shared)?;
    for a in ["A", "B"] {
        p.sync_account(a, false)?;
    }
    let dir = p.stat("/合并")?;
    assert_eq!(db::bindings(&p.db.lock(), &dir.id)?.len(), 2);
    let mut create = args(&p, &dir);
    create["account"] = json!("B");
    create["folder"] = json!("/合并");
    assert!(call(&p, "preview", &create).is_err());
    let mut access = one.clone();
    access.owned_by_me = false;
    d.external("B", access)?;
    let preview = call(&p, "preview", &create)?;
    assert_eq!(preview["shared"], true);
    assert_eq!(preview["account"], "B");
    let reply = confirm(&p, &mut create)?;
    let link = p.stat(reply["path"].as_str().unwrap())?;
    let mut current = d.stat("B", &link.remote)?.unwrap();
    assert_eq!(current.parent(), two.id);
    assert_eq!(current.property("lab_target"), one.id);
    assert!(d.stat("A", &link.remote)?.is_none());
    let a = args(&p, &link);
    let result = call(&p, "resolve", &a)?;
    assert_eq!(result["target"], one.id);
    assert_eq!(result["dir"], true);
    let located = p.stat(result["path"].as_str().unwrap())?;
    assert_eq!(located.path, "/合并 (2)");
    assert_eq!(
        db::binding(&p.db.lock(), &located.id, "B")?,
        Some(one.id.clone())
    );
    // A can read this ID. B temporarily cannot, so no fallback through A.
    d.trash("B", &one.id, true)?;
    assert_eq!(call(&p, "resolve", &a)?["state"], "inaccessible");
    d.trash("B", &one.id, false)?;
    let fresh = d.external("B", folder("unindexed"))?;
    current.app_properties.insert("lab_target".into(), fresh.id);
    current = d.external("B", current)?;
    let web = call(&p, "resolve", &a)?;
    assert!(
        web["path"].is_null()
            && web["link"]
                .as_str()
                .unwrap()
                .starts_with("https://drive.google.com/")
    );
    current
        .app_properties
        .insert("lab_target".into(), link.remote.clone());
    d.external("B", current)?;
    assert_eq!(call(&p, "resolve", &a)?["state"], "inaccessible");
    assert_eq!(call(&p, "create", &create)?["state"], "mismatch");
    db::bind(&p.db.lock(), &dir.id, "B", "other-parent")?;
    assert!(
        call(&p, "preview", &create)
            .unwrap_err()
            .to_string()
            .contains("ambiguous physical")
    );
    Ok(())
}
