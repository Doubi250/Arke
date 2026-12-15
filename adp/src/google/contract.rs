//! Loopback protocol tests. These use the real serializer, HTTP adapter, DPAPI and callback.
use super::*;
mod links;
mod reads;
mod slow;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader},
    net::TcpListener,
    thread,
    time::Instant,
};

const GRANT: &str = r#"{"access_token":"unit-A","refresh_token":"test-refresh","expires_in":3600,"scope":"openid email https://www.googleapis.com/auth/drive"}"#;
const USER: &str = r#"{"sub":"subject-A"}"#;
const DONE: &str = r#"{"id":"unitID","parents":["parent"],"name":"sample.bin","size":"8388621","version":"7","ownedByMe":true,"isAppAuthorized":true,"capabilities":{"canEdit":true,"canModifyContent":true,"canDownload":true}}"#;

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}
impl Request {
    fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(&self.body)
            .into_owned()
            .collect()
    }
    fn field(&self, key: &str) -> String {
        let url = Url::parse("http://localhost")
            .unwrap()
            .join(&self.path)
            .unwrap();
        url.query_pairs()
            .find(|(k, _)| k == key)
            .unwrap()
            .1
            .into_owned()
    }
}

type ResponseSpec = (u16, &'static str, &'static str);
fn ok(body: &'static str) -> ResponseSpec {
    (200, "", body)
}
struct Rig {
    base: String,
    google: Google,
    dir: tempfile::TempDir,
    server: thread::JoinHandle<Result<Vec<Request>>>,
}
impl Rig {
    fn new(replies: Vec<ResponseSpec>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let base = format!("http://{}", listener.local_addr()?);
        let address = base.clone();
        let server = thread::spawn(move || -> Result<Vec<Request>> {
            let mut history = vec![];
            for (code, headers, body) in replies {
                let start = Instant::now();
                let mut socket = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && start.elapsed() < Duration::from_secs(12) =>
                        {
                            thread::sleep(Duration::from_millis(3))
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(Duration::from_secs(8)))?;
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                let mut words = line.split_whitespace();
                let mut call = Request {
                    method: words.next().context("method")?.into(),
                    path: words.next().context("path")?.into(),
                    headers: HashMap::new(),
                    body: vec![],
                };
                loop {
                    line.clear();
                    ensure!(reader.read_line(&mut line)? > 0, "short HTTP request");
                    if line.trim().is_empty() {
                        break;
                    }
                    let (k, v) = line.split_once(':').context("header")?;
                    call.headers.insert(k.to_ascii_lowercase(), v.trim().into());
                }
                let len = call
                    .headers
                    .get("content-length")
                    .map_or(Ok(0), |s| s.parse::<usize>())?;
                call.body.resize(len, 0);
                reader.read_exact(&mut call.body)?;
                history.push(call);
                if code == 0 {
                    continue;
                } // server closed after accepting the request
                let h = headers.replace("$ORIGIN", &address);
                write!(
                    socket,
                    "HTTP/1.1 {code} Fixture\r\n{h}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                socket.flush()?;
            }
            Ok(history)
        });
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()?;
        let mut auth = Auth::new(dir.path(), http.clone());
        auth.fixture = Some(base.clone());
        let client = dir.path().join("desktop.json");
        fs::write(&client,br#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"test-secret"}}"#)?;
        auth.import(&client)?;
        let google = Google {
            auth: auth.into(),
            reads: Default::default(),
            http,
            payload: payload::Transport::new()?,
            api: format!("{base}/drive/v3"),
            media: format!("{base}/upload/drive/v3"),
            metadata: Default::default(),
            downloads: Default::default(),
            uploads: Default::default(),
            thumbnails: Default::default(),
        };
        Ok(Self {
            base,
            google,
            dir,
            server,
        })
    }
    fn authorized(replies: Vec<ResponseSpec>) -> Result<Self> {
        let mut script = vec![ok(GRANT), ok(USER)];
        script.extend(replies);
        let r = Self::new(script)?;
        r.google
            .auth
            .store("A", "subject-A".into(), "test-refresh".into())?;
        Ok(r)
    }
    fn requests(self) -> Result<Vec<Request>> {
        self.server.join().unwrap()
    }
}
#[test]
fn desktop_pkce_state_grants_dpapi_and_refresh_identity() -> Result<()> {
    let r = Rig::new(vec![
        ok(GRANT),
        ok(USER),
        ok(GRANT),
        ok(USER),
        ok(GRANT),
        ok(r#"{"sub":"different-account"}"#),
    ])?;
    let auth = &r.google.auth;
    let mut check = String::new();
    let mut browser = None;
    let (sub, refresh) = auth.login(|login| {
        let url = Url::parse(login)?;
        assert_eq!(url.domain(), Some("accounts.google.com"));
        let q = url.query_pairs().into_owned().collect::<HashMap<_, _>>();
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(
            q["scope"],
            "openid email https://www.googleapis.com/auth/drive"
        );
        check = q["code_challenge"].clone();
        let endpoint = q["redirect_uri"].clone();
        assert!(endpoint.starts_with("http://127.0.0.1:"));
        browser = Some(thread::spawn(move || -> Result<()> {
            let http = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(8))
                .build()?;
            assert_eq!(
                http.get(format!("{endpoint}?state=wrong&code=bad"))
                    .send()?
                    .status(),
                400
            );
            assert_eq!(
                http.get(format!("{endpoint}?state={}&code=accepted", q["state"]))
                    .send()?
                    .status(),
                200
            );
            Ok(())
        }));
        Ok(())
    })?;
    browser.unwrap().join().unwrap()?;
    assert_eq!(sub, "subject-A");
    auth.store("A", sub, refresh)?;
    for entry in fs::read_dir(r.dir.path().join("auth"))? {
        let encrypted = fs::read(entry?.path())?;
        assert!(!String::from_utf8_lossy(&encrypted).contains("test-"));
    }
    assert_eq!(auth.token("A")?, "unit-A");
    assert_eq!(auth.token("A")?, "unit-A");
    auth.invalidate("A");
    assert!(
        auth.token("A")
            .unwrap_err()
            .to_string()
            .contains("subject changed")
    );
    let calls = r.requests()?;
    let form = calls[0].form();
    assert_eq!(form["code"], "accepted");
    assert_eq!(
        check,
        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()))
    );
    assert_eq!(calls[2].form()["grant_type"], "refresh_token");
    assert_eq!(calls[3].headers["authorization"], "Bearer unit-A");
    Ok(())
}
#[test]
fn prepared_consent_checks_identity_without_touching_the_mounted_grant() -> Result<()> {
    use crate::{api, db};
    let r = Rig::new(vec![
        ok(GRANT),
        ok(r#"{"sub":"wrong-person"}"#),
        ok(r#"{"access_token":"unit-A","expires_in":3600,"scope":"openid email"}"#),
        ok(GRANT),
        ok(USER),
        ok(GRANT),
        ok(USER),
    ])?;
    let home = r.dir.path();
    api::init(home, &Config::default())?;
    fs::create_dir_all(home.join("metadata"))?;
    let c = db::open(&home.join("metadata/pool.db"))?;
    db::put_account(
        &c,
        &Account {
            alias: "A".into(),
            sub: "subject-A".into(),
            primary: true,
            ..Default::default()
        },
    )?;
    let auth = &r.google.auth;
    auth.store("A", "subject-A".into(), "original".into())?;
    let path = home.join("auth").join(stable("a") + ".dpapi");
    let original = fs::read(&path)?;
    let attempt = || -> Result<()> {
        let mut worker = None;
        let result = auth.prepare_grant(home, "A", |url| {
            let q = Url::parse(url)?
                .query_pairs()
                .into_owned()
                .collect::<HashMap<_, _>>();
            worker = Some(thread::spawn(move || -> Result<()> {
                let res = Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(8))
                    .build()?
                    .get(&q["redirect_uri"])
                    .query(&[("state", q["state"].as_str()), ("code", "accepted")])
                    .send()?;
                assert_eq!(res.status(), 200);
                Ok(())
            }));
            Ok(())
        });
        worker.unwrap().join().unwrap()?;
        result
    };
    assert!(
        attempt()
            .unwrap_err()
            .to_string()
            .contains("different Google account")
    );
    assert!(auth.check_prepared(home, false).is_err());
    assert!(
        attempt()
            .unwrap_err()
            .to_string()
            .contains("full Drive consent")
    );
    assert!(auth.check_prepared(home, false).is_err());
    attempt()?;
    assert_eq!(auth.check_prepared(home, false)?, 1);
    assert_eq!(fs::read(&path)?, original);
    for f in fs::read_dir(home.join("auth"))? {
        let data = fs::read(f?.path())?;
        assert!(!String::from_utf8_lossy(&data).contains("test-refresh"));
    }
    assert_eq!(auth.check_prepared(home, true)?, 1);
    assert!(auth.check_prepared(home, false).is_err());
    assert_eq!(fs::read(path)?, original);
    assert_eq!(r.requests()?.len(), 7);
    Ok(())
}

#[test]
fn chunk_budget_tracks_a_slow_link_without_breaking_drive_granularity() {
    assert_eq!(next_chunk(BLOCK, Duration::from_secs(5)), 16 * MIB);
    assert_eq!(next_chunk(BLOCK, Duration::from_secs(40)), 2 * MIB);
    assert_eq!(next_chunk(BLOCK, Duration::from_millis(400)), 64 * MIB);
    assert_eq!(
        next_chunk(BLOCK, Duration::from_millis(3001)) % (256 * 1024),
        0
    );
}

#[test]
fn restart_with_a_cold_token_uses_only_the_saved_change_cursor() -> Result<()> {
    use crate::{db, lab_tests::lab};
    use std::sync::Arc;
    let r = Rig::new(vec![
        ok(GRANT),
        ok(r#"{"sub":"A"}"#),
        ok(r#"{"changes":[],"newStartPageToken":"next"}"#),
    ])?;
    r.google
        .auth
        .store("A", "A".into(), "test-refresh".into())?;
    let (_dir, _lab, mut engine) = lab(1)?;
    {
        let db = engine.db.lock();
        let mut member = db::account(&db, "A")?;
        member.cursor = "saved".into();
        db::put_account(&db, &member)?;
    }
    Arc::get_mut(&mut engine).unwrap().drive = Arc::new(r.google);
    engine.sync_account("A", false)?;
    let calls = r.server.join().unwrap()?;
    assert_eq!(calls.len(), 3);
    assert!(calls[2].path.starts_with("/drive/v3/changes?"));
    assert_eq!(calls[2].field("pageToken"), "saved");
    assert_eq!(db::account(&engine.db.lock(), "A")?.cursor, "next");
    Ok(())
}
#[test]
fn drive_counter_only_change_allows_an_immediate_cold_read() -> Result<()> {
    for managed in [true, false] {
        immediate_cold_read(managed)?;
    }
    Ok(())
}

fn immediate_cold_read(managed: bool) -> Result<()> {
    use crate::{db, lab_tests::lab};
    use std::sync::Arc;
    let replies = if managed {
        vec![
            ok(
                r#"{"id":"unitID","name":"note","parents":["root"],"version":"1","headRevisionId":"rev1","sha256Checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":"3","appProperties":{"adp":"pool","node":"test"}}"#,
            ),
            (206, "Content-Range: bytes 0-2/3\r\n", "abc"),
            ok(
                r#"{"id":"unitID","name":"note","parents":["root"],"version":"3","headRevisionId":"rev1","sha256Checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":"3","appProperties":{"node":"test","adp":"pool"}}"#,
            ),
        ]
    } else {
        vec![
            ok(
                r#"{"id":"unitID","name":"note","parents":["root"],"version":"1","headRevisionId":"rev1","sha256Checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":"3"}"#,
            ),
            (206, "Content-Range: bytes 0-2/3\r\n", "abc"),
            ok(
                r#"{"id":"unitID","name":"note","parents":["root"],"version":"3","headRevisionId":"rev1","sha256Checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":"3"}"#,
            ),
        ]
    };
    let r = Rig::authorized(replies)?;
    let (_dir, _lab, mut pool) = lab(1)?;
    Arc::get_mut(&mut pool).unwrap().drive = Arc::new(r.google);
    let file = pool.drive.stat("A", "unitID")?.unwrap();
    let node = {
        let c = pool.db.lock();
        db::put_object(&c, "A", &file, "local")?;
        let account = db::account(&c, "A")?;
        pool.materialize(
            &c,
            &account,
            &file.id,
            &mut Default::default(),
            &mut Default::default(),
        )?
        .unwrap()
    };
    assert_eq!(pool.cache_bytes(&node)?, 0);
    let mut data = [0; 3];
    assert_eq!(pool.read(&node.id, 0, &mut data)?, 3);
    assert_eq!(&data, b"abc");
    assert_eq!(pool.cache_bytes(&node)?, 3);
    let requests = r.server.join().unwrap()?;
    assert!(requests[2].field("fields").contains("headRevisionId"));
    Ok(())
}

#[test]
fn continuous_media_is_verified_before_publication_and_on_the_final_byte() -> Result<()> {
    const FILE: &str = r#"{"id":"unitID","name":"note","parents":["root"],"version":"1","headRevisionId":"rev1","sha256Checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":"3"}"#;
    let object: Remote = serde_json::from_str(FILE)?;
    let mut n = Node::new("/note", false);
    n.remote = object.id.clone();
    n.version = object.version_key();
    let r = Rig::authorized(vec![
        ok("abc"),
        ok(FILE),
        ok("abc"),
        ok(DONE),
        ok("abd"),
        ok(FILE),
        ok("ab"),
    ])?;
    let mut stream = r.google.sequential("A", &object)?.unwrap();
    assert_eq!(stream.next(&n, 0)?.unwrap(), b"abc");
    assert!(r.google.sequential("A", &object).is_err());
    let mut corrupt = r.google.sequential("A", &object)?.unwrap();
    assert!(corrupt.next(&n, 0).is_err());
    assert!(r.google.sequential("A", &object).is_err());
    let calls = r.requests()?;
    assert_eq!(calls.len(), 9);
    assert_eq!(calls[2].field("alt"), "media");
    assert!(calls[3].field("fields").contains("headRevisionId"));
    Ok(())
}

#[test]
fn sequential_media_stops_on_seek_revision_and_early_eof() -> Result<()> {
    use crate::media::Media;
    use std::io::Cursor;
    let data = vec![9; BLOCK as usize + 17];
    let file = Remote {
        id: "id".into(),
        size: Some(data.len().to_string()),
        head_revision_id: "v".into(),
        sha256_checksum: crate::transfer::hex(&data),
        ..Default::default()
    };
    let mut n = Node::new("/large", false);
    n.remote = file.id.clone();
    n.version = file.version_key();
    let mut reader = Media::open(Cursor::new(data), &file, ())?;
    assert_eq!(reader.next(&n, 0)?.unwrap().len() as u64, BLOCK);
    assert_eq!(reader.next(&n, 1)?.unwrap(), vec![9; 17]);
    let mut short = Media::open(std::io::empty(), &file, ())?;
    assert!(short.next(&n, 0).is_err());
    assert!(short.next(&n, 1)?.is_none());
    n.version = "new".into();
    assert!(short.next(&n, 0)?.is_none());
    let gate = std::sync::Arc::new(crate::limits::Gate::<3>::default());
    let a = gate.stream().unwrap();
    let _b = gate.stream().unwrap();
    assert!(gate.stream().is_none());
    drop(a);
    assert!(gate.stream().is_some());
    Ok(())
}

#[test]
fn pages_removals_quota_capabilities_and_byte_ranges() -> Result<()> {
    let r = Rig::authorized(vec![
        ok(
            r#"{"storageQuota":{"limit":"5000000000000","usage":"12345","usageInDrive":"8020","usageInDriveTrash":"112"}}"#,
        ),
        ok(r#"{"startPageToken":"t0"}"#),
        ok(r#"{"files":[],"nextPageToken":"more"}"#),
        ok(r#"{"files":[{"id":"a","name":"α.docx","size":"2048"}]}"#),
        ok(r#"{"incompleteSearch":true}"#),
        ok(r#"{"changes":[{"fileId":"b","removed":true}],"newStartPageToken":"t1"}"#),
        ok(DONE),
        (206, "Content-Range: bytes 2-4/9\r\n", "cde"),
        (206, "Content-Range: bytes 1-3/9\r\n", "bcd"),
        (200, "", "abcdefghi"),
        (
            403,
            "",
            r#"{"error":{"errors":[{"reason":"storageQuotaExceeded"}]}}"#,
        ),
        (429, "", r#"{"error":{"status":"RESOURCE_EXHAUSTED"}}"#),
        (401, "", "{}"),
    ])?;
    let g = &r.google;
    let q = g.quota("A")?;
    assert_eq!((q.capacity, q.used), (5_000_000_000_000, 12345));
    assert_eq!((q.drive, q.trash), (Some(8020), Some(112)));
    assert_eq!(g.start("A")?, "t0");
    let start = g.files("A", "", "trashed=false")?;
    assert_eq!(start.next, "more");
    let batch = g.files("A", &start.next, "trashed=false")?;
    assert_eq!(batch.rows[0].name, "α.docx");
    assert!(!batch.rows[0].writable());
    assert!(g.files("A", "", "").is_err());
    let changes = g.changes("A", "t0")?;
    assert!(changes.rows[0].file.is_none());
    assert_eq!(changes.cursor, "t1");
    assert!(g.stat("A", "unitID")?.unwrap().writable());
    assert_eq!(g.range("A", "unitID", 2, 3)?, b"cde");
    assert!(g.range("A", "unitID", 2, 3).is_err());
    assert!(g.range("A", "unitID", 2, 3).is_err());
    for expected in ["full:", "limited:", "auth:"] {
        assert!(
            g.stat("A", "unitID")
                .unwrap_err()
                .to_string()
                .starts_with(expected)
        );
    }
    let calls = r.requests()?;
    assert_eq!(calls[5].field("pageToken"), "more");
    assert_eq!(calls[5].field("q"), "trashed=false");
    assert_eq!(calls[7].field("includeRemoved"), "true");
    assert_eq!(calls[9].headers["range"], "bytes=2-4");
    assert_eq!(calls[9].field("alt"), "media");
    assert!(
        calls[2..]
            .iter()
            .all(|r| r.headers["authorization"] == "Bearer unit-A")
    );
    Ok(())
}
#[test]
fn scoped_http_counts_payloads_but_not_probes_or_metadata() -> Result<()> {
    use crate::{lab_tests::lab, traffic::Lane};
    let (_tmp, _provider, p) = lab(2)?;
    let r = Rig::authorized(vec![
        (308, "Range: bytes=0-8388607\r\n", ""),
        ok(DONE),
        (206, "Content-Range: bytes 2-4/7\r\n", "cde"),
        (206, "Content-Range: bytes 0-2/7\r\n", "abc"),
    ])?;
    let source = r.dir.path().join("content");
    fs::write(&source, vec![9u8; BLOCK as usize + 13])?;
    let n = Node::new("/sample.bin", false);
    let endpoint = format!("{}/session", r.base);
    let g = &r.google;
    let uploaded = p.traffic.run(Lane::Background, &n, || {
        g.resume("A", &endpoint, &source, 0, true, &|_, _| Ok(()))
    })?;
    assert_eq!(uploaded.size(), BLOCK + 13);
    let manual = p
        .traffic
        .run(Lane::Manual, &n, || g.range("A", "unitID", 2, 3))?;
    let foreground = p
        .traffic
        .run(Lane::Foreground, &n, || g.range("A", "unitID", 0, 3))?;
    assert_eq!(manual, b"cde");
    assert_eq!(foreground, b"abc");
    let requests = r.requests()?;
    assert!(requests[2].body.is_empty());
    assert_eq!(requests[3].body, vec![9u8; 13]);
    let totals = p.traffic.summary();
    assert_eq!(totals["background"]["up_bytes"], 13);
    assert_eq!(totals["background"]["down_bytes"], 0);
    assert_eq!(totals["foreground"]["down_bytes"], 3);
    assert_eq!(totals["manual"]["down_bytes"], 3);
    Ok(())
}

#[test]
fn resumable_create_probe_and_expiry() -> Result<()> {
    let r = Rig::authorized(vec![
        (200, "Location: $ORIGIN/session\r\n", ""),
        (308, "Range: bytes=0-8388607\r\n", ""),
        ok(DONE),
        (308, "Range: bytes=0-8388607\r\n", ""),
        ok(DONE),
        (410, "", ""),
    ])?;
    let g = &r.google;
    let src = r.dir.path().join("bytes");
    fs::write(&src, vec![77u8; BLOCK as usize + 13])?;
    let t = Target {
        alias: "A".into(),
        name: "sample.bin".into(),
        id: "unitID".into(),
        node: "node".into(),
        parent: "parent".into(),
        pool: "pool".into(),
        ..Default::default()
    };
    let seen = parking_lot::Mutex::new(Vec::new());
    let save = |s: &str, b: u64| {
        seen.lock().push((s.to_string(), b));
        Ok(())
    };
    let url = format!("{}/session", r.base);
    assert_eq!(g.put(&t, Some(&src), "", &save)?.id, "unitID");
    assert_eq!(g.put(&t, Some(&src), &url, &save)?.size(), BLOCK + 13);
    assert!(g.put(&t, Some(&src), &url, &save).is_err());
    assert_eq!(
        *seen.lock(),
        vec![(url.clone(), 0), (url, BLOCK), (String::new(), 0)]
    );
    let calls = r.requests()?;
    assert_eq!(calls[2].method, "POST");
    assert_eq!(calls[2].field("uploadType"), "resumable");
    let meta: Value = serde_json::from_slice(&calls[2].body)?;
    assert_eq!(meta["id"], "unitID");
    assert_eq!(meta["appProperties"]["node"], "node");
    assert_eq!(calls[3].body.len(), BLOCK as usize);
    assert_eq!(calls[3].headers["content-range"], "bytes 0-8388607/8388621");
    assert_eq!(calls[4].body, vec![77; 13]);
    assert_eq!(calls[5].headers["content-range"], "bytes */8388621");
    assert_eq!(
        calls[6].headers["content-range"],
        "bytes 8388608-8388620/8388621"
    );
    assert!(calls[7].body.is_empty());
    Ok(())
}

#[test]
fn rejects_unsafe_session_and_thumbnail_urls() {
    for u in [
        "http://www.googleapis.com/",
        "https://bad.googleapis.com.example.org/",
        "https://www.googleapis.com:8000/",
        "https://foo@www.googleapis.com/",
        "https://localhost/",
        "https://lh3.googleusercontent.com/x",
    ] {
        assert!(allowed(u, true).is_err(), "{u}");
    }
    assert!(allowed("https://lh3.googleusercontent.com/t", false).is_ok());
}

#[test]
fn transient_and_permission_failures_are_distinguished_and_redacted() -> Result<()> {
    let rig = Rig::authorized(vec![
        (
            503,
            "",
            r#"{"error":{"status":"UNAVAILABLE","message":"unit-A"}}"#,
        ),
        (500, "", "not json"),
        (
            403,
            "",
            r#"{"error":{"errors":[{"reason":"insufficientFilePermissions"}]}}"#,
        ),
        (
            403,
            "",
            r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#,
        ),
    ])?;
    for kind in ["remote:", "remote:", "denied:", "limited:"] {
        let reason = rig.google.stat("A", "obj").unwrap_err().to_string();
        assert!(reason.starts_with(kind) && !reason.contains("unit-A"));
    }
    rig.requests()?;
    Ok(())
}

#[test]
fn stalled_request_times_out_without_exposing_the_url() -> Result<()> {
    let mut rig = Rig::authorized(vec![])?;
    // TCP connects, but no server ever sends an HTTP response.
    let waiting = TcpListener::bind("127.0.0.1:0")?;
    rig.google.api = format!("http://{}/drive/v3", waiting.local_addr()?);
    rig.google.http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(250))
        .build()?;
    let error = rig.google.stat("A", "privateID").unwrap_err();
    assert!(
        error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_timeout())
    );
    assert!(!format!("{error:#}").contains("privateID"));
    assert_eq!(rig.requests()?.len(), 2);
    Ok(())
}

#[test]
fn revision_metadata_and_blob_only_use_get() -> Result<()> {
    let r = Rig::authorized(vec![
        ok(r#"{"revisions":[{"id":"v1","size":"3","keepForever":true}]}"#),
        ok(
            r#"{"id":"v1","size":"3","keepForever":true,"md5Checksum":"f97c5d29941bfb1b2fdab0874906ab82"}"#,
        ),
        ok("one"),
    ])?;
    assert_eq!(r.google.revisions("A", "doc")?[0]["id"], "v1");
    assert_eq!(
        r.google.revision_info("A", "doc", "v1")?["keepForever"],
        true
    );
    let mut out = tempfile::tempfile()?;
    r.google.revision("A", "doc", "v1", &mut out)?;
    let req = r.requests()?;
    assert!(req[2..].iter().all(|r| r.method == "GET"));
    assert!(req[2].field("fields").contains("md5Checksum"));
    assert!(req[3].path.contains("/doc/revisions/v1?"));
    assert_eq!(req[4].field("alt"), "media");
    Ok(())
}

#[test]
fn full_text_query_is_url_encoded_once_and_incomplete_listing_is_not_empty() -> Result<()> {
    let r = Rig::authorized(vec![
        ok(r#"{"files":[],"nextPageToken":"more"}"#),
        ok(r#"{"files":[{"id":"doc"}]}"#),
        ok(r#"{"incompleteSearch":true}"#),
    ])?;
    let query = crate::search::content::expression(r"中文 foo'bar \new account:B");
    let page = r.google.files("A", "", &query)?;
    let more = r.google.files("A", &page.next, &query)?;
    assert_eq!(more.rows[0].id, "doc");
    assert!(r.google.files("A", "", &query).is_err());
    let requests = r.requests()?;
    assert_eq!(
        requests[2].field("q"),
        r#"trashed=false and fullText contains '"中文 foo\'bar \\new account:B"'"#
    );
    assert_eq!(requests[3].field("pageToken"), "more");
    assert!(!requests[4].path.contains("alt=media"));
    Ok(())
}
