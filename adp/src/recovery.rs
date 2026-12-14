//! Private crash recovery and portable, credential-free topology manifests.
//! Neither flow can create, trash or modify an object in Google Drive.
use crate::{
    db,
    engine::{Engine, persist},
    model::*,
    security::crypt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct Members {
    pool: String,
    accounts: Vec<Account>,
    #[serde(default)]
    retained: Vec<(String, String)>,
}
#[derive(Serialize, Deserialize)]
struct Member {
    alias: String,
    fingerprint: String,
    root: String,
    primary: bool,
}
#[derive(Serialize, Deserialize)]
struct Directory {
    node: String,
    path: String,
    preferred: String,
    bindings: Vec<(String, String)>,
}
#[derive(Serialize, Deserialize)]
struct Snapshot {
    id: String,
    node: String,
    created: i64,
    sha256: String,
}
#[derive(Serialize, Deserialize)]
struct Application {
    id: String,
    mode: String,
    cloud: String,
    revision: i64,
}
#[derive(Serialize, Deserialize)]
struct Topology {
    format: u32,
    pool: String,
    created: i64,
    drive: char,
    cache_max: u64,
    thumbnails_max: u64,
    min_free: u64,
    members: Vec<Member>,
    directories: Vec<Directory>,
    snapshots: Vec<Snapshot>,
    managed_files: i64,
    #[serde(default)]
    applications: Vec<Application>,
}
fn managed(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM nodes WHERE deleted=0 AND dir=0 AND key NOT LIKE '/@accounts/%'",
        [],
        |r| r.get(0),
    )?)
}
fn fingerprint(a: &Account) -> String {
    stable(&format!("membership:{}:{}", a.root, a.sub))
}
impl Engine {
    /// Local DPAPI-protected account map survives loss of pool.db. Never export
    /// OAuth credentials, Drive cursors or upload URLs to a portable manifest.
    pub(crate) fn save_members(&self, c: &Connection) -> Result<()> {
        let mut accounts = db::accounts(c)?;
        for a in &mut accounts {
            a.cursor.clear();
            a.message.clear();
            a.reserved = 0;
            a.checked = 0;
        }
        let members = Members {
            pool: self.config().pool.clone(),
            accounts,
            retained: c
                .prepare("SELECT account,remote FROM retained")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?,
        };
        persist(
            &self.home.join("members.dpapi"),
            &crypt(&serde_json::to_vec(&members)?, true)?,
        )
    }
    fn load_members(&self) -> Result<()> {
        let _registration = self.registration.lock();
        if !db::accounts(&self.db.lock())?.is_empty() {
            return Ok(());
        }
        let file = self.home.join("members.dpapi");
        let data = fs::read(&file)
            .context("no saved membership, sign in to the original accounts first")?;
        let members: Members = serde_json::from_slice(&crypt(&data, false)?)?;
        ensure!(
            members.pool == self.config().pool,
            "account map belongs to a different pool"
        );
        ensure!(
            fs::read_dir(self.config().cache.join("dirty"))?
                .next()
                .is_none(),
            "pending local data found without its log. Preserve this profile and recover its SQLite backup first"
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        for (alias, id) in members.retained {
            tx.execute(
                "INSERT OR IGNORE INTO retained VALUES(?,?)",
                params![alias, id],
            )?;
        }
        for a in members.accounts {
            db::put_account(&tx, &a)?;
            db::bind(&tx, ROOT, &a.alias, &a.root)?;
            db::save(&tx, &source_root(&a))?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn backup_index(&self) -> Result<PathBuf> {
        let directory = self.home.join("metadata");
        let c = Connection::open_with_flags(
            directory.join("pool.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let temp = tempfile::NamedTempFile::new_in(&directory)?.into_temp_path();
        c.backup(rusqlite::MAIN_DB, &temp, None)?;
        let copy = Connection::open_with_flags(&temp, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let check: String = copy.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "invalid backup: {check}");
        drop(copy);
        let target = directory.join("pre-rebuild.db");
        temp.persist(&target)?;
        Ok(target)
    }
    pub(crate) fn prepare_rebuild(&self) -> Result<()> {
        ensure!(self.online(), "offline");
        if db::accounts(&self.db.lock())?.is_empty() {
            self.load_members()?;
        } else {
            self.backup_index()?;
        }
        Ok(())
    }
    pub fn export_map(&self, to: &Path) -> Result<Value> {
        let c = self.db.lock();
        let members = db::accounts(&c)?
            .iter()
            .map(|a| Member {
                alias: a.alias.clone(),
                fingerprint: fingerprint(a),
                root: a.root.clone(),
                primary: a.primary,
            })
            .collect();
        let mut directories = vec![];
        for n in db::many::<Node>(
            &c,
            "SELECT data FROM nodes WHERE dir=1 AND deleted=0 ORDER BY key",
            [],
        )? {
            if source(&n.path) || n.path == "/" {
                continue;
            }
            let bindings = db::bindings(&c, &n.id)?;
            directories.push(Directory {
                node: n.id,
                path: n.path,
                preferred: n.account,
                bindings,
            });
        }
        let snapshots=c.prepare("SELECT snapshots.id,node,created,sha256 FROM snapshots JOIN nodes ON node=nodes.id WHERE deleted=0 AND state='clean'")?
             .query_map([],|row|Ok(Snapshot{id:row.get(0)?, node:row.get(1)?,created:row.get(2)?,sha256:row.get(3)?}))?
             .collect::<rusqlite::Result<_>>()?;
        let applications=c.prepare("SELECT r.id,r.mode,json_extract(n.data,'$.path'),r.revision FROM app_roots r JOIN nodes n ON n.id=r.node WHERE n.deleted=0")?
            .query_map([],|r|Ok(Application{id:r.get(0)?,mode:r.get(1)?,cloud:r.get(2)?,revision:r.get(3)?}))?
            .collect::<rusqlite::Result<_>>()?;
        let m = Topology {
            format: 1,
            pool: self.config().pool.clone(),
            created: now(),
            drive: self.config().letter,
            cache_max: self.config().cache_max,
            thumbnails_max: self.config().thumbnails_max,
            min_free: self.config().min_free,
            members,
            directories,
            snapshots,
            managed_files: managed(&c)?,
            applications,
        };
        drop(c);
        let mut temp = tempfile::NamedTempFile::new_in(to.parent().context("missing parent")?)?;
        serde_json::to_writer_pretty(&mut temp, &m)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(to)?;
        Ok(
            json!({"path":to,"pool":m.pool,"directories":m.directories.len(),"files":m.managed_files,"snapshots":m.snapshots.len()}),
        )
    }
    pub fn reconcile_map(&self, from: &Path, apply: bool) -> Result<Value> {
        let map: Topology =
            serde_json::from_reader(std::io::BufReader::new(fs::File::open(from)?))?;
        ensure!(
            map.format == 1 && map.pool == self.config().pool,
            "mismatched recovery manifest"
        );
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        for member in &map.members {
            let a = db::account(&tx, &member.alias)?;
            ensure!(
                a.root == member.root && fingerprint(&a) == member.fingerprint,
                "identity mismatch for {}",
                member.alias
            );
        }
        let mut matched = 0;
        let mut skipped = vec![];
        for dir in &map.directories {
            if let Some(mut current) = db::get(&tx, &dir.node)?
                && current.dir
                && !current.deleted
                && !source(&current.path)
                && current.state == "clean"
                && db::bindings(&tx, &dir.node)? == dir.bindings
                && map.members.iter().any(|a| a.alias == dir.preferred)
            {
                matched += 1;
                if apply {
                    current.account = dir.preferred.clone();
                    db::save(&tx, &current)?;
                }
            } else {
                skipped.push(&dir.path);
            }
        }
        let mut snapshots = 0;
        for s in &map.snapshots {
            if let Some(n) = db::get(&tx, &s.node)?
                && !n.deleted
                && n.state == "clean"
                && !source(&n.path)
                && let Some(o) = db::object(&tx, &n.account, &n.remote)?
                && !s.sha256.is_empty()
                && s.sha256 == o.sha256_checksum
            {
                uuid::Uuid::parse_str(&s.id)?;
                snapshots += 1;
                if apply {
                    tx.execute(
                        "INSERT OR IGNORE INTO snapshots VALUES(?,?,?,?)",
                        params![s.id, s.node, s.created, s.sha256],
                    )?;
                }
            }
        }
        let files = managed(&tx)?;
        tx.commit()?;
        Ok(
            json!({"applied":apply,"directories":matched,"skipped":skipped,"snapshots":snapshots,
            "expected_snapshots":map.snapshots.len(),"files":files,"expected_files":map.managed_files,
            "choose_local_folders":map.applications}),
        )
    }
}

pub(crate) fn source_root(a: &Account) -> Node {
    let mut n = Node::new(&child(SOURCES, &a.alias), true);
    n.id = stable(&format!("source-root:{}", a.sub));
    n.readonly = true;
    n.account = a.alias.clone();
    n
}
