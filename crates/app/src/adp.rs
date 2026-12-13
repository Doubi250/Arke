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
use arke_core::index::IndexHit;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone)]
struct Connection {
    letter: u8,
    session: Value,
    settings: Value,
    conflicts: u64,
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
        return rust_i18n::t!("adp.unassigned").into_owned();
    }
    let name = conn.aliases.get(account).unwrap_or(account);
    if badge.pending {
        return rust_i18n::t!("adp.target", name = name).into_owned();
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
pub(crate) fn mounted() -> bool {
    ACTIVE.read().is_some()
}

fn connection() -> io::Result<Connection> {
    ACTIVE
        .read()
        .clone()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Arke Drive Pool is offline"))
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
            session,
            settings: status["settings"].clone(),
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

pub(crate) fn pin(paths: &[PathBuf], op: CloudPin) -> io::Result<()> {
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

/// No file-system walk, snippets or downloads. Full text is opt-in with gcontent:.
pub(crate) fn search(
    query: &str,
    limit: usize,
    root: Option<&Path>,
    hidden: bool,
    cancel: &AtomicBool,
) -> io::Result<Vec<IndexHit>> {
    let conn = connection()?;
    let params = json!({"query":query,"limit":limit.clamp(1,5000),"root":root,"hidden":hidden});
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
    let labels: HashMap<_, _> = hits
        .iter()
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
    Ok(hits
        .into_iter()
        .filter(|h| drive(&h.path) == Some(conn.letter))
        .map(|h| {
            let modified = u64::try_from(h.modified)
                .ok()
                .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
            IndexHit::provider(
                h.path,
                h.directory,
                h.size,
                modified,
                h.score,
                h.online_only,
            )
        })
        .collect())
}

/// Read-only command-line check that uses the same discovery and search as the GUI.
pub(crate) fn diagnostic(query: Option<&str>) -> Vec<u8> {
    let mut places = Vec::new();
    let reply = if let Some(letter) = add_places(&mut places) {
        let result = query.map_or_else(
            || Ok(Vec::new()),
            |q| search(q, 1000, None, true, &AtomicBool::new(false)),
        );
        match result {
            Ok(hits) => {
                json!({"v":1,"drive":letter,"places":places.iter().map(|p|&p.path).collect::<Vec<_>>(),
                "labels":places.iter().map(|p|&p.label).collect::<Vec<_>>(),
                "hits":hits.iter().map(|h|json!({"path":h.path,"account":search_badge(&h.path),"size":h.size,"attributes":h.attributes()})).collect::<Vec<_>>()})
            }
            Err(e) => json!({"v":1,"error":e.to_string()}),
        }
    } else {
        json!({"v":1,"error":"No mounted Arke Drive Pool. Run adp mount."})
    };
    reply.to_string().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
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
