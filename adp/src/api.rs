//! Local API shared by adp.exe and the Arke integration. Paths are re-resolved here.
use crate::{
    db,
    engine::{Engine, persist},
    index::check_alias,
    model::*,
    snapshot,
};
use anyhow::{Context, Result, bail, ensure};
use arke_core::index_query::{Clock, NameMatch, Query};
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
    json!({"alias":a.alias,"display_alias":a.label(),"full_scope":a.full_scope,"reserve":a.reserve(),"reserve_bytes":a.reserve_bytes,"reserve_percent":a.reserve_percent,"email":a.email,"primary":a.primary,"status":a.mode(),"health":a.status,"policy":a.policy,"capacity":a.capacity,"used":a.used,
        "reserved":a.reserved,"available":a.available(),"checked":a.checked,"limited_until":a.limited_until,"message":a.message})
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

fn arke_query(args: &Value) -> Result<Option<Query>> {
    let Some(text) = args["arke"].as_str() else {
        return Ok(None);
    };
    let now = jiff::Zoned::now();
    let clock = Clock {
        now: now.timestamp().as_second(),
        utc_offset: i64::from(now.offset().seconds()),
    };
    let mut query = Query::parse(text, clock);
    query.names = if args["similar"] == true {
        NameMatch::Similar
    } else {
        NameMatch::Exact
    };
    if let Some(best) = args.get("best") {
        query.best = serde_json::from_value(best.clone()).context("invalid search order")?;
    }
    Ok(Some(query))
}

impl Engine {
    pub fn summary(&self) -> Result<Value> {
        let c = self.db.lock();
        let accounts = db::accounts(&c)?;
        let rows: Vec<Value> = {
            let samples = self.quotas.lock();
            accounts.iter().map(|a| samples.describe(a)).collect()
        };
        let mut evacuation = json!({});
        let mut progress = c.prepare_cached(
            "SELECT account, sum(completed), count(*) FROM evacuate GROUP BY account",
        )?;
        let mut tasks = progress.query([])?;
        while let Some(row) = tasks.next()? {
            evacuation[row.get::<_, String>(0)?] =
                json!({"done":row.get::<_,i64>(1)?,"total":row.get::<_,i64>(2)?});
        }
        let pending:i64=c.query_row("SELECT count(*) FROM nodes INDEXED BY outstanding WHERE state NOT IN ('clean','trashed','removed','replaced')",[],|r|r.get(0))?;
        let conflicts: i64 = c.query_row(
            "SELECT count(*) FROM nodes WHERE state='conflict'",
            [],
            |r| r.get(0),
        )?;
        let count: i64 = c.query_row("SELECT files FROM stats WHERE id=1", [], |r| r.get(0))?;
        Ok(
            json!({"volume":format!("{}:\\",self.config().letter),"pool":self.config().pool,"demo":self.config().demo,"online":self.online(),
            "mounted":self.mounted(),"mount_error":self.mount_error(),"service":self.service,"settings": &*self.config(),
            "arke_search":true,"arke_sort":true,"bindings":crate::bindings::summaries(self,&c)?,
            "capabilities":{"transfer_center":1,"transfer_events":1,"bindings_v1":u8::from(self.validation.is_none()),"directory_mapping_v1":1,"version_sync_v1":1,"revision_save_v1":1,"quota_detail_v1":1,"duplicate_report_v1":1,"local_holders_v1":1,"directory_usage_v1":1,"content_search_v1":1,"shortcut_resolve_v1":1,"shortcut_create_v1":u8::from(crate::shortcuts::CREATION)},"transfer_policy":self.traffic.policy(),
            "validation_root":self.validation.as_ref().map(|t| self.config().windows_path(&t.root)),
            "owner":self.owner,"evacuate":evacuation,"accounts":rows,"files":count,"pending":pending,"conflicts":conflicts,
            "capacity":accounts.iter().map(|a|a.capacity).sum::<u64>(),
            "available":accounts.iter().filter(|a|a.eligible()).map(Account::available).sum::<u64>(),
            "largest":accounts.iter().filter(|a|a.eligible()).map(Account::available).max().unwrap_or(0)}),
        )
    }
    pub fn info(&self, n: &Node) -> Result<Value> {
        let mut v = serde_json::to_value(n)?;
        v["logical_id"] = json!(n.logical_id());
        if n.synced > 0 {
            v["synced_at"] = json!(
                jiff::Timestamp::from_millisecond(n.synced)?
                    .to_zoned(jiff::tz::TimeZone::system())
                    .strftime("%Y-%m-%d %H:%M:%S")
                    .to_string()
            );
        }
        v["path"] = json!(self.config().windows_path(&n.path));
        if n.pinned {
            let (ready, total) = db::offline_counts(&self.db.lock(), n)?;
            v["offline_ready"] = json!(ready == total);
            v["offline_files"] = json!(ready);
            v["offline_total"] = json!(total);
        }
        v["cached"] = json!(
            if self.dirty(&n.id).exists() || self.frozen(&n.id).exists() {
                n.size
            } else {
                self.cache_bytes(n)?
            }
        );
        if n.state != "clean" {
            use rusqlite::OptionalExtension;
            let (done,total):(i64,i64)=self.db.lock().query_row("SELECT COALESCE(sum(done),0),count(*) FROM mutations WHERE node=? AND generation=?",rusqlite::params![n.id,n.generation as i64],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if total > 0 {
                v["changes"] = json!({"done":done,"total":total});
            }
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
        let _write = self.writes[crate::engine::bucket(id)].lock();
        let n = self.get(id)?;
        ensure!(
            n.state == "conflict" && !self.active.lock().contains(id),
            "no idle conflict"
        );
        let item = if n.remote.is_empty() {
            None
        } else {
            ensure!(self.online(), "offline");
            self.drive.stat(&n.account, &n.remote)?
        };
        // Never expose an empty work file to the upload queue. Copy and flush
        // first, then publish both sides of the conflict in one transaction.
        let original = self.dirty(id);
        let backup = if original.is_file() {
            let mut local = Node::new("", false);
            local.size = original.metadata()?.len();
            self.space(local.size)?;
            let mut temp = tempfile::NamedTempFile::new_in(self.config().cache.join("dirty"))?;
            let claim = self.allocating.track(temp.path(), local.size);
            std::io::copy(&mut fs::File::open(&original)?, &mut temp)?;
            drop(claim);
            temp.as_file().sync_all()?;
            local.mark("dirty");
            Some((local, temp))
        } else {
            None
        };
        let c = self.db.lock();
        let tx = c.unchecked_transaction()?;
        let mut next = db::node(&tx, id)?;
        ensure!(
            next.state == "conflict" && next.generation == n.generation,
            "conflict changed"
        );
        let mut events = crate::changes::Batch::default();
        let mut retained = None;
        if let Some((mut local, temp)) = backup {
            local.account = db::accounts(&tx)?
                .into_iter()
                .filter(|a| a.policy.is_empty())
                .max_by_key(|a| (a.alias == n.account, a.primary, a.available()))
                .context("enable a writable member for the local copy")?
                .alias;
            let dir = parent(&n.path);
            let dir = if db::lookup(&tx, dir)?.is_some_and(|p| p.dir && !p.readonly) {
                dir
            } else {
                "/"
            };
            local.path = db::available_name(
                &tx,
                dir,
                &suffix(n.name(), &format!("local-{}", now())),
                &local.id,
            )?;
            temp.persist_noclobber(self.dirty(&local.id))?;
            db::save(&tx, &local)?;
            db::record(&tx, &local.id, "conflict-copy", id)?;
            retained = Some(self.config().windows_path(&local.path));
        }
        tx.execute("DELETE FROM uploads WHERE node=?", [id])?;
        tx.execute("DELETE FROM tickets WHERE node=?", [id])?;
        if let Some(item) = item
            && !item.trashed
        {
            let a = db::account(&tx, &n.account)?;
            next.mark("clean");
            next.version.clear();
            next.deleted = true;
            db::save(&tx, &next)?;
            db::put_object(&tx, &n.account, &item, "resolved")?;
            next = self
                .materialize(
                    &tx,
                    &a,
                    &item.id,
                    &mut std::collections::HashSet::new(),
                    &mut events,
                )?
                .context("failed to resolve the current cloud object")?;
        } else {
            next.deleted = true;
            next.mark("removed");
            db::save(&tx, &next)?;
        }
        db::record(&tx, id, "resolved", retained.as_deref().unwrap_or(""))?;
        tx.commit()?;
        events.publish(self);
        drop(c);
        if retained.is_some() {
            fs::rename(
                &original,
                self.config()
                    .cache
                    .join("recovery")
                    .join(format!("{}-{}", id, uuid())),
            )?;
        }
        self.notify(&n.path);
        Ok(json!({"retained_local_copy":retained,"remote":next}))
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
            .filter(|n| !self.dirty(&n.id).is_file() && !self.frozen(&n.id).is_file())
            .map(|n| n.id)
            .collect::<Vec<_>>();
        Ok(
            json!({"integrity":health,"free_cache_bytes":fs2::available_space(&self.config().cache)?,
            "missing_writes":missing,"winfsp":std::env::var_os("ProgramFiles(x86)").is_some_and(|p|PathBuf::from(p).join("WinFsp/bin/winfsp-x64.dll").exists())}),
        )
    }
    pub fn dispatch(&self, method: &str, args: &Value, cancel: &AtomicBool) -> Result<Value> {
        let _storage = (!matches!(
            method,
            "events.wait" | "cache.relocate" | "transfer.control"
        ) && args
            .get("transfer")
            .is_none_or(|_| !matches!(method, "settings.apply" | "settings.preview")))
        .then(|| self.storage.read());
        crate::protection::check_request(args)?;
        if self.service && self.home.join("handoff.pending").exists() {
            ensure!(
                matches!(
                    method,
                    "pool.status" | "doctor" | "vault.begin" | "vault.receive"
                ),
                "finish service migration first"
            );
        }
        if self.service
            || matches!(
                method,
                "binding.put" | "binding.fetch" | "binding.verifyKit"
            )
        {
            self.bridge(method, args, |params| self.invoke(method, params, cancel))
        } else {
            self.invoke(method, args, cancel)
        }
    }
    fn invoke(&self, method: &str, args: &Value, cancel: &AtomicBool) -> Result<Value> {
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

        if self.validation.is_some() {
            ensure!(
                !matches!(
                    method,
                    "account.remove"
                        | "file.migrate"
                        | "conflict.resolve"
                        | "pool.reconcile"
                        | "snapshot.create"
                        | "cache.relocate"
                ),
                "disabled in acceptance mode"
            );
            if method == "directory.bind" {
                self.permit_write(&by_path()?.path)?;
            }
            if method.starts_with("accept.") {
                return self.validation_call(method, args);
            }
        }
        match method {
            "vault.begin" | "vault.receive" => self.vault(method, args),
            "events.wait" => Ok(self.events.listen(args, cancel, &self.stop)),
            "pool.status" | "pool.usage" => self.summary(),
            method if method.starts_with("binding.") => self.application(method, args),
            "settings.get" => Ok(serde_json::to_value(&*self.config())?),
            "settings.preview" | "settings.apply" if args.get("transfer").is_some() => {
                self.change_policy(method, args)
            }
            "transfer.control" => self.change_policy(method, args),
            "transfer.summary" => self.transfer_summary(),
            "activity.page" => self.activity_page(args),
            "transfer.page" => self.transfer_page(args),
            "transfer.issues" => self.transfer_issues(args),
            "transfer.seen" => self.seen_issues(args),
            "pin.enqueue" | "transfer.attach" => self.attach_batch(method, args),
            "transfer.begin" | "transfer.finish" => self.copy_operation(method, args),
            "transfer.retryItems" => self.retry_items(args),
            "transfer.result" => {
                ensure!(args["pool"] == self.config().pool, "pool changed");
                self.transfer_result(string(args, "operation")?)
            }
            "mount.start" | "mount.stop" | "mount.remount" | "settings.preview"
            | "settings.apply" => self.mount_control(method, args),
            "doctor" => self.doctor(),
            "metrics.snapshot" => {
                let mut counters = self.metrics.snapshot();
                if let Some(stats) = self.drive.download_metrics() {
                    counters["media"] = stats;
                }
                Ok(counters)
            }
            "metrics.db.start" if self.config().demo => {
                self.db.trace.start();
                Ok(ok)
            }
            "metrics.db.finish" if self.config().demo => Ok(self.db.trace.finish()),
            "cache.stats" => self.cache_stats(),
            "cache.clean" => self.clean_cache(),
            "cache.relocate" => {
                self.relocate_cache(&local_file(args, "path")?, args["revision"].as_u64())
            }
            "index.backup" => Ok(json!({"path":self.backup_index()?})),
            "pool.export" => self.export_map(&local_file(args, "to")?),
            "pool.reconcile" => {
                self.reconcile_map(&local_file(args, "from")?, args["apply"] == true)
            }
            "pool.stop" => {
                ensure!(
                    !self.service,
                    "use Windows Service Control Manager to stop this service"
                );
                ensure!(
                    self.handles.lock().is_empty(),
                    "close open pool files first"
                );
                self.flush_all()?;
                self.stop.store(true, Ordering::Relaxed);
                Ok(ok)
            }
            "pool.online" => {
                let online = args["online"].as_bool().context("online must be boolean")?;
                if self.online.swap(online, Ordering::Relaxed) != online {
                    self.traffic.reset_rates(false, [true, true]);
                }
                self.traffic.wake();
                self.pin_wake.notify_all();
                self.events
                    .publish("network", json!({"online":self.online()}));
                Ok(ok)
            }
            "account.list" => Ok(self.summary()?["accounts"].take()),
            "account.rename" | "account.setPrimary" | "account.reserve" => {
                self.edit_member(alias()?, method, args)
            }
            "account.removePlan" => self.remove_plan(alias()?),
            "account.remove" => self.remove_member(alias()?, args, cancel),
            "account.key" => Ok(json!({"alias":self.member_key(string(args,"sub")?)?})),
            "account.check" => {
                self.check_member(alias()?, string(args, "sub")?)?;
                Ok(ok)
            }
            "account.add" => {
                check_alias(alias()?)?;
                ensure!(!self.config().demo, "cannot add Google accounts to a lab");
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
                if full {
                    self.prepare_rebuild()?;
                }
                let mut errors = Vec::new();
                let all = db::accounts(&self.db.lock())?;
                for a in all.into_iter().filter(|a| {
                    a.active()
                        && args["alias"]
                            .as_str()
                            .is_none_or(|s| s.eq_ignore_ascii_case(&a.alias))
                }) {
                    if let Err(err) = self.sync_account(&a.alias, full) {
                        errors.push(format!("{}: {err}", a.alias));
                    }
                }
                ensure!(errors.is_empty(), "{}", errors.join(", "));
                self.summary()
            }
            "directory.bind" => {
                self.bind_folder(string(args, "path")?, alias()?)?;
                Ok(ok)
            }
            "directory.entries" => {
                let path = self.config().path(string(args, "path")?)?;
                let c = self.db.lock();
                let mut query = c.prepare_cached(
                    "SELECT name,json_extract(data,'$.path'),account,state,dir,remote!=''
                     FROM nodes WHERE parent=? AND deleted=0 AND name>? AND (dir=0 OR state!='clean')
                     ORDER BY name LIMIT 4096",
                )?;
                let mut rows = query.query([
                    lower(&path),
                    args["after"].as_str().unwrap_or("").to_owned(),
                ])?;
                let mut entries = Vec::new();
                let mut last = String::new();
                while let Some(row) = rows.next()? {
                    last = row.get(0)?;
                    let key: String = row.get(1)?;
                    entries.push(json!({
                        "name":key.rsplit('/').next(),
                        "account":row.get::<_,String>(2)?,
                        "state":row.get::<_,String>(3)?,
                        "directory":row.get::<_,bool>(4)?,
                        "remote":row.get::<_,bool>(5)?
                    }));
                }
                Ok(json!({"next":(entries.len()==4096).then_some(last),"items":entries}))
            }
            "directory.states" => {
                let path = self.config().path(string(args, "path")?)?;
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
            "directory.usage" => self.folder_usage(string(args, "path")?, cancel),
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
                    let n = pick()?;
                    let mut status = self.info(&n)?;
                    if args["inspect"] == true && n.dir && !source(&n.path) {
                        // Include size-only commits. This is an invalidation hint,
                        // never a cached directory size or a synchronization token.
                        status["index_activity"] =
                            json!([self.events.cursor().0, self.db.lock().total_changes()]);
                    }
                    Ok(status)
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
            "file.head" => Ok(json!(self.head(&pick()?)?)),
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
                let mut temp =
                    tempfile::NamedTempFile::new_in(self.config().cache.join("staging"))?;
                let claim = self.allocating.track(temp.path(), n.size);
                self.copy_content(&n, temp.as_file_mut())?;
                drop(claim);
                temp.as_file().sync_all()?;
                let new = self.create_with(string(args, "to")?, false, None, Some(temp))?;
                self.info(&new)
            }
            "file.export" | "file.revision" | "file.download" => {
                let n = pick()?;
                ensure!(
                    !n.dir && !n.deleted && (method == "file.download" || self.online()),
                    "unavailable"
                );
                let path = local_file(args, "to")?;
                let mut temp =
                    tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
                if method == "file.revision"
                    || (method == "file.download" && args.get("revision").is_some())
                {
                    self.save_revision(
                        &n,
                        args,
                        method == "file.download",
                        temp.as_file_mut(),
                        cancel,
                    )?;
                } else if method == "file.download" {
                    self.copy_content(&n, temp.as_file_mut())?;
                } else {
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
                }
                ensure!(
                    !cancel.load(std::sync::atomic::Ordering::Relaxed),
                    "cancelled"
                );
                temp.as_file().sync_all()?;
                temp.persist_noclobber(&path)?;
                Ok(json!({"path":path}))
            }
            "file.revisions" => {
                let n = pick()?;
                self.revision_list(&n)
            }
            "duplicate.start" | "duplicate.page" | "duplicate.cancel" | "duplicate.locate" => {
                self.report_call(method, args)
            }
            "shortcut.resolve" | "shortcut.preview" | "shortcut.create" => {
                self.shortcut_call(method, args, cancel)
            }
            "search.content" => self.search_content(args, cancel),
            "search.query" => Ok(json!(self.search_filtered(
                string(args, "query")?,
                args["limit"].as_u64().unwrap_or(200) as usize,
                args["root"].as_str(),
                args["hidden"] != false,
                arke_query(args)?,
                cancel
            )?)),
            "transfer.list" => {
                let list: Vec<Node> = db::many(
                    &self.db.lock(),
                    "SELECT data FROM nodes INDEXED BY outstanding WHERE state NOT IN ('clean','trashed','removed','replaced') ORDER BY updated LIMIT ?",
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
                let includes = match args.get("include") {
                    Some(v) => serde_json::from_value::<Vec<String>>(v.clone())?,
                    None => Vec::new(),
                };
                let (node, manifest) =
                    self.snapshot_with(&local_file(args, "source")?, &includes)?;
                Ok(
                    json!({"id":node.id,"path":self.config().windows_path(&node.path),"files":manifest.files.len(),"dependencies":manifest.dependencies}),
                )
            }
            "snapshot.restore" => Ok(json!(
                self.restore_snapshot(string(args, "id")?, &local_file(args, "to")?)?
            )),
            "snapshot.diff" => self.diff_snapshots(string(args, "left")?, string(args, "right")?),
            "snapshot.export" => {
                let to = local_file(args, "to")?;
                Ok(json!({"files":self.export_snapshot(string(args,"id")?,&to)?,"path":to}))
            }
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
            // Deterministic metadata only, for the desktop benchmark. A lab
            // has a separate database and never uses Google credentials.
            "lab.fixture" if self.config().demo && !self.service => {
                let c = self.db.lock();
                let tx = c.unchecked_transaction()?;
                for count in [100, 10_000] {
                    let path = format!("/bench-{count}");
                    ensure!(db::lookup(&tx, &path)?.is_none(), "fixture already exists");
                    db::save(&tx, &Node::new(&path, true))?;
                    for i in 0..count {
                        let mut n = Node::new(&format!("{path}/file-{i:05}.txt"), false);
                        n.account = if i % 2 == 0 { "A" } else { "B" }.into();
                        n.remote = format!("bench-{count}-{i}");
                        db::save(&tx, &n)?;
                    }
                }
                tx.commit()?;
                Ok(json!({"entries":10100}))
            }
            "lab.fault" if self.config().demo => {
                crate::provider::Lab::new(&self.home)?
                    .fault(alias()?, args["message"].as_str().unwrap_or(""))?;
                Ok(ok)
            }
            "lab.quota" if self.config().demo => {
                let bytes = args["capacity"].as_u64().context("capacity required")?;
                crate::provider::Lab::new(&self.home)?.set_limit(alias()?, bytes)?;
                self.quota(alias()?)?;
                Ok(ok)
            }
            _ => bail!("unknown or unavailable method: {method}"),
        }
    }
}
