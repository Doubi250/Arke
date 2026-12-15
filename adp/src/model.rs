//! Logical identity, Win32 naming and account placement rules.
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = MIB * 1024;
pub const BLOCK: u64 = 8 * MIB;
pub const SOURCES: &str = "/@Accounts";
pub const ROOT: &str = "00000000-0000-0000-0000-000000000000";
pub const ACCOUNTS: &str = "00000000-0000-0000-0000-000000000001";
pub const FOLDER: &str = "application/vnd.google-apps.folder";

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn uuid() -> String {
    Uuid::new_v4().to_string()
}
pub fn stable(key: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes()).to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Access {
    pub sid: String,
    #[serde(default)]
    pub write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub revision: u64,
    pub volume_name: String,
    pub mount_type: String,
    pub icon: String,
    pub access: Vec<Access>,
    pub placement: String,
    pub write_mode: String,
    pub cleanup: String,
    pub auto_mount: bool,
    pub show_accounts: bool,
    pub show_starred: bool,
    pub show_recent: bool,
    pub show_offline: bool,
    pub show_transfers: bool,
    pub show_trash: bool,
    pub letter: char,
    pub cache: PathBuf,
    pub cache_max: u64,
    pub thumbnails_max: u64,
    pub min_free: u64,
    pub settle_ms: i64,
    pub pool: String,
    pub demo: bool,
}
impl Default for Config {
    fn default() -> Self {
        let mut cache = data_home().join("cache");
        if Path::new("D:\\").exists() {
            cache = PathBuf::from(r"D:\Cache\ArkeDrivePool")
                .join(stable(&data_home().to_string_lossy()));
        }
        Self {
            letter: 'G',
            revision: 1,
            volume_name: "Google Drive".into(),
            mount_type: "disk".into(),
            icon: "cloud".into(),
            access: vec![],
            placement: "primary".into(),
            write_mode: "local".into(),
            cleanup: "lru".into(),
            auto_mount: true,
            show_accounts: false,
            show_starred: true,
            show_recent: true,
            show_offline: true,
            show_transfers: true,
            show_trash: true,
            cache,
            cache_max: 80 * GIB,
            thumbnails_max: 2 * GIB,
            min_free: 40 * GIB,
            settle_ms: 3000,
            pool: uuid(),
            demo: false,
        }
    }
}
pub fn data_home() -> PathBuf {
    arke_adp_client::home().expect("LOCALAPPDATA")
}
impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.letter.is_ascii_uppercase() && self.letter >= 'D',
            "choose a drive letter from D to Z"
        );
        ensure!(
            self.cache.is_absolute()
                && !self
                    .cache
                    .to_string_lossy()
                    .to_uppercase()
                    .starts_with(&format!("{}:", self.letter)),
            "cache must be outside the mounted volume"
        );
        ensure!(
            matches!(self.mount_type.as_str(), "disk" | "network"),
            "mount_type: disk or network"
        );
        ensure!(
            matches!(self.icon.as_str(), "cloud" | "drive" | "system"),
            "unknown icon"
        );
        ensure!(
            valid(&self.volume_name)
                && self.volume_name.encode_utf16().count() <= 32
                && self.volume_name.trim() == self.volume_name,
            "invalid volume label (1–32 characters)"
        );
        ensure!(
            matches!(self.placement.as_str(), "primary" | "free" | "balanced"),
            "unknown placement"
        );
        ensure!(
            matches!(self.write_mode.as_str(), "local" | "cloud"),
            "unknown write mode"
        );
        ensure!(
            matches!(self.cleanup.as_str(), "lru" | "week" | "month" | "manual"),
            "unknown cleanup policy"
        );
        for (i, grant) in self.access.iter().enumerate() {
            crate::security::grant_sid(&grant.sid)?;
            ensure!(
                !self.access[..i].iter().any(|g| g.sid == grant.sid),
                "duplicate Windows account"
            );
        }
        Uuid::parse_str(&self.pool)?;
        ensure!(self.settle_ms >= 0, "invalid settle_ms");
        Ok(())
    }
    pub fn path(&self, input: &str) -> Result<String> {
        let value = input.replace('\\', "/");
        let tail = if value.as_bytes().get(1) == Some(&b':') {
            ensure!(
                value
                    .to_ascii_uppercase()
                    .starts_with(&format!("{}:", self.letter)),
                "not on the pool volume"
            );
            &value[2..]
        } else {
            &value
        };
        let tail = tail.trim_matches('/');
        if tail.is_empty() {
            return Ok("/".into());
        }
        for n in tail.split('/') {
            ensure!(valid(n), "unsupported Windows component: {n:?}");
        }
        Ok(format!("/{tail}"))
    }
    pub fn windows_path(&self, path: &str) -> String {
        format!("{}:{}", self.letter, path.replace('/', "\\"))
    }
}

pub fn valid(s: &str) -> bool {
    !s.is_empty()
        && !s.ends_with([' ', '.'])
        && s.encode_utf16().count() <= 255
        && !s.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        && !device(s)
}
fn device(s: &str) -> bool {
    let stem = s
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.starts_with("LPT") || stem.starts_with("COM"))
        && matches!(
            stem.get(3..),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
}
pub fn parent(p: &str) -> &str {
    match p.rsplit_once('/') {
        Some((v, _)) if !v.is_empty() => v,
        _ => "/",
    }
}
pub fn leaf(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}
pub fn child(p: &str, n: &str) -> String {
    format!("{}/{n}", p.trim_end_matches('/'))
}
pub fn lower(p: &str) -> String {
    p.to_lowercase()
}
pub fn under(path: &str, root: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|p| p.starts_with('/'))
}
pub fn source(path: &str) -> bool {
    under(&lower(path), "/@accounts")
}
pub fn numbered(name: &str, k: usize) -> String {
    let (stem, ext) = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= 32)
        .map(|i| name.split_at(i))
        .unwrap_or((name, ""));
    let tail = format!(" ({k}){ext}");
    let mut head = stem.to_owned();
    while head.encode_utf16().count() + tail.encode_utf16().count() > 255 {
        head.pop();
    }
    head + &tail
}
pub fn suffix(s: &str, tag: &str) -> String {
    let (stem, ext) = s
        .rfind('.')
        .filter(|i| *i > 0 && s.len() - i <= 32)
        .map(|i| s.split_at(i))
        .unwrap_or((s, ""));
    let mut part = stem.to_string();
    let tail = format!(" [{tag}]{ext}");
    while part.encode_utf16().count() + tail.encode_utf16().count() > 255 {
        part.pop();
    }
    part + &tail
}
/// Preserve the remote name in the catalog. Escape names that Win32 cannot represent.
pub fn display(name: &str, id: &str) -> String {
    if valid(name) {
        return name.to_string();
    }
    let mut out = String::new();
    for (i, c) in name.char_indices() {
        if c < ' '
            || r#"<>:"/\|?*%"#.contains(c)
            || (i + c.len_utf8() == name.len() && matches!(c, ' ' | '.'))
            || (i == 0 && device(name))
        {
            out.push_str(&format!("%{:02X}", c as u32));
        } else {
            out.push(c)
        }
    }
    if out.is_empty() || out.encode_utf16().count() > 255 {
        suffix(&out, &stable(id)[..8])
    } else {
        out
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub display_alias: String,
    #[serde(default)]
    pub full_scope: bool,
    #[serde(default)]
    pub personal_root: String,
    #[serde(default)]
    pub reserve_bytes: Option<u64>,
    #[serde(default)]
    pub reserve_percent: Option<u8>,
    pub alias: String,
    pub sub: String,
    #[serde(default)]
    pub email: String,
    pub root: String,
    pub primary: bool,
    /// Independent of transient health, so a network error can never undo a read-only setting.
    #[serde(default)]
    pub policy: String,
    pub status: String,
    pub capacity: u64,
    pub used: u64,
    pub reserved: u64,
    pub checked: i64,
    pub cursor: String,
    #[serde(default)]
    pub limited_until: i64,
    #[serde(default)]
    pub failures: u8,
    pub message: String,
}
impl Account {
    pub fn label(&self) -> &str {
        if self.display_alias.is_empty() {
            &self.alias
        } else {
            &self.display_alias
        }
    }
    pub fn reserve(&self) -> u64 {
        if let Some(bytes) = self.reserve_bytes {
            return bytes;
        }
        if let Some(percent) = self.reserve_percent {
            return ((self.capacity as u128 * percent as u128) / 100) as u64;
        }
        (self.capacity / 50).clamp(256 * MIB, 20 * GIB)
    }
    pub fn available(&self) -> u64 {
        self.capacity
            .saturating_sub(self.used)
            .saturating_sub(self.reserved)
            .saturating_sub(self.reserve())
    }
    pub fn writable(&self) -> bool {
        self.policy.is_empty() && matches!(self.status.as_str(), "ready" | "low")
    }
    pub fn rate_limited(&self) -> bool {
        self.status == "limited" && self.limited_until > now()
    }
    pub fn health(&mut self, status: &str, message: &str) {
        if status == "limited" {
            let base = 5000i64 << self.failures.min(6);
            self.limited_until = now() + (base + rand::random_range(0..1500)).min(300000);
            self.failures = self.failures.saturating_add(1);
        } else {
            self.limited_until = 0;
            self.failures = 0;
        }
        self.status = status.into();
        self.message = message.into();
    }
    pub fn active(&self) -> bool {
        !self.rate_limited()
            && self.policy != "paused"
            && !matches!(self.status.as_str(), "paused" | "auth" | "disabled")
    }
    pub fn changes_allowed(&self) -> bool {
        !matches!(self.policy.as_str(), "paused" | "readonly")
            && !matches!(self.status.as_str(), "paused" | "readonly" | "disabled")
    }
    pub fn mode(&self) -> &str {
        if self.policy.is_empty() || self.status == "auth" {
            &self.status
        } else {
            &self.policy
        }
    }
    pub fn eligible(&self) -> bool {
        self.writable() && self.checked > now() - 1_800_000
    }
}
pub fn choose<'a>(accounts: &'a [Account], affinity: &str, bytes: u64) -> Result<&'a Account> {
    choose_by(accounts, affinity, bytes, "primary")
}
pub fn choose_by<'a>(
    accounts: &'a [Account],
    affinity: &str,
    bytes: u64,
    policy: &str,
) -> Result<&'a Account> {
    let find = accounts
        .iter()
        .filter(|a| a.eligible() && a.available() >= bytes)
        .max_by(|a, b| {
            (a.alias == affinity)
                .cmp(&(b.alias == affinity))
                .then_with(|| match policy {
                    "free" => a.available().cmp(&b.available()),
                    "balanced" => {
                        let after = |m: &Account| {
                            m.used.saturating_add(m.reserved).saturating_add(bytes) as u128
                        };
                        (after(b) * u128::from(a.capacity))
                            .cmp(&(after(a) * u128::from(b.capacity)))
                    }
                    _ => a
                        .primary
                        .cmp(&b.primary)
                        .then_with(|| a.available().cmp(&b.available())),
                })
                .then_with(|| a.primary.cmp(&b.primary))
                .then_with(|| b.alias.cmp(&a.alias))
        });
    match find {
        Some(a) => Ok(a),
        None => bail!("no ready account has enough free space for the entire file ({bytes} bytes)"),
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    /// Handle and queue key. A replacement may originate from a new temporary file.
    pub id: String,
    /// Stable cloud identity inherited across atomic replacements.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logical_id: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub created: i64,
    pub modified: i64,
    #[serde(default)]
    pub synced: i64,
    pub attr: u32,
    pub account: String,
    pub remote: String,
    pub version: String,
    pub state: String,
    pub readonly: bool,
    pub pinned: bool,
    pub generation: u64,
    pub deleted: bool,
    pub mime: String,
    pub link: String,
    pub message: String,
    pub updated: i64,
}
impl Node {
    pub fn new(path: &str, dir: bool) -> Self {
        let t = now();
        Self {
            id: uuid(),
            path: path.to_string(),
            dir,
            created: t,
            modified: t,
            updated: t,
            state: "clean".into(),
            ..Default::default()
        }
    }
    pub fn logical_id(&self) -> &str {
        if self.logical_id.is_empty() {
            &self.id
        } else {
            &self.logical_id
        }
    }
    pub fn name(&self) -> &str {
        leaf(&self.path)
    }
    pub fn virtual_doc(&self) -> bool {
        !self.dir && self.mime.starts_with("application/vnd.google-apps.")
    }
    pub fn shortcut(&self) -> Vec<u8> {
        let link = if [
            "https://drive.google.com/",
            "https://docs.google.com/",
            "https://sheets.google.com/",
            "https://slides.google.com/",
        ]
        .iter()
        .any(|prefix| self.link.starts_with(prefix))
            && !self.link.chars().any(char::is_control)
        {
            self.link.as_str()
        } else {
            "https://drive.google.com/"
        };
        format!("[InternetShortcut]\r\nURL={link}\r\n").into_bytes()
    }
    pub fn writeable(&self) -> Result<()> {
        ensure!(
            !self.readonly && !source(&self.path) && !self.deleted && self.path != "/",
            std::io::Error::from(std::io::ErrorKind::PermissionDenied)
        );
        Ok(())
    }
    pub fn mark(&mut self, state: &str) {
        self.generation += 1;
        self.updated = now();
        self.message.clear();
        self.state = state.into();
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Caps {
    pub can_edit: bool,
    pub can_modify_content: bool,
    pub can_trash: bool,
    pub can_download: bool,
    pub can_add_children: bool,
    pub can_rename: bool,
    pub can_copy: bool,
    pub can_move_item_within_drive: bool,
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Remote {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: Option<String>,
    pub modified_time: String,
    pub created_time: String,
    pub version: String,
    pub parents: Vec<String>,
    pub app_properties: std::collections::HashMap<String, String>,
    pub trashed: bool,
    pub starred: bool,
    pub is_app_authorized: bool,
    pub owned_by_me: bool,
    pub web_view_link: String,
    pub head_revision_id: String,
    pub sha256_checksum: String,
    pub capabilities: Caps,
}
impl Remote {
    /// Drive can increment the server counter after upload with no visible change.
    /// For managed and pre-existing blobs include the exact revision, digest and every
    /// tracked metadata field in the cache and conflict key, excluding only that counter.
    pub fn version_key(&self) -> String {
        if self.dir()
            || self.head_revision_id.is_empty()
            || self.sha256_checksum.len() != 64
            || !self.sha256_checksum.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return self.version.clone();
        }
        let mut snapshot = serde_json::to_value(self).expect("Drive metadata is JSON");
        snapshot["version"] = serde_json::Value::Null;
        // appProperties is a map whose iteration order varies between responses.
        snapshot.sort_all_objects();
        format!(
            "revision:{}",
            crate::transfer::hex(snapshot.to_string().as_bytes())
        )
    }

    /// Nodes persisted by earlier builds still have the raw Drive counter.
    pub fn matches_version(&self, expected: &str) -> bool {
        self.version == expected || self.version_key() == expected
    }

    pub fn dir(&self) -> bool {
        self.mime_type == FOLDER
    }
    pub fn size(&self) -> u64 {
        self.size.as_ref().and_then(|s| s.parse().ok()).unwrap_or(0)
    }
    pub fn parent(&self) -> &str {
        self.parents.first().map(String::as_str).unwrap_or_default()
    }
    pub fn property(&self, key: &str) -> &str {
        self.app_properties
            .get(key)
            .map(String::as_str)
            .unwrap_or_default()
    }
    pub fn writable(&self) -> bool {
        self.can_write(false)
    }
    pub fn can_write(&self, full: bool) -> bool {
        (full || self.is_app_authorized)
            && self.owned_by_me
            && self.capabilities.can_edit
            && if self.dir() {
                self.capabilities.can_add_children
            } else {
                self.capabilities.can_modify_content
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revision_key_preserves_changes_and_legacy_counters() {
        for managed in [true, false] {
            check_revision_key(managed);
        }
    }
    fn check_revision_key(managed: bool) {
        let mut file = Remote {
            id: "id".into(),
            name: "report".into(),
            version: "12".into(),
            parents: vec!["home".into()],
            app_properties: [("adp".into(), "pool".into())].into(),
            head_revision_id: "rev-1".into(),
            sha256_checksum: "a".repeat(64),
            ..Default::default()
        };
        if !managed {
            file.app_properties.clear();
        }
        let key = file.version_key();
        // Recorded with the format-3 adp-v0.13.0-2 reader.
        assert_eq!(
            key,
            if managed {
                "revision:29f1f752ee004746db62a9dfcee0cf78a6ecd9f2235a5c37048784defe148e49"
            } else {
                "revision:cf69f21694a3cb7a566caeb7a2f7dd01b19b77e79329f024fb61d4c730d5103d"
            }
        );
        assert!(file.matches_version("12"));
        let mut later = file.clone();
        later.version = "14".into();
        assert!(later.matches_version(&key));
        assert!(!later.matches_version("12"));
        for change in [
            Remote {
                head_revision_id: "rev-2".into(),
                ..later.clone()
            },
            Remote {
                sha256_checksum: "b".repeat(64),
                ..later.clone()
            },
            Remote {
                name: "renamed".into(),
                ..later.clone()
            },
            Remote {
                parents: vec!["elsewhere".into()],
                ..later.clone()
            },
            Remote {
                trashed: true,
                ..later.clone()
            },
            Remote {
                capabilities: Caps {
                    can_edit: true,
                    ..Default::default()
                },
                ..later.clone()
            },
        ] {
            assert!(!change.matches_version(&key));
        }
        let mut folder = later.clone();
        folder.mime_type = FOLDER.to_owned();
        assert_eq!(folder.version_key(), "14");
        later.head_revision_id.clear();
        assert_eq!(later.version_key(), "14");
        let mut unknown = file;
        unknown.sha256_checksum.clear();
        assert_eq!(unknown.version_key(), "12");
    }

    #[test]
    fn unsafe_components() {
        for s in [
            "", "..", "CON", "aux.txt", "LPT9.txt", "a/b", "?\\|", "aux. ", "末尾.", "name:ads",
            "COM¹",
        ] {
            assert!(!valid(s));
            assert!(valid(&display(s, "test")));
        }
        assert!(valid("计算 📦.pdf"));
        assert_eq!(suffix("abc.pdf", "ab"), "abc [ab].pdf");
        assert!(!source("/@AccountsOther"));
        assert!(source("/@ACCOUNTS/abc"));
    }
    #[test]
    fn directory_then_primary_then_free() {
        let mut a = vec![];
        for (alias, primary, capacity) in [("A", true, 10), ("B", false, 5), ("C", false, 15)] {
            a.push(Account {
                alias: alias.into(),
                sub: alias.into(),
                root: String::new(),
                primary,
                policy: String::new(),
                email: String::new(),
                status: "ready".into(),
                limited_until: 0,
                failures: 0,
                capacity: capacity * GIB,
                used: 0,
                reserved: 0,
                checked: now(),
                cursor: String::new(),
                message: String::new(),
                ..Default::default()
            });
        }
        assert_eq!(choose(&a, "B", 1).unwrap().alias, "B");
        assert_eq!(choose(&a, "", 1).unwrap().alias, "A");
        a[0].reserved = 9 * GIB;
        assert_eq!(choose(&a, "B", 7 * GIB).unwrap().alias, "C");
        a[2].status = "auth".into();
        assert!(choose(&a, "", 7 * GIB).is_err());
    }
}
