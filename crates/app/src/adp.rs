// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Arke Drive Pool. Discovery, metadata and file operations run off the UI thread.
//! ADP is optional. An inactive session never changes how another drive is handled.
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, UNIX_EPOCH};

use crate::shell::{CloudPin, CloudScan, Place, PlaceKind};

pub(crate) mod panel;

pub(crate) fn binding_phase(phase: &str) -> String {
    match phase {
        "background_paused" => t!("adp.app_bg_paused"),
        "waiting_app" => t!("adp.app_wait_exit"),
        "waiting_key" => t!("adp.app_wait_key"),
        "missing_member" => t!("adp.app_members"),
        "missing_objects" => t!("adp.app_missing"),
        "deletions" => t!("adp.app_delete"),
        "mapped" => t!("adp.app_mapped"),
        "restored" => t!("adp.app_restored"),
        "branches" => t!("adp.app_branches"),
        "remote_newer" => t!("adp.app_newer"),
        "recovery" => t!("adp.app_read_only"),
        _ => return panel::state_name(phase),
    }
    .into_owned()
}
use arke_core::index::{IndexHit, PathMatcher};
use arke_core::index_query::{self as iq, NameMatch};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone)]
struct Connection {
    letter: u8,
    transfer_pool: Option<String>,
    session: Value,
    settings: Value,
    conflicts: u64,
    native_search: bool,
    native_sort: bool,
    aliases: HashMap<String, String>,
    badges: Arc<RwLock<Badges>>,
    capacities: Arc<Vec<(PathBuf, u64, u64)>>,
}

static ACTIVE: RwLock<Option<Connection>> = RwLock::new(None);
pub(crate) const QUICK: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct Badge {
    account: String,
    pending: bool,
}

type Names = HashMap<String, Badge>;

#[derive(Default)]
struct Badges {
    // Keep the same working set as Explorer's folder-state cache.
    folders: VecDeque<(PathBuf, Names)>,
    search: VecDeque<HashMap<PathBuf, Badge>>,
}

fn label(conn: &Connection, badge: &Badge) -> String {
    let account = &badge.account;
    if account.is_empty() {
        return t!("adp.unassigned").into_owned();
    }
    let name = conn.aliases.get(account).unwrap_or(account);
    if badge.pending {
        return t!("adp.target", name = name).into_owned();
    }
    name.clone()
}

pub(crate) fn badge(dir: &Path, name: &str) -> Option<String> {
    let active = ACTIVE.read();
    let conn = active.as_ref().filter(|c| drive(dir) == Some(c.letter))?;
    let cache = conn.badges.read();
    let names = &cache.folders.iter().find(|(p, _)| p == dir)?.1;
    let result = label(conn, names.get(name)?);
    drop(cache);
    drop(active);
    Some(result)
}

pub(crate) fn search_badge(path: &Path) -> Option<String> {
    let active = ACTIVE.read();
    let conn = active.as_ref().filter(|c| drive(path) == Some(c.letter))?;
    let cache = conn.badges.read();
    let item = cache.search.iter().find_map(|hits| hits.get(path))?;
    let result = label(conn, item);
    drop(cache);
    drop(active);
    Some(result)
}

pub(crate) fn conflicts() -> u64 {
    ACTIVE.read().as_ref().map_or(0, |c| c.conflicts)
}
pub(crate) fn shortcut(key: &str) -> bool {
    ACTIVE
        .read()
        .as_ref()
        .is_some_and(|c| c.settings[key] != false)
}
pub(crate) fn icon(path: &Path) -> crate::assets::Icon {
    use crate::assets::Icon;
    let active = ACTIVE.read();
    if let Some(c) = active.as_ref().filter(|c| drive(path) == Some(c.letter)) {
        match c.settings["icon"].as_str() {
            Some("system") if c.settings["mount_type"] == "network" => return Icon::NetDrive,
            Some("system" | "drive") => return Icon::Drive,
            _ => {}
        }
    }
    drop(active);
    Icon::Cloud
}

fn drive(path: &Path) -> Option<u8> {
    match path.components().next()? {
        Component::Prefix(p) if path.is_absolute() => match p.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    }
}

/// Fast path, used on every visibility check. No registry, IPC or file reads.
pub(crate) fn contains(path: &Path) -> bool {
    ACTIVE
        .read()
        .as_ref()
        .is_some_and(|c| drive(path) == Some(c.letter))
}

// The network mount may also appear under its WinFsp UNC name in recent shares.
// Only use this for index exclusion: provider operations still take drive paths.
pub(crate) fn indexed_by_pool(path: &Path) -> bool {
    ACTIVE.read().as_ref().is_some_and(|conn| {
        drive(path) == Some(conn.letter)
            || (conn.settings["mount_type"] == "network"
                && conn.settings["pool"]
                    .as_str()
                    .is_some_and(|pool| pool_share(path, pool)))
    })
}

fn pool_share(path: &Path, pool: &str) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share)) = prefix.kind() else {
        return false;
    };
    host.eq_ignore_ascii_case("ADP")
        && pool
            .get(..8)
            .is_some_and(|id| share.eq_ignore_ascii_case(id))
}

pub(crate) fn mounted() -> bool {
    ACTIVE.read().is_some()
}

fn connection() -> io::Result<Connection> {
    ACTIVE.read().clone().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("{} is offline", crate::paths::display_name()),
        )
    })
}

/// The user process owns every local picker, file destination and Git subprocess.
pub(crate) fn cli(args: &[&str]) -> io::Result<Value> {
    use std::os::windows::process::CommandExt as _;
    let exe = std::env::current_exe()?.with_file_name("adp.exe");
    let output = std::process::Command::new(exe)
        .arg("--json")
        .args(args)
        .creation_flags(0x0800_0000)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The owner process opens selected folders and handles the recovery kit.
/// Never put secrets or personal filenames on a command line.
pub(crate) fn binding(method: &str, args: &Value) -> io::Result<Value> {
    use std::{
        os::windows::process::CommandExt as _,
        process::{Command, Stdio},
    };
    let exe = std::env::current_exe()?.with_file_name("adp.exe");
    let mut proc = Command::new(exe)
        .args(["--json", "call", method, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn()?;
    let stdin = proc
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing CLI input stream"))?;
    let write = serde_json::to_writer(stdin, args);
    let result = proc.wait_with_output()?;
    if !result.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).trim().to_owned(),
        ));
    }
    write?;
    Ok(serde_json::from_slice(&result.stdout)?)
}
pub(crate) fn manage(method: &str, params: &Value, timeout: Duration) -> io::Result<Value> {
    let home = arke_adp_client::home().ok_or(io::ErrorKind::NotFound)?;
    let session = arke_adp_client::runtime(&home)?;
    arke_adp_client::call(&session, method, params, &AtomicBool::new(false), timeout)
}

pub(crate) fn call(method: &str, params: &Value, timeout: Duration) -> io::Result<Value> {
    if matches!(
        method,
        "file.import"
            | "file.export"
            | "file.download"
            | "file.revision"
            | "snapshot.create"
            | "snapshot.restore"
            | "snapshot.compare"
            | "snapshot.export"
            | "pool.export"
            | "pool.reconcile"
    ) {
        return cli(&["call", method, &params.to_string()]);
    }
    arke_adp_client::call(
        &connection()?.session,
        method,
        params,
        &AtomicBool::new(false),
        timeout,
    )
}

fn discover() -> io::Result<(Connection, Value)> {
    let home = arke_adp_client::home().ok_or(io::ErrorKind::NotFound)?;
    let session = arke_adp_client::runtime(&home)?;
    if session["mounted"] != true {
        return Err(io::ErrorKind::NotConnected.into());
    }
    let status = arke_adp_client::call(
        &session,
        "pool.status",
        &Value::Null,
        &AtomicBool::new(false),
        QUICK,
    )?;
    let root = status["volume"].as_str().unwrap_or_default();
    let letter = drive(Path::new(root))
        .filter(|l| {
            root == format!("{}:\\", char::from(*l)) && status["volume"] == session["volume"]
        })
        .ok_or(io::ErrorKind::InvalidData)?;
    arke_adp_client::verify_volume(
        char::from(letter),
        status["pool"].as_str().unwrap_or_default(),
    )?;
    let mut aliases = HashMap::new();
    let mut sizes = vec![];
    let mut add = |p: PathBuf, v: &Value| {
        if let (Some(capacity), Some(free)) = (v["capacity"].as_u64(), v["available"].as_u64()) {
            sizes.push((p, free, capacity));
        }
    };
    add(PathBuf::from(root), &status);
    if let Some(members) = status["accounts"].as_array() {
        for a in members {
            if let Some(name) = a["alias"].as_str() {
                aliases.insert(
                    name.to_owned(),
                    a["display_alias"].as_str().unwrap_or(name).to_owned(),
                );
                add(Path::new(root).join("@Accounts").join(name), a);
            }
        }
    }
    Ok((
        Connection {
            letter,
            transfer_pool: (status["capabilities"]["transfer_center"] == 1)
                .then(|| status["pool"].as_str().map(str::to_owned))
                .flatten(),
            session,
            settings: status["settings"].clone(),
            native_search: status["arke_search"] == true,
            native_sort: status["arke_sort"] == true,
            conflicts: status["conflicts"].as_u64().unwrap_or_default(),
            aliases,
            badges: Arc::default(),
            capacities: Arc::new(sizes),
        },
        status,
    ))
}

pub(crate) fn free_space(path: &Path) -> Option<(u64, u64)> {
    ACTIVE
        .read()
        .as_ref()?
        .capacities
        .iter()
        .find(|(p, _, _)| p == path)
        .map(|(_, free, size)| (*free, *size))
}

pub(crate) fn add_places(places: &mut Vec<Place>) -> Option<char> {
    let (mut conn, status) = match discover() {
        Ok(v) => v,
        Err(e) => {
            if !matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotConnected
            ) {
                log::warn!("ADP discovery failed: {e}");
            }
            *ACTIVE.write() = None;
            return None;
        }
    };
    let letter = char::from(conn.letter);
    let root = PathBuf::from(format!("{letter}:\\"));
    let name = conn.settings["volume_name"]
        .as_str()
        .unwrap_or("Google Drive");
    places.push(Place {
        label: format!("{name} ({letter}:)"),
        path: root.clone(),
        kind: PlaceKind::Cloud,
    });
    if conn.settings["show_accounts"] == true
        && let Some(accounts) = status["accounts"].as_array()
    {
        for row in accounts {
            if let Some(alias) = row["alias"].as_str() {
                places.push(Place {
                    label: format!(
                        "{name} · {}",
                        row["display_alias"].as_str().unwrap_or(alias)
                    ),
                    path: root.join("@Accounts").join(alias),
                    kind: PlaceKind::Cloud,
                });
            }
        }
    }
    let mut active = ACTIVE.write();
    if let Some(a) = active.as_ref()
        && a.settings["pool"] == conn.settings["pool"]
        && a.letter == conn.letter
    {
        conn.badges = Arc::clone(&a.badges);
    }
    *active = Some(conn);
    drop(active);
    Some(letter)
}

pub(crate) fn scan(dir: &Path) -> CloudScan {
    let mut scan = CloudScan {
        sync_root: true,
        ..CloudScan::default()
    };
    let Ok(conn) = connection() else {
        return scan;
    };
    let mut names = Names::new();
    let mut after = String::new();
    loop {
        let page = match call(
            "directory.entries",
            &json!({"path":dir, "after":after}),
            QUICK,
        ) {
            Ok(page) => page,
            Err(e) => {
                log::warn!("ADP folder status: {e}");
                return scan;
            }
        };
        let Some(rows) = page["items"].as_array() else {
            log::warn!("ADP returned invalid folder states");
            return scan;
        };
        for row in rows {
            if let Some(name) = row["name"].as_str() {
                if row["directory"] == false {
                    names.insert(
                        name.to_owned(),
                        Badge {
                            account: row["account"].as_str().unwrap_or_default().to_owned(),
                            pending: row["remote"] == false && row["state"] != "clean",
                        },
                    );
                }
                let into = match row["state"].as_str() {
                    Some("clean") => continue,
                    Some("conflict" | "error" | "blocked" | "failed") => &mut scan.not_synced,
                    _ => &mut scan.syncing,
                };
                into.push(Arc::from(name));
            }
        }
        match page["next"].as_str() {
            Some(key) if key > after.as_str() => key.clone_into(&mut after),
            _ => break,
        }
    }
    let mut cache = conn.badges.write();
    cache.folders.retain(|(p, _)| p != dir);
    cache.folders.push_front((dir.to_path_buf(), names));
    cache.folders.truncate(32);
    scan
}

pub(crate) fn operation_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(1);
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}-{now}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    )
}

fn batch_call(method: &str, params: &Value) -> io::Result<Value> {
    match manage(method, params, Duration::from_secs(60)) {
        Ok(answer) => Ok(answer),
        Err(original) => {
            let saved = manage(
                "transfer.result",
                &json!({"operation":params["operation"],"pool":params["pool"]}),
                QUICK,
            );
            match saved {
                Ok(result) if !result.is_null() => Ok(result),
                _ => Err(original),
            }
        }
    }
}
/// The shell may rename, merge, skip or partially copy its inputs. Pair only
/// successful destination callbacks with the daemon's matching writer handles.
pub(crate) fn copy_batch<T>(
    dest: &Path,
    progress: &crate::shell::OpProgress,
    copy: impl FnOnce() -> T,
) -> T {
    use std::sync::mpsc::{self, RecvTimeoutError};
    let Some(pool) = ACTIVE.read().as_ref().and_then(|c| c.transfer_pool.clone()) else {
        return copy();
    };
    let batch = operation_id();
    let args = json!({"pool":pool,"operation":batch,"pid":std::process::id(),"root":arke_core::path::unverbatim(dest)});
    if let Err(e) = manage("transfer.begin", &args, QUICK) {
        log::warn!("Drive grouping unavailable: {e}");
        return copy();
    }
    let (tx, rx) = mpsc::channel::<PathBuf>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut paths = Vec::with_capacity(128);
            let mut sequence = 0u64;
            let mut started = std::time::Instant::now();
            let interval = Duration::from_millis(220);
            loop {
                let item = if paths.is_empty() {
                    started = std::time::Instant::now();
                    rx.recv().map_err(|mpsc::RecvError| RecvTimeoutError::Disconnected)
                } else {
                    rx.recv_timeout(interval.saturating_sub(started.elapsed()))
                };
                let finished = matches!(item, Err(RecvTimeoutError::Disconnected));
                if let Ok(path) = item {
                    paths.push(arke_core::path::unverbatim(&path));
                    if paths.len() < 128 && started.elapsed() < interval {
                        continue;
                    }
                }
                if !paths.is_empty() {
                    let request = json!({"pool":pool,"batch":batch,"operation":format!("{batch}-{sequence}"),"paths":paths});
                    if let Err(e) = batch_call("transfer.attach",&request) {
                        log::warn!("Drive files kept as individual transfers: {e}");
                        break;
                    }
                    paths.clear();
                    sequence += 1;
                }
                if finished { break; }
            }
            if let Err(e) = manage("transfer.finish", &args, QUICK) {
                log::warn!("Drive batch finalization failed: {e}");
            }
        });
        progress.with_destinations(tx, copy)
    })
}
pub(crate) fn pin(paths: &[PathBuf], op: CloudPin) -> io::Result<()> {
    if op == CloudPin::Keep
        && let Some(pool) = connection()?.transfer_pool
    {
        batch_call(
            "pin.enqueue",
            &json!({"paths":paths,"operation":operation_id(),"pool":pool}),
        )?;
        return Ok(());
    }
    let method = if op == CloudPin::Free {
        "file.release"
    } else {
        "file.pin"
    };
    for path in paths {
        call(
            method,
            &json!({"path":path,"enabled":op==CloudPin::Keep}),
            Duration::from_hours(24),
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct ProviderHit {
    path: PathBuf,
    directory: bool,
    size: u64,
    modified: i64,
    score: u32,
    online_only: bool,
    account: String,
    #[serde(default)]
    remote: bool,
    state: String,
}

pub(crate) fn targeted(query: &str) -> bool {
    query
        .split_whitespace()
        .filter_map(|t| t.split_once(':'))
        .any(|(key, _)| {
            matches!(
                key.to_ascii_lowercase().as_str(),
                "cloud"
                    | "account"
                    | "pool"
                    | "gcontent"
                    | "gdoc"
                    | "pending"
                    | "conflict"
                    | "offline"
                    | "starred"
                    | "recent"
                    | "shared"
            )
        })
}

// Account, state and remote-content predicates run only at the provider.
pub(crate) fn split_search(query: &str) -> (String, String) {
    let mut provider = vec!["cloud:"];
    let mut native = Vec::new();
    for token in query.split_whitespace() {
        if let Some((key, value)) = token.split_once(':') {
            if key.eq_ignore_ascii_case("cloud") || key.eq_ignore_ascii_case("pool") {
                if key.eq_ignore_ascii_case("pool") {
                    provider.push("pool:");
                }
                if !value.is_empty() {
                    native.push(value);
                }
                continue;
            }
            if targeted(token)
                || key.eq_ignore_ascii_case("modified")
                || key.eq_ignore_ascii_case("dir")
            {
                provider.push(token);
                continue;
            }
        }
        native.push(token);
    }
    (provider.join(" "), native.join(" "))
}

/// No file-system walk, snippets or downloads. Full text is opt-in with gcontent:.
pub(crate) fn search(
    query: &str,
    limit: usize,
    root: Option<&Path>,
    hidden: bool,
    wanted: iq::Wanted,
    cancel: &AtomicBool,
) -> io::Result<Vec<IndexHit>> {
    let conn = connection()?;
    let (filters, text) = split_search(query);
    let iq::Wanted { names, best } = wanted;
    let parsed = iq::Query {
        names,
        ..iq::Query::parse(&text, crate::platform::sys::clock())
    };
    let mut matcher = PathMatcher::new(&parsed);
    if names == NameMatch::Similar && !iq::has_similar(&parsed.text) {
        return Ok(Vec::new());
    }
    // Older running services only understand literal search. Ask for metadata up to
    // their IPC ceiling, then match before applying the caller's (usually small) limit.
    let legacy = !conn.native_search && !text.is_empty();
    let local_sort = !conn.native_sort && best != iq::BestBy::Match;
    let count = if legacy || local_sort {
        5000
    } else {
        limit.clamp(1, 5000)
    };
    let params = json!({"query":filters,"arke":text,"similar":names == NameMatch::Similar,
        "limit":count,"root":root,"hidden":hidden,"best":best});
    let timeout = if query.to_ascii_lowercase().contains("gcontent:") {
        Duration::from_secs(90)
    } else {
        Duration::from_secs(10)
    };
    let hits: Vec<ProviderHit> = serde_json::from_value(arke_adp_client::call(
        &conn.session,
        "search.query",
        &params,
        cancel,
        timeout,
    )?)?;
    if (legacy || local_sort) && hits.len() == count {
        log::warn!(
            "ADP: update the running service for native search beyond {count} metadata entries"
        );
    }
    let mut ranked = Vec::new();
    for h in hits {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if drive(&h.path) != Some(conn.letter) {
            continue;
        }
        if legacy
            && !parsed.accepts(
                &h.path.file_name().unwrap_or_default().to_string_lossy(),
                h.directory,
                h.size,
                h.modified / 1000,
            )
        {
            continue;
        }
        let (score, highlights) = if let Some(m) = &mut matcher {
            let Some(hit) = m.matches(&h.path) else {
                continue;
            };
            hit
        } else {
            (h.score, Vec::new())
        };
        // Match the index score so date/size ordering also works across providers.
        let seconds = (h.modified / 1000).clamp(0, i64::from(u32::MAX)) as u32;
        let score = best.place(seconds, h.size).unwrap_or(score);
        ranked.push((h, score, highlights));
    }
    ranked.sort_by_key(|(_, score, _)| std::cmp::Reverse(*score));
    ranked.truncate(limit);
    let labels: HashMap<_, _> = ranked
        .iter()
        .map(|(h, _, _)| h)
        .filter(|h| !h.directory)
        .map(|h| {
            (
                h.path.clone(),
                Badge {
                    account: h.account.clone(),
                    pending: !h.remote && h.state != "clean",
                },
            )
        })
        .collect();
    if !labels.is_empty() {
        let mut cache = conn.badges.write();
        cache.search.push_front(labels);
        cache.search.truncate(8);
    }
    Ok(ranked
        .into_iter()
        .map(|(h, score, highlights)| {
            let modified = u64::try_from(h.modified)
                .ok()
                .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
            let mut hit =
                IndexHit::provider(h.path, h.directory, h.size, modified, score, h.online_only);
            hit.highlights = highlights;
            hit
        })
        .collect())
}

/// Read-only command-line check that uses the same discovery and search as the GUI.
pub(crate) fn diagnostic(query: Option<&str>) -> Vec<u8> {
    let mut places = Vec::new();
    let reply = if let Some(letter) = add_places(&mut places) {
        let result = query.map_or_else(
            || Ok(Vec::new()),
            |q| {
                search(
                    q,
                    1000,
                    None,
                    true,
                    NameMatch::Exact.into(),
                    &AtomicBool::new(false),
                )
            },
        );
        match result {
            Ok(hits) => {
                json!({"v":1,"drive":letter,"places":places.iter().map(|p|&p.path).collect::<Vec<_>>(),
                "home_drives":places.iter().filter_map(|p|crate::home::drive_card_space(p,false).map(|space|json!({"path":p.path,"space":space}))).collect::<Vec<_>>(),
                "labels":places.iter().map(|p|&p.label).collect::<Vec<_>>(),
                "hits":hits.iter().map(|h|json!({"path":h.path,"account":search_badge(&h.path),"size":h.size,"attributes":h.attributes()})).collect::<Vec<_>>()})
            }
            Err(e) => json!({"v":1,"error":e.to_string()}),
        }
    } else {
        json!({"v":1,"error":format!("No mounted {}. Run adp mount.", crate::paths::display_name())})
    };
    reply.to_string().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_filters_keep_the_name_for_arke() {
        assert_eq!(
            split_search("account:A pool:xmbg ext:pdf"),
            ("cloud: account:A pool:".into(), "xmbg ext:pdf".into())
        );
        assert_eq!(
            split_search("cloud:报告 gcontent:body"),
            ("cloud: gcontent:body".into(), "报告".into())
        );
        assert_eq!(
            split_search("*.txt size:>1mb"),
            ("cloud:".into(), "*.txt size:>1mb".into())
        );
    }

    #[test]
    fn only_the_mounted_pool_is_excluded_from_network_indexing() {
        let pool = "0123abcd12345678";
        assert!(pool_share(Path::new(r"\\adp\0123ABCD\sub"), pool));
        assert!(pool_share(Path::new(r"\\?\UNC\ADP\0123abcd"), pool));
        assert!(!pool_share(Path::new(r"\\adp\0123abce"), pool));
        assert!(!pool_share(Path::new(r"\\nas\0123abcd"), pool));
        assert!(!pool_share(Path::new(r"\\adp\0123abcd-other"), pool));
    }

    #[test]
    fn exact_drive_and_explicit_filters_only() {
        assert_eq!(drive(Path::new(r"g:\Folder")), Some(b'G'));
        assert_eq!(drive(Path::new(r"G:relative")), None);
        assert_eq!(drive(Path::new(r"\\server\G\Folder")), None);
        assert!(targeted("account:B ext:zip"));
        assert!(targeted("abc GCONTENT:report"));
        assert!(!targeted("project ext:docx size:>1mb"));
    }
}
