//! Arke Drive Pool. Discovery, metadata and file operations run off the UI thread.
//! ADP is optional. An inactive session never changes how another drive is handled.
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
    capacities: Arc<Vec<(PathBuf, u64, u64)>>,
}

static ACTIVE: RwLock<Option<Connection>> = RwLock::new(None);
const QUICK: Duration = Duration::from_secs(3);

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

pub(crate) fn call(method: &str, params: &Value, timeout: Duration) -> io::Result<Value> {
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
                add(Path::new(root).join("@Accounts").join(name), a);
            }
        }
    }
    Ok((
        Connection {
            letter,
            session,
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
    let (conn, status) = match discover() {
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
    let variant = if status["demo"] == true {
        " · Lab"
    } else {
        ""
    };
    places.push(Place {
        label: format!("Arke Drive Pool{variant} ({letter}:)"),
        path: root.clone(),
        kind: PlaceKind::Cloud,
    });
    if let Some(accounts) = status["accounts"].as_array() {
        for row in accounts {
            if let Some(alias) = row["alias"].as_str() {
                places.push(Place {
                    label: format!("Google Drive · {alias}"),
                    path: root.join("@Accounts").join(alias),
                    kind: PlaceKind::Cloud,
                });
            }
        }
    }
    *ACTIVE.write() = Some(conn);
    Some(letter)
}

pub(crate) fn scan(dir: &Path) -> CloudScan {
    let mut scan = CloudScan {
        sync_root: true,
        ..CloudScan::default()
    };
    match call("directory.states", &json!({"path":dir}), QUICK) {
        Ok(Value::Array(rows)) => {
            for row in rows {
                if let Some(name) = row["name"].as_str() {
                    let into = match row["state"].as_str() {
                        Some("conflict" | "error" | "blocked" | "failed") => &mut scan.not_synced,
                        _ => &mut scan.syncing,
                    };
                    into.push(Arc::from(name));
                }
            }
        }
        Ok(_) => log::warn!("ADP returned invalid folder states"),
        Err(e) => log::warn!("ADP folder status: {e}"),
    }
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
                "hits":hits.iter().map(|h|json!({"path":h.path,"size":h.size,"attributes":h.attributes()})).collect::<Vec<_>>()})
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
