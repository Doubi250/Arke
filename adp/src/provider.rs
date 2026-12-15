//! Provider contract shared by the real API and the local, persistent lab.
use crate::model::*;
use anyhow::{Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub fn hash_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub const SHORTCUT: &str = "application/vnd.google-apps.shortcut";

/// On-demand metadata only. Target resource keys must not enter the index,
/// debug output, persisted tickets or the desktop IPC response.
pub struct LinkInfo {
    pub file: Remote,
    pub target: String,
    pub target_key: String,
    pub shared: bool,
}

pub struct Page<T> {
    pub rows: Vec<T>,
    pub next: String,
    pub cursor: String,
}
pub struct Change {
    pub id: String,
    pub file: Option<Remote>,
}
pub struct Quota {
    pub capacity: u64,
    pub used: u64,
    pub drive: Option<u64>,
    pub trash: Option<u64>,
}
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Target {
    pub alias: String,
    pub id: String,
    pub existing: bool,
    pub name: String,
    pub parent: String,
    pub pool: String,
    pub node: String,
    pub version: String,
    pub directory: bool,
}
impl Target {
    pub fn check(&self, file: &Remote) -> Result<()> {
        ensure!(
            file.id == self.id && !file.trashed && file.can_write(true),
            "permission denied on destination"
        );
        ensure!(
            file.matches_version(&self.version),
            "conflict: remote version changed"
        );
        Ok(())
    }
}
pub type Progress<'a> = dyn Fn(&str, u64) -> Result<()> + Send + Sync + 'a;
pub trait Drive: Send + Sync {
    fn auth(&self) -> Option<&crate::auth::Auth> {
        None
    }
    fn full_scope(&self, _alias: &str) -> Result<bool> {
        Ok(true)
    }
    fn verify_member(&self, _alias: &str, _subject: &str) -> Result<String> {
        Ok(String::new())
    }
    fn personal_root(&self, _alias: &str) -> Result<String> {
        Ok("root".into())
    }
    fn quota(&self, a: &str) -> Result<Quota>;
    fn generate(&self, a: &str) -> Result<String>;
    fn shortcut_id(&self, alias: &str) -> Result<String>;
    fn shortcut_info(&self, alias: &str, remote: &str, key: &str) -> Result<Option<LinkInfo>>;
    fn create_shortcut(&self, dest: &Target, original: &str) -> Result<()>;
    fn permission_digest(&self, alias: &str, remote: &str) -> Result<String>;
    fn start(&self, a: &str) -> Result<String>;
    fn files(&self, a: &str, page: &str, query: &str) -> Result<Page<Remote>>;
    fn changes(&self, a: &str, cursor: &str) -> Result<Page<Change>>;
    fn stat(&self, a: &str, id: &str) -> Result<Option<Remote>>;
    fn range(&self, a: &str, id: &str, offset: u64, size: u64) -> Result<Vec<u8>>;
    fn download_metrics(&self) -> Option<serde_json::Value> {
        None
    }
    fn sequential(&self, _a: &str, _object: &Remote) -> Result<Option<crate::media::Media>> {
        Ok(None)
    }
    fn download_full(&self, a: &str, object: &Remote, out: &mut File) -> Result<()> {
        for offset in (0..object.size()).step_by(BLOCK as usize) {
            out.write_all(&self.range(
                a,
                &object.id,
                offset,
                BLOCK.min(object.size() - offset),
            )?)?;
        }
        Ok(())
    }
    fn put(
        &self,
        t: &Target,
        body: Option<&Path>,
        session: &str,
        progress: &Progress,
    ) -> Result<Remote>;
    fn trash(&self, a: &str, id: &str, trash: bool) -> Result<Remote>;
    fn thumbnail(&self, _a: &str, _id: &str) -> Result<Vec<u8>> {
        bail!("no thumbnail")
    }
    fn export(&self, _a: &str, _id: &str, _mime: &str) -> Result<Vec<u8>> {
        bail!("no export available")
    }
    fn revisions(&self, _a: &str, _id: &str) -> Result<serde_json::Value> {
        bail!("no revision history")
    }
    fn revision_info(&self, a: &str, remote: &str, rev: &str) -> Result<serde_json::Value> {
        self.revisions(a, remote)?
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == rev))
            .cloned()
            .ok_or_else(crate::db::missing)
    }
    fn revision(&self, _a: &str, _id: &str, _rev: &str, _out: &mut File) -> Result<()> {
        bail!("no old revision")
    }
    fn copy(&self, _a: &str, _source: &str, _t: &Target) -> Result<Remote> {
        bail!("provider copy unavailable")
    }
}

pub fn fields(t: &Target) -> std::collections::HashMap<String, String> {
    if t.pool.is_empty() && t.node.is_empty() {
        return Default::default();
    }
    [
        ("adp", t.pool.clone()),
        ("node", t.node.clone()),
        ("member", stable(&format!("{}:{}", t.pool, t.alias))),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

/// Fully local test provider. A separate database simulates independently changing remote state.
pub struct Lab {
    pub base: PathBuf,
    db: Mutex<Connection>,
}
impl Lab {
    pub fn new(root: &Path) -> Result<Self> {
        let base = root.join("lab-drive");
        fs::create_dir_all(&base)?;
        let db = Connection::open(base.join("remote.db"))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY AUTOINCREMENT,a TEXT,id TEXT,meta TEXT);
            CREATE INDEX IF NOT EXISTS versions ON events(a,id,seq);
            CREATE TABLE IF NOT EXISTS limits(a TEXT PRIMARY KEY,cap INTEGER);
            CREATE TABLE IF NOT EXISTS faults(a TEXT PRIMARY KEY,msg TEXT);")?;
        Ok(Self {
            base,
            db: Mutex::new(db),
        })
    }
    pub fn set_limit(&self, a: &str, cap: u64) -> Result<()> {
        self.db.lock().execute(
            "INSERT OR REPLACE INTO limits VALUES(?,?)",
            params![a, cap as i64],
        )?;
        Ok(())
    }
    pub fn fault(&self, a: &str, msg: &str) -> Result<()> {
        self.db
            .lock()
            .execute("INSERT OR REPLACE INTO faults VALUES(?,?)", params![a, msg])?;
        Ok(())
    }
    fn check(&self, a: &str) -> Result<()> {
        if let Some(s) = self
            .db
            .lock()
            .query_row("SELECT msg FROM faults WHERE a=?", [a], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            && !s.is_empty()
            && !matches!(s.as_str(), "after-commit" | "between-pages")
        {
            bail!("{s}")
        }
        Ok(())
    }
    pub fn external(&self, a: &str, mut o: Remote) -> Result<Remote> {
        if o.id.is_empty() {
            o.id = uuid()
        }
        self.store(a, o, None)
    }
    fn store(&self, a: &str, mut obj: Remote, body: Option<&Path>) -> Result<Remote> {
        let mut c = self.db.lock();
        let tx = c.transaction()?;
        let last: i64 =
            tx.query_row("SELECT COALESCE(max(seq),0) FROM events", [], |r| r.get(0))?;
        let prev = self
            .base
            .join(stable(&format!("{a}:{}:{}", obj.id, obj.version)));
        obj.version = (last + 1).to_string();
        obj.modified_time = jiff::Timestamp::now().to_string();
        if obj.created_time.is_empty() {
            obj.created_time = obj.modified_time.clone()
        }
        let dest = self
            .base
            .join(stable(&format!("{a}:{}:{}", obj.id, obj.version)));
        if let Some(p) = body {
            fs::copy(p, &dest)?;
            obj.size = Some(dest.metadata()?.len().to_string());
            obj.sha256_checksum = hash_file(&dest)?;
        } else if prev.exists() {
            fs::copy(prev, dest)?;
        }
        tx.execute(
            "INSERT INTO events(a,id,meta) VALUES(?,?,?)",
            params![a, obj.id, serde_json::to_string(&obj)?],
        )?;
        tx.commit()?;
        Ok(obj)
    }
}
impl Drive for Lab {
    fn quota(&self, a: &str) -> Result<Quota> {
        self.check(a)?;
        let capacity = self
            .db
            .lock()
            .query_row("SELECT cap FROM limits WHERE a=?", [a], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .map(|v| v as u64)
            .unwrap_or(5 * 1024 * GIB);
        let used = self.files(a, "", "")?.rows.iter().map(Remote::size).sum();
        Ok(Quota {
            capacity,
            used,
            drive: Some(used),
            trash: Some(0),
        })
    }
    fn start(&self, a: &str) -> Result<String> {
        self.check(a)?;
        Ok(self
            .db
            .lock()
            .query_row(
                "SELECT COALESCE(max(seq),0) FROM events WHERE a=?",
                [a],
                |r| r.get::<_, i64>(0),
            )?
            .to_string())
    }
    fn generate(&self, a: &str) -> Result<String> {
        self.check(a)?;
        Ok(uuid())
    }
    fn files(&self, a: &str, _page: &str, q: &str) -> Result<Page<Remote>> {
        self.check(a)?;
        let mut rows: Vec<Remote> = crate::db::many(
            &self.db.lock(),
            "SELECT meta FROM events WHERE seq IN (SELECT MAX(seq) FROM events WHERE a=? GROUP BY id) ORDER BY seq",
            [a],
        )?;
        if q.starts_with("trashed=false") {
            rows.retain(|o| !o.trashed);
        }
        if let Some((prefix, _)) = q.split_once("' in parents")
            && let Some((_, id)) = prefix.rsplit_once('\'')
        {
            rows.retain(|o| o.parent() == id);
        }
        if let Some(term) = q
            .strip_prefix("trashed=false and fullText contains '")
            .and_then(|s| s.strip_suffix('\''))
        {
            let term = term
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .unwrap_or(term)
                .replace("\\'", "'")
                .replace("\\\\", "\\");
            rows.retain(|o| lower(&o.name).contains(&lower(&term)));
        } else if !q.is_empty() && !q.starts_with("trashed=") {
            rows.retain(|o| lower(&o.name).contains(&lower(q)))
        }
        let mut next = String::new();
        if _page == "last-snapshot-page" {
            rows.clear();
            self.external(
                a,
                Remote {
                    name: "arrived-between-pages.txt".into(),
                    parents: vec!["root".into()],
                    ..Default::default()
                },
            )?;
        } else if q == "trashed=false"
            && self
                .db
                .lock()
                .execute("DELETE FROM faults WHERE a=? AND msg='between-pages'", [a])?
                > 0
        {
            next = "last-snapshot-page".into();
        }
        Ok(Page {
            rows,
            next,
            cursor: String::new(),
        })
    }
    fn changes(&self, a: &str, cursor: &str) -> Result<Page<Change>> {
        let end = self.start(a)?;
        let rows: Vec<Remote> = crate::db::many(
            &self.db.lock(),
            "SELECT meta FROM events WHERE a=? AND seq>? AND seq<=? ORDER BY seq",
            params![a, cursor.parse::<i64>()?, end.parse::<i64>()?],
        )?;
        Ok(Page {
            rows: rows
                .into_iter()
                .map(|f| Change {
                    id: f.id.clone(),
                    file: Some(f),
                })
                .collect(),
            next: String::new(),
            cursor: end,
        })
    }
    fn shortcut_id(&self, alias: &str) -> Result<String> {
        self.generate(alias)
    }
    fn shortcut_info(&self, alias: &str, remote: &str, _: &str) -> Result<Option<LinkInfo>> {
        let mut file = self.stat(alias, remote)?;
        if file.is_none() && remote == "root" {
            file = Some(Remote {
                id: remote.into(),
                mime_type: FOLDER.into(),
                owned_by_me: true,
                is_app_authorized: true,
                capabilities: Caps {
                    can_edit: true,
                    can_add_children: true,
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        Ok(file.map(|file| LinkInfo {
            target: file.property("lab_target").into(),
            target_key: String::new(),
            shared: file.property("lab_shared") == "1",
            file,
        }))
    }
    fn permission_digest(&self, alias: &str, remote: &str) -> Result<String> {
        Ok(stable(&format!("{alias}:{remote}")))
    }
    fn create_shortcut(&self, dest: &Target, original: &str) -> Result<()> {
        ensure!(
            self.stat(&dest.alias, &dest.id)?.is_none(),
            "conflict: shortcut already exists"
        );
        self.store(
            &dest.alias,
            Remote {
                id: dest.id.clone(),
                name: dest.name.clone(),
                parents: vec![dest.parent.clone()],
                mime_type: SHORTCUT.into(),
                owned_by_me: true,
                is_app_authorized: true,
                app_properties: [("lab_target".into(), original.into())].into(),
                web_view_link: format!("https://drive.google.com/open?id={}", dest.id),
                capabilities: Caps {
                    can_trash: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        )?;
        if self.db.lock().execute(
            "DELETE FROM faults WHERE a=? AND msg='after-commit'",
            [&dest.alias],
        )? > 0
        {
            bail!("remote: simulated lost shortcut acknowledgement")
        }
        Ok(())
    }
    fn stat(&self, a: &str, id: &str) -> Result<Option<Remote>> {
        self.check(a)?;
        Ok(crate::db::many(
            &self.db.lock(),
            "SELECT meta FROM events WHERE a=? AND id=? ORDER BY seq DESC LIMIT 1",
            params![a, id],
        )?
        .pop())
    }
    fn range(&self, a: &str, id: &str, offset: u64, size: u64) -> Result<Vec<u8>> {
        let o = self.stat(a, id)?.ok_or_else(crate::db::missing)?;
        let mut f = File::open(self.base.join(stable(&format!("{a}:{id}:{}", o.version))))?;
        crate::traffic::ranges(offset, size, |offset, size| {
            f.seek(SeekFrom::Start(offset))?;
            let mut out = vec![0; size as usize];
            f.read_exact(&mut out)?;
            crate::traffic::record(false, size);
            Ok(out)
        })
    }
    fn put(
        &self,
        t: &Target,
        body: Option<&Path>,
        _session: &str,
        progress: &Progress,
    ) -> Result<Remote> {
        let mut o = match self.stat(&t.alias, &t.id)? {
            Some(v) if t.existing => {
                t.check(&v)?;
                v
            }
            Some(v) => {
                ensure!(v.property("node") == t.node, "conflict: existing ID");
                return Ok(v);
            }
            None if t.existing => bail!("conflict: missing file"),
            None => Remote {
                id: t.id.clone(),
                mime_type: if t.directory {
                    FOLDER
                } else {
                    "application/octet-stream"
                }
                .into(),
                owned_by_me: true,
                is_app_authorized: true,
                capabilities: Caps {
                    can_download: true,
                    can_edit: true,
                    can_add_children: true,
                    can_modify_content: true,
                    can_trash: true,
                    can_move_item_within_drive: true,
                    can_rename: true,
                    can_copy: true,
                },
                ..Default::default()
            },
        };
        o.app_properties = fields(t);
        o.name = t.name.clone();
        o.parents = vec![t.parent.clone()];
        if let Some(path) = body {
            let mut left = path.metadata()?.len();
            while left > 0 {
                let bytes = left.min(64 * 1024);
                crate::traffic::charge(true, bytes)?;
                crate::traffic::record(true, bytes);
                left -= bytes;
                #[cfg(test)]
                crate::transfer::stop_after("upload");
            }
        }
        let v = self.store(&t.alias, o, body)?;
        if self.db.lock().execute(
            "DELETE FROM faults WHERE a=? AND msg='after-commit'",
            [&t.alias],
        )? > 0
        {
            bail!("remote: simulated lost upload acknowledgement")
        }
        progress("", v.size())?;
        Ok(v)
    }
    fn trash(&self, a: &str, id: &str, trash: bool) -> Result<Remote> {
        let mut v = self.stat(a, id)?.ok_or_else(crate::db::missing)?;
        v.trashed = trash;
        self.store(a, v, None)
    }
    fn revisions(&self, a: &str, id: &str) -> Result<serde_json::Value> {
        let rows: Vec<Remote> = crate::db::many(
            &self.db.lock(),
            "SELECT meta FROM events WHERE a=? AND id=? ORDER BY seq DESC",
            params![a, id],
        )?;
        Ok(serde_json::json!(rows.into_iter().map(|r|serde_json::json!({"id":r.version,"size":r.size,"modifiedTime":r.modified_time,"keepForever":true,"sha256Checksum":r.sha256_checksum})).collect::<Vec<_>>()))
    }
    fn revision(&self, a: &str, id: &str, rev: &str, out: &mut File) -> Result<()> {
        let mut f = File::open(self.base.join(stable(&format!("{a}:{id}:{rev}"))))?;
        std::io::copy(&mut f, out)?;
        out.flush()?;
        Ok(())
    }
}
