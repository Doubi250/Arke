//! The searchable namespace and the write queue are committed in one SQLite transaction.
use crate::model::*;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub const SCHEMA: i64 = 3;

pub(crate) fn snapshot(home: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(
        home.join("metadata/pool.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    c.execute_batch("PRAGMA cache_size=-4096; BEGIN")?;
    Ok(c)
}

/// Inspect the saved index before replacing a service. This must never create
/// an empty file or run the migrations of the candidate being inspected.
pub fn inspect_schema(file: &Path) -> Result<i64> {
    let c = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version = c.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
    ensure!(version > 0, "unversioned pool index");
    let _: i64 = c.query_row("SELECT files FROM stats WHERE id=1", [], |row| row.get(0))?;
    Ok(version)
}

pub fn open(file: &Path) -> Result<Connection> {
    let c = Connection::open(file)?;
    c.busy_timeout(std::time::Duration::from_secs(8))?;
    let previous = c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
    ensure!(previous <= SCHEMA, "this database requires a newer ADP");
    if matches!(previous, 1 | 2) {
        // A pre-v3 service must not open a working set containing a frozen
        // generation. Capture committed WAL contents before changing format.
        let folder = file.parent().context("missing database folder")?;
        let temp = tempfile::NamedTempFile::new_in(folder)?.into_temp_path();
        c.backup(rusqlite::MAIN_DB, &temp, None)?;
        let copy = Connection::open_with_flags(&temp, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let check: String = copy.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "pre-upgrade database check: {check}");
        drop(copy);
        temp.persist_noclobber(folder.join(format!("before-v3-{}.db", uuid())))?;
    }
    c.execute_batch(r#"
        PRAGMA journal_mode=WAL;
        PRAGMA synchronous=FULL;
        PRAGMA foreign_keys=ON;
        PRAGMA cache_size=-32768;
        BEGIN IMMEDIATE;
        CREATE TABLE IF NOT EXISTS accounts(alias TEXT PRIMARY KEY COLLATE NOCASE, sub TEXT UNIQUE NOT NULL, data TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS nodes(
            id TEXT PRIMARY KEY, key TEXT NOT NULL, parent TEXT NOT NULL, name TEXT NOT NULL,
            account TEXT NOT NULL, remote TEXT NOT NULL, state TEXT NOT NULL, updated INTEGER NOT NULL,
            deleted INTEGER NOT NULL, dir INTEGER NOT NULL, size INTEGER NOT NULL, pinned INTEGER NOT NULL,
            data TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS path ON nodes(key) WHERE deleted=0;
        CREATE INDEX IF NOT EXISTS by_parent ON nodes(parent,deleted,name);
        CREATE INDEX IF NOT EXISTS by_remote ON nodes(account,remote) WHERE remote!='';
        CREATE INDEX IF NOT EXISTS tasks ON nodes(state,updated);
        CREATE INDEX IF NOT EXISTS outstanding ON nodes(updated)
            WHERE state NOT IN ('clean','trashed','removed','replaced');
        CREATE TABLE IF NOT EXISTS stats(id INTEGER PRIMARY KEY, files INTEGER NOT NULL);
        INSERT INTO stats SELECT 1,(SELECT count(*) FROM nodes WHERE deleted=0 AND dir=0)
            WHERE NOT EXISTS(SELECT 1 FROM stats WHERE id=1);
        CREATE INDEX IF NOT EXISTS cloud_states ON nodes(parent) WHERE deleted=0 AND state!='clean';
        CREATE INDEX IF NOT EXISTS by_shared_id ON nodes(remote,account) WHERE remote!='' AND deleted=0;
        CREATE TABLE IF NOT EXISTS revisions(id INTEGER PRIMARY KEY,val INTEGER);
        INSERT OR IGNORE INTO revisions VALUES(1,0);
        CREATE TABLE IF NOT EXISTS changed(row INTEGER PRIMARY KEY,rev INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS recent_changes ON changed(rev);
        CREATE TRIGGER IF NOT EXISTS node_insert AFTER INSERT ON nodes BEGIN
            UPDATE revisions SET val=val+1;
            INSERT INTO changed VALUES(NEW.rowid,(SELECT val FROM revisions WHERE id=1)) ON CONFLICT(row) DO UPDATE SET rev=excluded.rev;
        END;
        CREATE TRIGGER IF NOT EXISTS node_change AFTER UPDATE OF name,deleted ON nodes WHEN NEW.name!=OLD.name OR NEW.deleted!=OLD.deleted BEGIN
            UPDATE revisions SET val=val+1;
            INSERT INTO changed VALUES(NEW.rowid,(SELECT val FROM revisions WHERE id=1)) ON CONFLICT(row) DO UPDATE SET rev=excluded.rev;
        END;
        CREATE TABLE IF NOT EXISTS bindings(node TEXT NOT NULL,account TEXT NOT NULL,remote TEXT NOT NULL,
            PRIMARY KEY(node,account),UNIQUE(account,remote));
        CREATE TABLE IF NOT EXISTS retained(account TEXT NOT NULL, remote TEXT NOT NULL,
            PRIMARY KEY(account,remote));
        CREATE TABLE IF NOT EXISTS objects(account TEXT NOT NULL,remote TEXT NOT NULL,parent TEXT NOT NULL,
            data TEXT NOT NULL,epoch TEXT NOT NULL, PRIMARY KEY(account,remote));
        CREATE INDEX IF NOT EXISTS obj_parent ON objects(account,parent);
        CREATE TABLE IF NOT EXISTS deferred_projections(
            account TEXT NOT NULL,remote TEXT NOT NULL,node TEXT NOT NULL,PRIMARY KEY(account,remote),
            FOREIGN KEY(account,remote) REFERENCES objects(account,remote) ON DELETE CASCADE);
        CREATE TABLE IF NOT EXISTS uploads(node TEXT PRIMARY KEY,account TEXT NOT NULL,bytes INTEGER NOT NULL,
            remote TEXT NOT NULL,generation INTEGER NOT NULL,session BLOB,done INTEGER DEFAULT 0);
        CREATE TABLE IF NOT EXISTS frozen(node TEXT PRIMARY KEY,generation INTEGER NOT NULL,
            bytes INTEGER NOT NULL,version TEXT);
        CREATE TABLE IF NOT EXISTS blocks(node TEXT NOT NULL,version TEXT NOT NULL,part INTEGER NOT NULL,
            bytes INTEGER NOT NULL,touched INTEGER NOT NULL,PRIMARY KEY(node,version,part));
        CREATE INDEX IF NOT EXISTS pins ON nodes(account) WHERE pinned=1 AND dir=0 AND deleted=0 AND state='clean';
        CREATE INDEX IF NOT EXISTS block_lru ON blocks(touched);
        CREATE TRIGGER IF NOT EXISTS refill_missing_whole AFTER INSERT ON blocks WHEN NEW.part>=0 BEGIN
            DELETE FROM blocks WHERE node=NEW.node AND version=NEW.version AND part=-1;
        END;
        CREATE TABLE IF NOT EXISTS ops(seq INTEGER PRIMARY KEY AUTOINCREMENT,ts INTEGER,node TEXT,op TEXT,detail TEXT);
        CREATE INDEX IF NOT EXISTS op_history ON ops(node,op,seq);
        CREATE TABLE IF NOT EXISTS tickets(node TEXT PRIMARY KEY,task TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS recents(node TEXT PRIMARY KEY, touched INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS last_used ON recents(touched);
        CREATE TABLE IF NOT EXISTS snapshots(id TEXT PRIMARY KEY,node TEXT NOT NULL,created INTEGER,sha256 TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS transfer_policy(id INTEGER PRIMARY KEY, revision INTEGER NOT NULL, paused INTEGER NOT NULL, up_bps INTEGER NOT NULL, down_bps INTEGER NOT NULL);
        INSERT OR IGNORE INTO transfer_policy VALUES(1,0,0,0,0);
        CREATE TABLE IF NOT EXISTS transfer_members(
            batch TEXT NOT NULL, title TEXT NOT NULL, node TEXT NOT NULL, kind TEXT NOT NULL,
            generation INTEGER NOT NULL, version TEXT NOT NULL, state TEXT NOT NULL,
            error TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL, PRIMARY KEY(node,kind));
        CREATE INDEX IF NOT EXISTS member_tasks ON transfer_members(kind,state,created);
        CREATE INDEX IF NOT EXISTS member_groups ON transfer_members(batch,state);
        CREATE TABLE IF NOT EXISTS transfer_receipts(id TEXT PRIMARY KEY, result TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS transfer_format(version INTEGER PRIMARY KEY);
        INSERT OR IGNORE INTO transfer_format VALUES(1);
        CREATE TABLE IF NOT EXISTS transfer_seen(id TEXT PRIMARY KEY, subject TEXT NOT NULL, kind TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS seen_subject ON transfer_seen(subject,kind);
        CREATE TRIGGER IF NOT EXISTS clear_seen_task AFTER UPDATE ON nodes
          WHEN OLD.state!='clean' AND (NEW.state IN ('clean','trashed','removed','replaced')
              OR json_extract(OLD.data,'$.generation')!=json_extract(NEW.data,'$.generation'))
          BEGIN
            DELETE FROM transfer_seen WHERE subject=OLD.id AND kind='upload';
          END;
        CREATE TRIGGER IF NOT EXISTS clear_seen_account AFTER UPDATE ON accounts
          WHEN json_extract(NEW.data,'$.status')!=json_extract(OLD.data,'$.status')
          BEGIN
            DELETE FROM transfer_seen WHERE subject=OLD.alias AND kind='account';
          END;
        CREATE TRIGGER IF NOT EXISTS clear_seen_pin AFTER DELETE ON transfer_members WHEN OLD.kind='pin'
          BEGIN DELETE FROM transfer_seen WHERE subject=OLD.node AND kind='pin'; END;
        CREATE TRIGGER IF NOT EXISTS finish_seen_pin AFTER UPDATE OF state ON transfer_members WHEN NEW.kind='pin' AND NEW.state='done'
          BEGIN DELETE FROM transfer_seen WHERE subject=NEW.node AND kind='pin'; END;
        CREATE TRIGGER IF NOT EXISTS finish_transfer AFTER UPDATE ON nodes
          WHEN EXISTS(SELECT 1 FROM transfer_members WHERE node=NEW.id)
          BEGIN
            DELETE FROM transfer_members WHERE node=NEW.id AND
               (NEW.deleted OR NEW.state IN ('replaced','removed','trashed')
                OR (kind='upload' AND generation!=json_extract(NEW.data,'$.generation'))
                OR (kind='pin' AND (NOT NEW.pinned OR version!=json_extract(NEW.data,'$.version'))));
            UPDATE transfer_members SET state='done' WHERE node=NEW.id AND kind='upload' AND NEW.state='clean';
          END;
        CREATE TRIGGER IF NOT EXISTS discard_transfer AFTER DELETE ON nodes BEGIN
            DELETE FROM transfer_members WHERE node=OLD.id;
        END;
    "#)?;
    if previous < 2 {
        c.execute_batch(
            r#"
            ALTER TABLE bindings RENAME TO old_bindings;
            CREATE TABLE bindings(node TEXT NOT NULL, account TEXT NOT NULL, remote TEXT NOT NULL,
                PRIMARY KEY(node,account,remote), UNIQUE(account,remote));
            INSERT INTO bindings SELECT * FROM old_bindings;
            DROP TABLE old_bindings;
            UPDATE accounts SET data=json_set(data,'$.cursor','');
            DROP TRIGGER IF EXISTS count_files;
            DROP TRIGGER IF EXISTS count_changes;
            DROP TRIGGER IF EXISTS count_removed;
            UPDATE stats SET files=(SELECT count(*) FROM nodes WHERE deleted=0 AND dir=0 AND key NOT GLOB '/@accounts/*') WHERE id=1;
            PRAGMA user_version=2;
        "#,
        )?;
    }
    c.execute_batch(r#"
        CREATE TRIGGER IF NOT EXISTS count_files AFTER INSERT ON nodes WHEN NEW.dir=0 AND NEW.deleted=0 AND NEW.key NOT GLOB '/@accounts/*' BEGIN
            UPDATE stats SET files=files+1 WHERE id=1;
        END;
        CREATE TRIGGER IF NOT EXISTS count_changes AFTER UPDATE OF deleted,dir,key ON nodes
            WHEN NEW.dir!=OLD.dir OR NEW.deleted!=OLD.deleted OR (NEW.key GLOB '/@accounts/*')!=(OLD.key GLOB '/@accounts/*') BEGIN
            UPDATE stats SET files=files+(NEW.dir=0 AND NEW.deleted=0 AND NEW.key NOT GLOB '/@accounts/*')-(OLD.dir=0 AND OLD.deleted=0 AND OLD.key NOT GLOB '/@accounts/*') WHERE id=1;
        END;
        CREATE TRIGGER IF NOT EXISTS count_removed AFTER DELETE ON nodes WHEN OLD.dir=0 AND OLD.deleted=0 AND OLD.key NOT GLOB '/@accounts/*' BEGIN
            UPDATE stats SET files=files-1 WHERE id=1;
        END;
        CREATE TABLE IF NOT EXISTS names(account TEXT,remote TEXT,parent TEXT,raw TEXT,display TEXT,
            PRIMARY KEY(account,remote));
        CREATE TABLE IF NOT EXISTS folder_preferences(node TEXT PRIMARY KEY,account TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS mutations(node TEXT, generation INTEGER, account TEXT, remote TEXT, kind TEXT,
            version TEXT, parent TEXT, name TEXT, done INTEGER NOT NULL DEFAULT 0, message TEXT DEFAULT '',
            PRIMARY KEY(node,generation,account,remote));
        CREATE TABLE IF NOT EXISTS detached(alias TEXT PRIMARY KEY COLLATE NOCASE, sub TEXT NOT NULL UNIQUE);
        CREATE TABLE IF NOT EXISTS evacuate(account TEXT,source TEXT, target TEXT, completed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(account,source));
        CREATE INDEX IF NOT EXISTS by_mirror ON nodes(account,remote) WHERE deleted=0 AND key GLOB '/@accounts/*';
        CREATE TABLE IF NOT EXISTS app_roots(id TEXT PRIMARY KEY,owner TEXT NOT NULL,mode TEXT NOT NULL,
            node TEXT NOT NULL UNIQUE,local_key TEXT NOT NULL UNIQUE,revision INTEGER NOT NULL,
            paused INTEGER NOT NULL,summary TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS app_jobs(node TEXT PRIMARY KEY,binding TEXT NOT NULL,op TEXT NOT NULL,generation INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS app_job_binding ON app_jobs(binding);
        CREATE TRIGGER IF NOT EXISTS app_job_complete AFTER UPDATE ON nodes WHEN NEW.state IN ('clean','removed','trashed','replaced') BEGIN
           DELETE FROM app_jobs WHERE node=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS app_job_detach AFTER DELETE ON app_roots BEGIN
           DELETE FROM app_jobs WHERE binding=OLD.id;
        END;
        PRAGMA user_version=3;
        COMMIT;
    "#)?;
    let tx = c.unchecked_transaction()?;
    for (path, id) in [("/", ROOT), (SOURCES, ACCOUNTS)] {
        if get(&tx, id)?.is_none() {
            let mut n = Node::new(path, true);
            n.id = id.to_string();
            n.readonly = id == ACCOUNTS;
            save(&tx, &n)?;
        }
    }
    tx.commit()?;
    Ok(c)
}
fn decode<T: serde::de::DeserializeOwned>(row: &rusqlite::Row<'_>) -> rusqlite::Result<T> {
    let s = row.get_ref(0)?.as_str()?;
    serde_json::from_str(s).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
    })
}
pub fn many<T: serde::de::DeserializeOwned>(
    c: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<T>> {
    let mut stmt = c.prepare_cached(sql)?;
    Ok(stmt
        .query_map(args, decode)?
        .collect::<rusqlite::Result<_>>()?)
}
pub fn accounts(c: &Connection) -> Result<Vec<Account>> {
    let mut all: Vec<Account> = many(c, "SELECT data FROM accounts ORDER BY alias", [])?;
    for a in &mut all {
        a.reserved = c.query_row(
            "SELECT COALESCE(sum(bytes),0) FROM uploads WHERE account=?",
            [&a.alias],
            |r| r.get::<_, i64>(0),
        )? as u64;
    }
    Ok(all)
}
pub fn account(c: &Connection, alias: &str) -> Result<Account> {
    accounts(c)?
        .into_iter()
        .find(|a| a.alias.eq_ignore_ascii_case(alias))
        .context("account not registered")
}
// CROSS JOIN keeps the handful of registered roots on the outside. Otherwise
// SQLite can scan the entire live path index on every file open or save.
const SYNC_FOLDER: &str =
    "SELECT EXISTS(SELECT 1 FROM app_roots r CROSS JOIN nodes n ON n.id=r.node
    WHERE r.mode IN ('sync','mapping') AND n.deleted=0
    AND substr(?1,1,length(n.key)+1)=n.key||'/')";
const ARCHIVE: &str = "SELECT EXISTS(SELECT 1 FROM app_roots r CROSS JOIN nodes n ON n.id=r.node
    WHERE r.mode='hana' AND n.deleted=0 AND (?1=n.key OR substr(?1,1,length(n.key)+1)=n.key||'/'))";
pub(crate) fn in_sync_folder(c: &Connection, path: &str) -> Result<bool> {
    Ok(c.prepare_cached(SYNC_FOLDER)?
        .query_row([lower(path)], |r| r.get(0))?)
}
/// Bulk imports, legacy clients and filesystem calls share this boundary.
/// Only the version broker may add new members under an active archive.
pub(crate) fn ordinary(c: &Connection, path: &str) -> Result<()> {
    ensure!(
        !c.prepare_cached(ARCHIVE)?
            .query_row([lower(path)], |r| r.get::<_, bool>(0))?,
        std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    );
    Ok(())
}
#[test]
fn application_root_lookups_do_not_scan_the_namespace() -> Result<()> {
    let home = tempfile::tempdir()?;
    let c = open(&home.path().join("index.db"))?;
    for i in 0..128 {
        save(&c, &Node::new(&format!("/sample{i}"), true))?;
    }
    for (key, mode) in [("/sample0", "hana"), ("/sample1", "sync")] {
        c.execute(
            "INSERT INTO app_roots SELECT id,'owner',?1,id,id,1,0,'{}' FROM nodes WHERE key=?2",
            [mode, key],
        )?;
    }
    assert!(ordinary(&c, "/sample0/note").is_err());
    assert!(in_sync_folder(&c, "/sample1/note")?);
    for sql in [SYNC_FOLDER, ARCHIVE] {
        let mut q = c.prepare(sql)?;
        assert!(!q.query_row(["/sample10/note"], |r| r.get::<_, bool>(0))?);
        assert!(q.get_status(rusqlite::StatementStatus::FullscanStep) <= 2);
    }
    Ok(())
}
/// A paused or read-only owner remains protected while cached data is offline.
pub fn writable(c: &Connection, n: &Node) -> Result<()> {
    n.writeable()?;
    ensure!(
        !matches!(
            n.state.as_str(),
            "conflict" | "migrate" | "import" | "restore"
        ),
        std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    );
    if matches!(n.state.as_str(), "retry" | "blocked") {
        let special: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tickets WHERE node=?)",
            [&n.id],
            |row| row.get(0),
        )?;
        ensure!(
            !special,
            std::io::Error::from(std::io::ErrorKind::PermissionDenied)
        );
    }
    if n.dir {
        for (alias, _) in bindings(c, &n.id)? {
            ensure!(
                account(c, &alias)?.changes_allowed(),
                std::io::Error::from(std::io::ErrorKind::PermissionDenied)
            );
        }
    } else if !n.remote.is_empty() {
        ensure!(
            account(c, &n.account)?.changes_allowed(),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied)
        );
    }
    Ok(())
}
pub fn import_source(c: &Connection, id: &str) -> Result<Option<std::path::PathBuf>> {
    let path: Option<String> = c
        .query_row(
            "SELECT json_extract(task,'$.source') FROM tickets WHERE node=?",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(path.map(std::path::PathBuf::from))
}
pub fn put_account(c: &Connection, a: &Account) -> Result<()> {
    c.execute("INSERT INTO accounts(alias,sub,data) VALUES(?,?,?) ON CONFLICT(alias) DO UPDATE SET data=excluded.data WHERE accounts.sub=excluded.sub",
        params![a.alias,a.sub,serde_json::to_string(a)?]).and_then(|n|if n==1{Ok(())}else{Err(rusqlite::Error::InvalidQuery)})?;
    Ok(())
}
pub fn get(c: &Connection, id: &str) -> Result<Option<Node>> {
    Ok(c.prepare_cached("SELECT data FROM nodes WHERE id=?")?
        .query_row([id], decode)
        .optional()?)
}
pub fn lookup(c: &Connection, path: &str) -> Result<Option<Node>> {
    Ok(
        c.prepare_cached("SELECT data FROM nodes WHERE key=? AND deleted=0")?
            .query_row([lower(path)], decode)
            .optional()?,
    )
}
pub fn missing() -> anyhow::Error {
    std::io::Error::from(std::io::ErrorKind::NotFound).into()
}
pub fn node(c: &Connection, id: &str) -> Result<Node> {
    get(c, id)?.ok_or_else(missing)
}
pub fn resolve(c: &Connection, path: &str) -> Result<Node> {
    lookup(c, path)?.ok_or_else(missing)
}
pub fn list(c: &Connection, p: &str) -> Result<Vec<Node>> {
    many(
        c,
        "SELECT data FROM nodes WHERE parent=? AND deleted=0 ORDER BY name",
        [lower(p)],
    )
}
/// Pin intent survives a failed or interrupted download. Only current-version
/// blocks and durable local writes count as offline files.
pub(crate) fn offline_counts(c: &Connection, n: &Node) -> Result<(u64, u64)> {
    if !n.dir {
        if !n.pinned || n.virtual_doc() || n.deleted {
            return Ok((0, 1));
        }
        let ready = match n.state.as_str() {
            "dirty" | "uploading" => true,
            "clean" => {
                c.prepare_cached(
                    "SELECT coalesce(sum(bytes),0) FROM blocks WHERE node=? AND version=?",
                )?
                .query_row(params![n.id, n.version], |r| r.get::<_, i64>(0))? as u64
                    == n.size
            }
            _ => false,
        };
        return Ok((u64::from(ready), 1));
    }
    Ok(c.prepare_cached("SELECT count(*) FILTER (WHERE pinned=1
           AND json_extract(data,'$.mime') NOT LIKE 'application/vnd.google-apps.%'
           AND (state IN ('dirty','uploading') OR (state='clean' AND size=(
              SELECT coalesce(sum(bytes),0) FROM blocks WHERE node=nodes.id AND version=json_extract(nodes.data,'$.version'))))),
           count(*) FROM nodes WHERE key>=?1||'/' AND key<?1||'0' AND dir=0 AND deleted=0")?
        .query_row([lower(&n.path).trim_end_matches('/')], |row| Ok((row.get::<_,i64>(0)? as u64,row.get::<_,i64>(1)? as u64)))?)
}
pub fn descendants(c: &Connection, p: &str) -> Result<Vec<Node>> {
    let key = lower(p);
    many(
        c,
        "SELECT data FROM nodes WHERE key>=?1||'/' AND key<?1||'0' AND deleted=0 ORDER BY length(key)",
        [key.trim_end_matches('/')],
    )
}
pub fn bound(c: &Connection, account: &str, remote: &str) -> Result<Option<Node>> {
    Ok(c.prepare_cached("SELECT data FROM nodes JOIN bindings ON nodes.id=bindings.node WHERE bindings.account=? AND bindings.remote=?")?
       .query_row(params![account,remote],decode).optional()?)
}
pub fn binding(c: &Connection, id: &str, alias: &str) -> Result<Option<String>> {
    Ok(c.prepare_cached(
        "SELECT remote FROM bindings WHERE node=? AND account=? ORDER BY rowid LIMIT 1",
    )?
    .query_row(params![id, alias], |r| r.get(0))
    .optional()?)
}
pub fn bindings(c: &Connection, id: &str) -> Result<Vec<(String, String)>> {
    let mut s =
        c.prepare("SELECT account,remote FROM bindings WHERE node=? ORDER BY account,remote")?;
    Ok(s.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
pub fn bind(c: &Connection, id: &str, alias: &str, remote: &str) -> Result<()> {
    c.execute("INSERT INTO bindings VALUES(?,?,?) ON CONFLICT(account,remote) DO UPDATE SET node=excluded.node",params![id,alias,remote])?;
    Ok(())
}
pub fn save(c: &Connection, n: &Node) -> Result<()> {
    let par = if n.path == "/" {
        String::new()
    } else {
        lower(parent(&n.path))
    };
    c.prepare_cached("INSERT INTO nodes VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)
        ON CONFLICT(id) DO UPDATE SET key=excluded.key,parent=excluded.parent,name=excluded.name,account=excluded.account,
        remote=excluded.remote,state=excluded.state,updated=excluded.updated,deleted=excluded.deleted,dir=excluded.dir,
        size=excluded.size,pinned=excluded.pinned,data=excluded.data")?.execute(params![n.id,lower(&n.path),par,lower(n.name()),n.account,n.remote,n.state,n.updated,n.deleted,n.dir,n.size as i64,n.pinned,serde_json::to_string(n)?])?;
    Ok(())
}
pub fn record(c: &Connection, id: &str, op: &str, detail: &str) -> Result<()> {
    c.execute(
        "INSERT INTO ops(ts,node,op,detail) VALUES(?,?,?,?)",
        params![now(), id, op, detail],
    )?;
    Ok(())
}
pub fn object(c: &Connection, alias: &str, id: &str) -> Result<Option<Remote>> {
    Ok(
        c.prepare_cached("SELECT data FROM objects WHERE account=? AND remote=?")?
            .query_row(params![alias, id], decode)
            .optional()?,
    )
}
pub fn put_object(c: &Connection, alias: &str, o: &Remote, epoch: &str) -> Result<()> {
    c.prepare_cached("INSERT INTO objects VALUES(?,?,?,?,?) ON CONFLICT(account,remote) DO UPDATE SET parent=excluded.parent,data=excluded.data,epoch=excluded.epoch")?
        .execute(params![alias,o.id,o.parent(),serde_json::to_string(o)?,epoch])?;
    Ok(())
}
/// Drive lists and change pages may predate a successful local write. Compare
/// raw monotonic Drive version counters, not the content-based cache keys.
/// Keep the snapshot epoch even on a stale observation so a full scan does
/// not evict a newer object already committed while that scan was in flight.
pub fn observe(c: &Connection, alias: &str, o: &Remote, epoch: &str) -> Result<bool> {
    let changed = c.prepare_cached("INSERT INTO objects VALUES(?,?,?,?,?)
        ON CONFLICT(account,remote) DO UPDATE SET parent=excluded.parent,data=excluded.data,epoch=excluded.epoch
        WHERE coalesce(CAST(json_extract(objects.data,'$.version') AS INTEGER),0) <= ?")?
        .execute(params![alias,o.id,o.parent(),serde_json::to_string(o)?,epoch,o.version.parse::<i64>().unwrap_or(0)])?;
    if changed == 0 && epoch != "delta" {
        c.prepare_cached("UPDATE objects SET epoch=? WHERE account=? AND remote=?")?
            .execute(params![epoch, alias, o.id])?;
    }
    Ok(changed != 0)
}
pub fn available_name(c: &Connection, dir: &str, name: &str, id: &str) -> Result<String> {
    let base = display(name, id);
    let mut path = child(dir, &base);
    let mut k = 1_usize;
    while let Some(found) = lookup(c, &path)? {
        if found.id == id {
            break;
        }
        k += 1;
        path = child(dir, &numbered(&base, k));
    }
    Ok(path)
}
/// Update paths of live descendants, leaving physical Google IDs and queued writes intact.
pub fn relocate(c: &Connection, n: &mut Node, new: &str) -> Result<()> {
    if n.dir {
        ensure!(
            !under(&lower(new), &lower(&n.path)) || lower(new) == lower(&n.path),
            "cannot move a directory inside itself"
        );
        for mut kid in descendants(c, &n.path)? {
            let rest = kid
                .path
                .split('/')
                .skip(n.path.split('/').count())
                .collect::<Vec<_>>()
                .join("/");
            kid.path = child(new, &rest);
            save(c, &kid)?;
        }
    }
    n.path = new.into();
    save(c, n)
}
pub fn set_error(c: &Connection, id: &str, status: &str, msg: &str) -> Result<()> {
    let mut n = node(c, id)?;
    n.state = status.into();
    n.message = msg.into();
    n.updated = now();
    save(c, &n)?;
    record(c, id, status, msg)
}
