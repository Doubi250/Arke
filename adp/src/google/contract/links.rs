use super::*;
use crate::{db, engine::Engine};
use std::sync::{Arc, atomic::AtomicBool};

const PARENT: &str = r#"{"id":"parent","name":"folder","mimeType":"application/vnd.google-apps.folder","ownedByMe":true,"capabilities":{"canEdit":true,"canAddChildren":true},"shared":false}"#;
const LINK: &str = r#"{"id":"shortcut-ID","name":"ref","parents":["parent"],"ownedByMe":true,"mimeType":"application/vnd.google-apps.shortcut","shortcutDetails":{"targetId":"unitID","targetResourceKey":"confidential-test-value"}}"#;
const MISMATCH: &str = r#"{"id":"shortcut-ID","name":"ref","parents":["parent"],"ownedByMe":true,"mimeType":"application/vnd.google-apps.shortcut","shortcutDetails":{"targetId":"not-the-original"}}"#;
const ISSUED: &str = r#"{"ids":["shortcut-ID"]}"#;

type LinkEngine = (
    tempfile::TempDir,
    thread::JoinHandle<Result<Vec<Request>>>,
    Engine,
    Value,
);
fn engine(r: Rig, mime: &str, id: &str) -> Result<LinkEngine> {
    let cfg = Config {
        cache: r.dir.path().join("cache"),
        demo: true,
        letter: 'W',
        ..Default::default()
    };
    let e = Engine::open(r.dir.path(), cfg, Arc::new(r.google))?;
    db::put_account(
        &e.db.lock(),
        &Account {
            alias: "A".into(),
            sub: "subject-A".into(),
            status: "ready".into(),
            full_scope: true,
            personal_root: "parent".into(),
            ..Default::default()
        },
    )?;
    let mut n = Node::new("/subject", false);
    n.account = "A".into();
    n.remote = id.into();
    n.mime = mime.into();
    db::save(&e.db.lock(), &n)?;
    db::bind(&e.db.lock(), &n.id, "A", id)?;
    // Simulate a concurrent delta poll. Normal projection is tested in Lab.
    e.synchronizing.lock().insert("A".into());
    let a = json!({"pool":e.config().pool,"path":n.path,"id":n.id,"remote":id,
        "name":"ref","folder":"/","operation":uuid(),"account":"A"});
    Ok((r.dir, r.server, e, a))
}

#[test]
fn target_key_only_in_owner_header_transient_denial_and_recovery() -> Result<()> {
    let mut responses = vec![];
    for target in [
        (403, "", "{}"),
        (404, "", "{}"),
        (429, "", "{}"),
        (
            403,
            "",
            r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#,
        ),
        ok(DONE),
    ] {
        responses.extend([ok(LINK), target]);
    }
    let (_dir, server, e, args) = engine(Rig::authorized(responses)?, SHORTCUT, "shortcut-ID")?;
    for expected in [
        "inaccessible",
        "inaccessible",
        "unverified",
        "unverified",
        "available",
    ] {
        let v = e.dispatch("shortcut.resolve", &args, &AtomicBool::new(false))?;
        assert_eq!(v["state"], expected);
        assert!(!v.to_string().contains("confidential"));
        if expected == "available" {
            assert!(v["path"].is_null());
            assert_eq!(v["link"], "https://drive.google.com/open?id=shortcut-ID");
        }
    }
    for pair in server.join().unwrap()?[2..].as_chunks::<2>().0 {
        assert!(pair[0].field("fields").contains("shortcutDetails"));
        assert!(!pair[0].headers.contains_key("x-goog-drive-resource-keys"));
        assert_eq!(
            pair[1].headers["x-goog-drive-resource-keys"],
            "unitID/confidential-test-value"
        );
        for req in pair {
            assert_eq!(req.method, "GET");
            assert_eq!(req.headers["authorization"], "Bearer unit-A");
            assert!(!req.path.contains("confidential") && !req.path.contains("alt=media"));
        }
    }
    Ok(())
}

#[test]
fn preallocated_shortcut_create_never_reposts_even_if_reply_is_lost() -> Result<()> {
    for (post, observed, expected) in [
        ((0, "", ""), ok(LINK), "confirmed"),
        ((409, "", "{}"), ok(LINK), "confirmed"),
        (ok(r#"{"id":"shortcut-ID"}"#), ok(MISMATCH), "mismatch"),
        ((400, "", "{}"), (404, "", "{}"), "unverified"),
    ] {
        let check = [ok(DONE), ok(PARENT)];
        let mut responses = check.to_vec();
        responses.extend(check);
        responses.extend([ok(ISSUED), post, observed]);
        responses.extend(check);
        responses.push(observed);
        let (_dir, server, e, mut a) = engine(Rig::authorized(responses)?, "text/plain", "unitID")?;
        let cancel = AtomicBool::new(false);
        let preview = e.dispatch("shortcut.preview", &a, &cancel)?;
        a["signature"] = preview["signature"].clone();
        for _ in 0..2 {
            let result = e.dispatch("shortcut.create", &a, &cancel)?;
            assert_eq!(result["state"], expected);
            assert!(!result.to_string().contains("confidential"));
        }
        let history = server.join().unwrap()?;
        let reqs = &history[2..];
        assert_eq!(reqs.iter().filter(|r| r.method == "POST").count(), 1);
        assert_eq!(reqs[4].field("space"), "drive");
        assert_eq!(reqs[4].field("type"), "shortcuts");
        assert_eq!(reqs[4].field("count"), "1");
        assert_eq!(
            serde_json::from_slice::<Value>(&reqs[5].body)?,
            json!({
                "id":"shortcut-ID","name":"ref","mimeType":SHORTCUT,"parents":["parent"],
                "shortcutDetails":{"targetId":"unitID"}
            })
        );
        assert!(reqs[6].path.starts_with("/drive/v3/files/shortcut-ID?"));
        assert_eq!(reqs[6].path, reqs[9].path);
        assert!(reqs.iter().all(|r| !r.path.contains("permissions")));
    }
    let rig = Rig::authorized(vec![(400, "", "{}")])?;
    assert!(rig.google.shortcut_id("A").is_err());
    assert_eq!(rig.requests()?.len(), 3);
    Ok(())
}
