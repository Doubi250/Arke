//! Local API shared by adp.exe and the Arke integration. Paths are re-resolved here.
use crate::{
    db,
    engine::{Engine, persist},
    index::check_alias,
    model::*,
    snapshot,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub fn config(home: &Path) -> Result<Config> {
    let cfg: Config = toml::from_str(
        &fs::read_to_string(home.join("config.toml")).context("not initialized: run adp init")?,
    )?;
    cfg.validate()?;
    Ok(cfg)
}
pub fn init(home: &Path, cfg: &Config) -> Result<()> {
    cfg.validate()?;
    fs::create_dir_all(home)?;
    ensure!(
        !home.join("config.toml").exists(),
        "pool already initialized"
    );
    persist(
        &home.join("config.toml"),
        toml::to_string_pretty(cfg)?.as_bytes(),
    )
}
pub fn identity(a: &Account) -> Value {
    json!({"alias":a.alias,"primary":a.primary,"status":a.mode(),"health":a.status,"policy":a.policy,"capacity":a.capacity,"used":a.used,
        "reserved":a.reserved,"available":a.available(),"checked":a.checked,"message":a.message})
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}
fn local_file(v: &Value, key: &str) -> Result<PathBuf> {
    let p = PathBuf::from(string(v, key)?);
    ensure!(p.is_absolute(), "specify an absolute Windows path");
    Ok(p)
}

impl Engine {
    pub fn summary(&self) -> Result<Value> {
        let c = self.db.lock();
        let accounts = db::accounts(&c)?;
        let rows: Vec<Value> = accounts.iter().map(identity).collect();
        let pending:i64=c.query_row("SELECT count(*) FROM nodes WHERE state NOT IN ('clean','removed','trashed','replaced')",[],|r|r.get(0))?;
        let conflicts: i64 = c.query_row(
            "SELECT count(*) FROM nodes WHERE state='conflict'",
            [],
            |r| r.get(0),
        )?;
        let count: i64 = c.query_row(
            "SELECT count(*) FROM nodes WHERE deleted=0 AND dir=0",
            [],
            |r| r.get(0),
        )?;
        Ok(
            json!({"volume":format!("{}:\\",self.cfg.letter),"pool":self.cfg.pool,"demo":self.cfg.demo,"online":self.online(),
            "accounts":rows,"files":count,"pending":pending,"conflicts":conflicts,
            "capacity":accounts.iter().map(|a|a.capacity).sum::<u64>(),
            "available":accounts.iter().filter(|a|a.eligible()).map(Account::available).sum::<u64>(),
            "largest":accounts.iter().filter(|a|a.eligible()).map(Account::available).max().unwrap_or(0)}),
        )
    }
    pub fn info(&self, n: &Node) -> Result<Value> {
        let mut v = serde_json::to_value(n)?;
        v["path"] = json!(self.cfg.windows_path(&n.path));
        v["cached"] = json!(if self.dirty(&n.id).exists() {
            n.size
        } else {
            self.cache_bytes(n)?
        });
        if n.state != "clean" {
            use rusqlite::OptionalExtension;
            v["sent"] = json!(
                self.db
                    .lock()
                    .query_row("SELECT done FROM uploads WHERE node=?", [&n.id], |r| r
                        .get::<_, i64>(0))
                    .optional()?
                    .unwrap_or(0)
            );
        }
        Ok(v)
    }
    pub fn list_values(&self, items: &[Node]) -> Result<Value> {
        Ok(Value::Array(
            items.iter().map(|n| self.info(n)).collect::<Result<_>>()?,
        ))
    }
    pub fn conflicts(&self, id: &str) -> Result<Value> {
        let n = self.get(id)?;
        ensure!(n.state == "conflict", "no conflict");
        let mut backup = None;
        if self.dirty(&n.id).is_file() {
            let copy = db::available_name(&self.db.lock(), parent(&n.path), n.name(), &uuid())?;
            let mut path = copy.clone();
            if path == n.path {
                path = child(
                    parent(&n.path),
                    &suffix(n.name(), &format!("local-{}", now())),
                );
            }
            let created = self.create(&path, false)?;
            let target = self.dirty(&created.id);
            fs::copy(self.dirty(&n.id), &target)?;
            self.truncate(&created.id, target.metadata()?.len())?;
            self.flush(&created.id)?;
            backup = Some(path);
        }
        let item = self.drive.stat(&n.account, &n.remote)?;
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM uploads WHERE node=?", [id])?;
        let mut next = n.clone();
        if let Some(item) = item
            && !item.trashed
        {
            next.version = item.version.clone();
            next.size = item.size();
            next.mark("clean");
            next.readonly = !item.writable();
            db::put_object(&tx, &n.account, &item, "resolved")?;
        } else {
            next.deleted = true;
            next.mark("removed");
        }
        db::save(&tx, &next)?;
        tx.commit()?;
        drop(c);
        if self.dirty(id).exists() {
            fs::rename(
                self.dirty(id),
                self.cfg
                    .cache
                    .join("recovery")
                    .join(format!("{}-{}", id, uuid())),
            )?;
        }
        self.notify(&n.path);
        Ok(json!({"retained_local_copy":backup,"remote":next}))
    }
    pub fn doctor(&self) -> Result<Value> {
        let c = self.db.lock();
        let health: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        let missing: Vec<Node> = db::many(
            &c,
            "SELECT data FROM nodes WHERE state IN ('dirty','uploading')",
            [],
        )?;
        let missing = missing
            .into_iter()
            .filter(|n| !self.dirty(&n.id).is_file())
            .map(|n| n.id)
            .collect::<Vec<_>>();
        Ok(
            json!({"integrity":health,"free_cache_bytes":fs2::available_space(&self.cfg.cache)?,
            "missing_writes":missing,"winfsp":std::env::var_os("ProgramFiles(x86)").is_some_and(|p|PathBuf::from(p).join("WinFsp/bin/winfsp-x64.dll").exists())}),
        )
    }
    pub fn dispatch(&self, method: &str, args: &Value, cancel: &AtomicBool) -> Result<Value> {
        let by_path = || self.stat(string(args, "path")?);
        let pick = || {
            if let Some(id) = args["id"].as_str() {
                self.get(id)
            } else {
                by_path()
            }
        };
        let alias = || string(args, "alias");
        let ok = json!({"ok":true});
        let limit = args["limit"].as_u64().unwrap_or(2000).clamp(1, 5000) as i64;
        match method {
            "pool.status" | "pool.usage" => self.summary(),
            "doctor" => self.doctor(),
            "pool.stop" => {
                ensure!(
                    self.handles.lock().is_empty(),
                    "close open pool files first"
                );
                self.flush_all()?;
                self.stop.store(true, Ordering::Relaxed);
                Ok(ok)
            }
            "pool.online" => {
                self.online.store(
                    args["online"].as_bool().context("online must be boolean")?,
                    Ordering::Relaxed,
                );
                Ok(ok)
            }
            "account.list" => Ok(self.summary()?["accounts"].take()),
            "account.check" => {
                self.check_member(alias()?, string(args, "sub")?)?;
                Ok(ok)
            }
            "account.add" => {
                check_alias(alias()?)?;
                ensure!(!self.cfg.demo, "cannot add Google accounts to a lab");
                self.register(alias()?, string(args, "sub")?, args["primary"] == true)?;
                Ok(ok)
            }
            "account.pause" | "account.drain" | "account.resume" | "account.readonly" => {
                let state = match method {
                    "account.pause" => "paused",
                    "account.drain" => "draining",
                    "account.readonly" => "readonly",
                    _ => "ready",
                };
                self.account_status(alias()?, state, "")?;
                Ok(ok)
            }
            "pool.refresh" | "pool.rebuild" => {
                let full = method == "pool.rebuild";
                let all = db::accounts(&self.db.lock())?;
                for a in all.into_iter().filter(|a| {
                    a.active()
                        && args["alias"]
                            .as_str()
                            .is_none_or(|s| s.eq_ignore_ascii_case(&a.alias))
                }) {
                    self.sync_account(&a.alias, full)?;
                }
                self.summary()
            }
            "directory.bind" => {
                self.bind_folder(string(args, "path")?, alias()?)?;
                Ok(ok)
            }
            "directory.states" => {
                let path = self.cfg.path(string(args, "path")?)?;
                let dirty: Vec<Node> = db::many(
                    &self.db.lock(),
                    "SELECT data FROM nodes WHERE parent=? AND deleted=0 AND state!='clean'",
                    [lower(&path)],
                )?;
                Ok(Value::Array(
                    dirty
                        .into_iter()
                        .map(|n| json!({"state":n.state,"name":n.path.rsplit('/').next()}))
                        .collect(),
                ))
            }
            "directory.list" => self.list_values(&self.list(string(args, "path")?)?),
            "file.status" => {
                if let Some(paths) = args["paths"].as_array() {
                    ensure!(paths.len() <= 5000, "too many paths");
                    Ok(Value::Array(
                        paths
                            .iter()
                            .map(|p| {
                                let path = p.as_str().context("expected path")?;
                                let n = self.stat(path)?;
                                self.info(&n)
                            })
                            .collect::<Result<_>>()?,
                    ))
                } else {
                    self.info(&pick()?)
                }
            }
            "file.pin" => {
                self.pin(&pick()?.id, args["enabled"] != false)?;
                Ok(ok)
            }
            "file.release" => {
                self.release(&pick()?.id)?;
                Ok(ok)
            }
            "file.sync" => {
                let n = pick()?;
                self.process(&n.id)?;
                self.info(&self.get(&n.id)?)
            }
            "file.thumbnail" => Ok(json!(self.thumbnail(&pick()?)?)),
            "file.migrate" => {
                self.migrate(&pick()?.id, alias()?, args["trash_source"] == true)?;
                Ok(ok)
            }
            "file.import" => {
                let n = self.import(&local_file(args, "source")?, string(args, "path")?)?;
                self.info(&n)
            }
            "file.copy" => {
                let n = pick()?;
                ensure!(!n.dir, "select a file");
                self.space(n.size)?;
                let mut temp = tempfile::NamedTempFile::new_in(self.cfg.cache.join("staging"))?;
                self.copy_content(&n, temp.as_file_mut())?;
                let new = self.create(string(args, "to")?, false)?;
                fs::copy(temp.path(), self.dirty(&new.id))?;
                let new = self.truncate(&new.id, n.size)?;
                self.flush(&new.id)?;
                self.info(&new)
            }
            "file.export" | "file.revision" => {
                let n = pick()?;
                ensure!(self.online() && !n.deleted, "unavailable");
                let path = local_file(args, "to")?;
                let mut temp =
                    tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
                if method == "file.export" {
                    let mime = match string(args, "format")? {
                        "pdf" => "application/pdf",
                        "docx" => {
                            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                        }
                        "xlsx" => {
                            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                        }
                        "pptx" => {
                            "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                        }
                        _ => bail!("supported formats: pdf docx xlsx pptx"),
                    };
                    use std::io::Write;
                    temp.write_all(&self.drive.export(&n.account, &n.remote, mime)?)?;
                } else {
                    self.drive.revision(
                        &n.account,
                        &n.remote,
                        string(args, "revision")?,
                        temp.as_file_mut(),
                    )?;
                }
                temp.as_file().sync_all()?;
                temp.persist_noclobber(path)?;
                Ok(ok)
            }
            "file.revisions" => {
                let n = pick()?;
                self.drive.revisions(&n.account, &n.remote)
            }
            "search.query" => Ok(json!(self.search_under(
                string(args, "query")?,
                args["limit"].as_u64().unwrap_or(200) as usize,
                args["root"].as_str(),
                args["hidden"] != false,
                cancel
            )?)),
            "transfer.list" => {
                let list: Vec<Node> = db::many(
                    &self.db.lock(),
                    "SELECT data FROM nodes WHERE state NOT IN ('clean','trashed','removed','replaced') ORDER BY updated LIMIT ?",
                    [limit],
                )?;
                self.list_values(&list)
            }
            "transfer.retry" => {
                if args["failed"] == true {
                    for n in self
                        .pending()?
                        .into_iter()
                        .filter(|n| matches!(n.state.as_str(), "retry" | "blocked"))
                    {
                        self.retry(&n.id)?;
                    }
                } else {
                    self.retry(&pick()?.id)?;
                }
                Ok(ok)
            }
            "trash.list" => {
                let list: Vec<Node> = db::many(
                    &self.db.lock(),
                    "SELECT data FROM nodes WHERE state IN ('trashed','delete') ORDER BY updated DESC LIMIT ?",
                    [limit],
                )?;
                self.list_values(&list)
            }
            "trash.restore" => {
                self.restore(string(args, "id")?)?;
                Ok(ok)
            }
            "conflict.resolve" => self.conflicts(&pick()?.id),
            "snapshot.create" => {
                let (node, manifest) = self.snapshot(&local_file(args, "source")?)?;
                Ok(
                    json!({"id":node.id,"path":self.cfg.windows_path(&node.path),"files":manifest.files.len(),"dependencies":manifest.dependencies}),
                )
            }
            "snapshot.restore" => Ok(json!(
                self.restore_snapshot(string(args, "id")?, &local_file(args, "to")?)?
            )),
            "snapshot.compare" => {
                snapshot::compare(&local_file(args, "source")?, &local_file(args, "to")?)
            }
            "snapshot.list" => {
                let list: Vec<Node> = db::many(
                    &self.db.lock(),
                    "SELECT data FROM nodes JOIN snapshots ON node=nodes.id WHERE deleted=0 ORDER BY created DESC LIMIT ?",
                    [limit],
                )?;
                self.list_values(&list)
            }
            "lab.fault" if self.cfg.demo => {
                crate::provider::Lab::new(&self.home)?
                    .fault(alias()?, args["message"].as_str().unwrap_or(""))?;
                Ok(ok)
            }
            "lab.quota" if self.cfg.demo => {
                let bytes = args["capacity"].as_u64().context("capacity required")?;
                crate::provider::Lab::new(&self.home)?.set_limit(alias()?, bytes)?;
                self.quota(alias()?)?;
                Ok(ok)
            }
            _ => bail!("unknown or unavailable method: {method}"),
        }
    }
}
