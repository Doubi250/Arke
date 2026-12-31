//! Private, per-owner journal. The service never gets either access to this
//! database or an instruction to open a path chosen by the desktop.
use super::*;
use reconcile::Baseline;
use rusqlite::{Connection, OptionalExtension, params};
pub(super) struct Agent<'a> {
    pub peer: &'a dyn Peer,
    pub home: &'a Path,
    pub dir: PathBuf,
    pub db: Connection,
    pub cfg: Config,
    pub status: Value,
    pub owner: String,
}
pub(super) fn directory(home: &Path) -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("requires a desktop session")?)
            .join("ArkeDrivePool")
            .join("applications")
            .join(stable(&home.to_string_lossy().to_lowercase())),
    )
}
pub(super) fn private(dir: &Path) -> Result<()> {
    if !dir.try_exists()? {
        fs::create_dir_all(dir)?;
        security::restrict(dir, None)?;
    }
    local::plain(dir)
}
impl<'a> Agent<'a> {
    pub fn open(peer: &'a dyn Peer, home: &'a Path, dir: PathBuf) -> Result<Self> {
        let status = peer.call("pool.status", &json!({}))?;
        let owner = security::sid()?;
        ensure!(
            status["owner"] == owner && status["capabilities"]["bindings_v1"] == 1,
            "application sync requires the pool owner and an updated service"
        );
        let cfg: Config = serde_json::from_value(status["settings"].clone())?;
        ensure!(
            cfg.pool == status["pool"] && status["validation_root"].is_null(),
            "wrong pool or validation mode"
        );
        private(&dir)?;
        let db = Connection::open(dir.join("state.sqlite3"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(
            version <= 1,
            "binding journal requires a newer Drive Pool client"
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
          BEGIN IMMEDIATE;
          CREATE TABLE IF NOT EXISTS bindings(id TEXT PRIMARY KEY,record TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS previews(token TEXT PRIMARY KEY,record TEXT NOT NULL,check_sum TEXT NOT NULL,expires INTEGER NOT NULL);
          CREATE TABLE IF NOT EXISTS baseline(id TEXT PRIMARY KEY,record TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS jobs(op TEXT PRIMARY KEY,binding TEXT NOT NULL,name TEXT NOT NULL,intent TEXT NOT NULL,
            phase TEXT NOT NULL,attempt INTEGER NOT NULL,error TEXT);
          CREATE INDEX IF NOT EXISTS job_by_binding ON jobs(binding,name);
          CREATE TABLE IF NOT EXISTS tombstones(binding TEXT NOT NULL,name TEXT NOT NULL,op TEXT NOT NULL,record TEXT NOT NULL,
            PRIMARY KEY(binding,name));
          CREATE TABLE IF NOT EXISTS controls(op TEXT PRIMARY KEY,request TEXT NOT NULL,result TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS versions(id TEXT PRIMARY KEY,binding TEXT NOT NULL,created INTEGER NOT NULL,
            parent TEXT NOT NULL,phase TEXT NOT NULL,metadata TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS version_by_binding ON versions(binding,created);
          CREATE TABLE IF NOT EXISTS heads(binding TEXT PRIMARY KEY,version TEXT NOT NULL);
          PRAGMA user_version=1;COMMIT;")?;
        Ok(Self {
            peer,
            home,
            dir,
            db,
            cfg,
            status,
            owner,
        })
    }
    pub fn exclusive(&self) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join("editing.lock"))?;
        file.try_lock()
            .context("application sync busy, retry after this batch")?;
        Ok(file)
    }
    pub fn active(&self) -> Result<Vec<Binding>> {
        let mut q = self
            .db
            .prepare("SELECT record FROM bindings ORDER BY rowid")?;
        let mut rows = q.query([])?;
        let mut list = Vec::new();
        while let Some(row) = rows.next()? {
            let b: Binding = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if self.cfg.pool == b.pool && self.owner == b.owner {
                list.push(b);
            }
        }
        Ok(list)
    }
    pub fn one(&self, args: &Value) -> Result<Binding> {
        let id = argument(args, "id")?;
        self.active()?
            .into_iter()
            .find(|b| b.id == id)
            .context("binding not found")
    }
    pub fn save(&self, b: &Binding) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO bindings VALUES(?,?)",
            params![b.id, serde_json::to_string(b)?],
        )?;
        Ok(())
    }
    pub fn baseline(&self, b: &Binding) -> Result<Baseline> {
        let row: Option<String> = self
            .db
            .query_row("SELECT record FROM baseline WHERE id=?", [&b.id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(row
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn remember(
        &self,
        b: &Binding,
        base: &Baseline,
        done: &[(String, String, Option<String>)],
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO baseline VALUES(?,?)",
            params![b.id, serde_json::to_string(base)?],
        )?;
        for (name, op, previous) in done {
            if let Some(pair) = previous {
                tx.execute(
                    "INSERT OR REPLACE INTO tombstones VALUES(?,?,?,?)",
                    params![b.id, name, op, pair],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM tombstones WHERE binding=? AND name=?",
                    params![b.id, name],
                )?;
            }
            tx.execute(
                "DELETE FROM jobs WHERE binding=? AND name=?",
                params![b.id, name],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn stage(&self, b: &Binding, name: &str, op: &str, intent: &impl Serialize) -> Result<()> {
        self.db.execute(
            "INSERT INTO jobs VALUES(?,?,?,?,'started',1,NULL) ON CONFLICT(op)
            DO UPDATE SET attempt=attempt+1,error=NULL",
            params![op, b.id, name, serde_json::to_string(intent)?],
        )?;
        Ok(())
    }
    pub fn finish(&self, op: &str, result: &Result<()>) -> Result<()> {
        let message = result.as_ref().err().map(|e| e.to_string());
        self.db.execute(
            "UPDATE jobs SET phase=?,error=? WHERE op=?",
            params![
                if message.is_none() {
                    "delivered"
                } else {
                    "retry"
                },
                message,
                op
            ],
        )?;
        Ok(())
    }
    pub fn view(&self, b: &Binding) -> Value {
        json!({"id":b.id,"name":b.name,"local":b.local,"mode":b.mode,"cloud":self.cfg.windows_path(&b.cloud),
            "paused":b.paused,"mapped":b.mapped.is_some(),"recovery_only":b.recovery_only,"revision":b.revision,"phase":b.phase,
            "last_success":b.last_success,"detail":b.detail,"version":b.app_version})
    }
    pub fn report(&self, b: &Binding) -> Result<()> {
        self.save(b)?;
        let mut args = b.remote();
        args["phase"] = json!(b.phase);
        args["blocked"] = json!(matches!(
            b.phase.as_str(),
            "blocked" | "conflict" | "deletions" | "waiting_app" | "waiting_key" | "missing_member"
        ));
        args["last_success"] = json!(b.last_success);
        for key in ["pending", "versions", "bytes"] {
            args[key] = b.detail[key].clone();
        }
        self.peer.call("binding.report", &args)?;
        Ok(())
    }
    pub fn sync_state(&self) -> &'static str {
        if (!self.cfg.demo && self.status["mounted"] != true) || self.status["online"] != true {
            "offline"
        } else if self.status["transfer_policy"]["paused"] == true {
            "background_paused"
        } else {
            "ready"
        }
    }
    pub fn preview_ticket(&self, record: &impl Serialize, sum: &str) -> Result<String> {
        let token = uuid();
        self.db
            .execute("DELETE FROM previews WHERE expires<?", [now()])?;
        self.db.execute(
            "INSERT INTO previews VALUES(?,?,?,?)",
            params![token, serde_json::to_string(record)?, sum, now() + 900_000],
        )?;
        Ok(token)
    }
    pub fn ticket<T: serde::de::DeserializeOwned>(&self, args: &Value) -> Result<(T, String)> {
        let (record, hash): (String, String) = self
            .db
            .query_row(
                "SELECT record,check_sum FROM previews WHERE token=? AND expires>=?",
                params![argument(args, "token")?, now()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("preview expired, preview again")?;
        Ok((serde_json::from_str(&record)?, hash))
    }
}

impl Agent<'_> {
    pub fn backup(&self) -> Result<Value> {
        let base = self.dir.join("backups");
        private(&base)?;
        let tmp = tempfile::tempdir_in(&base)?;
        let journal = tmp.path().join("state.sqlite3");
        self.db.backup(rusqlite::MAIN_DB, &journal, None)?;
        let checked =
            Connection::open_with_flags(&journal, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        ensure!(
            checked.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
            "invalid binding journal copy"
        );
        drop(checked);
        let mut files = 0;
        for b in self.active()?.iter().filter(|b| b.mode == Mode::Hana) {
            let root = self.dir.join("versions").join(&b.id);
            let target = tmp.path().join("versions").join(&b.id);
            fs::create_dir_all(&target)?;
            for e in fs::read_dir(root)? {
                let e = e?;
                if !e.file_type()?.is_file() || !e.file_name().to_string_lossy().ends_with(".age") {
                    continue;
                }
                let to = target.join(e.file_name());
                fs::copy(e.path(), &to)?;
                ensure!(
                    hash_file(&to)? == hash_file(&e.path())?,
                    "bad encrypted backup copy"
                );
                files += 1;
            }
        }
        let target = base.join(format!("{}-{}", now(), uuid()));
        local::move_new(tmp.path(), &target)?;
        Ok(json!({"path":target,"encrypted_files":files,"includes_private_keys":false}))
    }
}
