use super::*;
use rusqlite::{OptionalExtension, params};
use state::Agent;

/// Run in the owner's session, including when the volume runs as a service.
pub fn command(home: &Path, method: &str, args: &Value) -> Result<Value> {
    let peer = Session(home);
    let dir = state::directory(home)?;
    if method == "binding.list" && !dir.join("state.sqlite3").is_file() {
        let status = peer.call("pool.status", &json!({}))?;
        ensure!(
            status["owner"] == security::sid()?,
            "only the pool owner manages bindings"
        );
        return Ok(json!({"items":[]}));
    }
    let agent = Agent::open(&peer, home, dir)?;
    agent.invoke(method, args)
}

fn summary(local: &Tree, cloud: &Tree) -> Value {
    let mut up = 0;
    let mut down = 0;
    let mut overlap = 0;
    for (path, e) in local {
        if cloud.contains_key(path) {
            overlap += 1;
        } else {
            up += e.bytes;
        }
    }
    for (path, e) in cloud {
        if !local.contains_key(path) {
            down += e.bytes;
        }
    }
    json!({"local":local.len(),"cloud":cloud.len(),"local_bytes":local.values().map(|e|e.bytes).sum::<u64>(),
        "upload":up,"download":down,"same_name":overlap,"delete":0})
}
fn fingerprint(b: &Binding, local: &Tree, cloud: &Catalog) -> Result<String> {
    digest_of(&(
        &b.identity,
        local,
        &cloud.items,
        &cloud.root,
        &cloud.members,
        cloud.pending,
        &cloud.unavailable,
    ))
}
impl Agent<'_> {
    pub fn invoke(&self, method: &str, args: &Value) -> Result<Value> {
        crate::protection::check_request(args)?;
        match method {
            "binding.list" => {
                return Ok(
                    json!({"items":self.active()?.iter().map(|b|self.view(b)).collect::<Vec<_>>()}),
                );
            }
            "binding.status" => return Ok(self.view(&self.one(args)?)),

            _ => {}
        }
        let _guard = self.exclusive()?;
        let key = match method {
            "binding.apply" | "binding.restore" => Some(argument(args, "token")?),
            "binding.control" | "binding.rebind" => Some(argument(args, "op")?),
            _ => None,
        };
        let request = digest_of(&(
            method,
            args.get("id"),
            args.get("action"),
            args.get("revision"),
            args.get("token"),
            args.get("local"),
            args.get("confirm"),
            args.get("version"),
        ))?;
        if let Some(key) = key {
            let old: Option<(String, String)> = self
                .db
                .query_row(
                    "SELECT request,result FROM controls WHERE op=?",
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((original, reply)) = old {
                ensure!(request == original, "operation ID already used");
                return Ok(serde_json::from_str(&reply)?);
            }
        }
        let result = match method {
            "binding.preview" => self.preview(args)?,
            "binding.apply" => self.apply(args)?,
            "binding.rebind" | "binding.control" => self.control(method, args)?,
            "binding.versions" => self.versions(&self.one(args)?)?,
            "binding.backup" => self.backup()?,
            "binding.restorePreview" => self.restore_preview(args)?,
            "binding.restore" => self.restore(args)?,
            "binding.recover" => self.recover(args)?,
            "binding.watch" => self.cycle()?,
            "binding.location" => versions::location(&self.cfg)?,
            _ => bail!("unsupported application sync command"),
        };
        if let Some(key) = key {
            self.db.execute(
                "INSERT INTO controls VALUES(?,?,?)",
                params![key, request, result.to_string()],
            )?;
        }
        if matches!(
            method,
            "binding.apply" | "binding.control" | "binding.rebind" | "binding.recover"
        ) {
            fs::write(self.dir.join("refresh"), [])?;
        }
        Ok(result)
    }
    pub fn source(&self, path: &Path, cloud: &str, except: &str) -> Result<PathBuf> {
        let path = local::root(path, &self.cfg, &[self.home, &self.dir])?;
        for old in self.active()? {
            if old.id == except {
                continue;
            }
            let history = old
                .local
                .parent()
                .context("missing parent")?
                .join(format!(".adp-history-{}", old.id));
            ensure!(
                !local::overlaps(&old.local, &path) && !local::overlaps(&history, &path),
                "local folders overlap"
            );
            ensure!(
                !under(&lower(&old.cloud), &lower(cloud))
                    && !under(&lower(cloud), &lower(&old.cloud)),
                "cloud folders overlap"
            );
        }
        Ok(path)
    }
    pub fn preview(&self, args: &Value) -> Result<Value> {
        let mode = serde_json::from_value(args.get("mode").cloned().unwrap_or(json!("sync")))?;
        if mode == Mode::Mapping {
            ensure!(
                self.cfg.mount_type == "disk",
                "mapping requires a fixed volume"
            );
        }
        let cloud = self.cfg.path(argument(args, "cloud")?)?;
        ensure!(
            cloud != "/" && !source(&cloud),
            "choose a writable subfolder"
        );
        let path = self.source(Path::new(argument(args, "local")?), &cloud, "")?;
        if mode != Mode::Hana {
            ensure!(
                !path
                    .components()
                    .any(|c| matches!(c.as_os_str().to_str(), Some(".hanako-cn" | ".hanako"))),
                "use encrypted Hana-CN versions for this folder"
            );
        }

        let remote = catalog(self.peer, &json!({"pool":self.cfg.pool,"cloud":cloud}))?;
        let mut b = Binding {
            id: uuid(),
            mode,
            owner: self.owner.clone(),
            pool: self.cfg.pool.clone(),
            local: path.clone(),
            cloud,
            identity: local::inspect(&path, false)?.id,
            node: remote.root.clone(),
            revision: 1,
            name: args["name"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| path.file_name().unwrap().to_string_lossy().into_owned()),
            members: remote.members.clone(),
            phase: "queued".into(),
            ..Default::default()
        };
        if mode == Mode::Hana {
            ensure!(
                remote.items.is_empty(),
                "select an empty cloud folder or use your recovery kit"
            );
            b.app_version = versions::check_selection(&b, &self.cfg)?;
        }
        let local = local::scan(&path, &Tree::new(), false, mode == Mode::Sync)?;
        let mut report = summary(&local, &remote.items);
        if mode != Mode::Hana {
            let files: BTreeMap<_, _> = local
                .iter()
                .filter(|(k, _)| !remote.items.contains_key(*k))
                .map(|(k, v)| (k, v.bytes))
                .collect();
            if !files.is_empty() && files.len() <= 1000 {
                let estimate = self.peer.call(
                    "binding.previewPlacement",
                    &json!({"pool":self.cfg.pool,"cloud":&b.cloud,"files":files}),
                )?;
                report["placement"] = estimate["items"].clone();
            }
        }
        report["token"] = json!(self.preview_ticket(&b, &fingerprint(&b, &local, &remote)?)?);
        report["local_free"] = json!(fs2::available_space(&path)?);
        report["available"] = self.status["available"].clone();
        report["largest"] = self.status["largest"].clone();
        report["unavailable"] = json!(remote.unavailable);
        report["pending"] = json!(remote.pending);
        report["binding"] = self.view(&b);
        Ok(report)
    }
    fn apply(&self, args: &Value) -> Result<Value> {
        let (mut b, sum) = self.ticket::<Binding>(args)?;
        ensure!(
            self.cfg.pool == b.pool && b.owner == self.owner,
            "wrong pool or user"
        );
        if let Some(old) = self.active()?.into_iter().find(|v| v.id == b.id) {
            return Ok(self.view(&old));
        }
        self.source(&b.local, &b.cloud, "")?;
        local::verify_root(&b)?;
        // A previous invocation may have registered the directory just
        // before its reply was lost. Reuse that identity, never create it again.
        let rows = self.peer.call("binding.list", &json!({"pool":b.pool}))?;
        if let Some(v) = rows["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == b.id)
        {
            ensure!(
                v["revision"] == 1 && v["mode"] == b.mode.name(),
                "binding changed after preview"
            );
            b.node = argument(v, "node")?.to_owned();
            if b.mode == Mode::Hana {
                self.enroll(&mut b, args)?;
            }
            self.report(&b)?;
            return Ok(self.view(&b));
        }
        let local = local::scan(&b.local, &Tree::new(), false, b.mode == Mode::Sync)?;
        let remote = catalog(self.peer, &json!({"pool":b.pool,"cloud":b.cloud}))?;
        ensure!(
            remote.pending == 0 && remote.unavailable.is_empty(),
            "wait for pending transfers and unavailable accounts"
        );
        ensure!(
            sum == fingerprint(&b, &local, &remote)?,
            "preview changed, preview again"
        );
        if b.mode == Mode::Hana {
            b.app_version = versions::check_selection(&b, &self.cfg)?;
            self.enroll(&mut b, args)?;
        }
        let ack = self.peer.call("binding.register", &b.remote())?;
        b.node = argument(&ack, "node")?.to_owned();
        self.report(&b)?;
        Ok(self.view(&b))
    }
    fn control(&self, method: &str, args: &Value) -> Result<Value> {
        let mut b = self.one(args)?;
        ensure!(args["revision"] == b.revision, "binding changed, refresh");
        let action = if method == "binding.rebind" {
            "rebind"
        } else {
            argument(args, "action")?
        };
        ensure!(
            !b.recovery_only || matches!(action, "detach" | "rebind"),
            "restore a verified copy and rebind it before syncing"
        );
        match action {
            "pause" | "resume" | "rebind" | "accept_members" => {
                if action == "rebind" {
                    ensure!(b.mapped.is_none(), "restore a mapped folder first");
                    let next = self.source(Path::new(argument(args, "local")?), &b.cloud, &b.id)?;
                    ensure!(
                        !local::overlaps(&next, &b.local),
                        "choose a separate folder"
                    );
                    if b.mode == Mode::Hana {
                        let mut other = b.clone();
                        other.local = next.clone();
                        versions::check_selection(&other, &self.cfg)?;
                        b.selection = args["version"].as_str().unwrap_or_default().to_owned();
                        self.check_rebind(&b, &next)?;
                        b.recovery_only = false;
                    } else {
                        let base = self.baseline(&b)?;
                        let tree = local::scan(&next, &Tree::new(), true, b.mode == Mode::Sync)?;
                        ensure!(
                            b.last_success > 0
                                && tree.len() == base.len()
                                && base
                                    .iter()
                                    .all(|(k, p)| tree.get(k).is_some_and(|e| e.same(&p.local))),
                            "new folder must match the verified version"
                        );
                    }
                    b.local = next;
                    b.identity = local::inspect(&b.local, false)?.id;
                } else if action == "accept_members" {
                    let remote = catalog(self.peer, &b.remote())?;
                    ensure!(
                        args["confirm"] == remote.members && remote.unavailable.is_empty(),
                        "review changed accounts"
                    );
                    b.members = remote.members;
                    // Removed accounts must never make old files look like local deletes.
                    self.remember(&b, &reconcile::Baseline::new(), &[])?;
                } else {
                    b.paused = action == "pause";
                }
                self.peer.call("binding.state", &b.remote())?;
                b.revision += 1;
                b.phase = if b.paused { "paused" } else { "queued" }.into();
                b.detail = json!({});
                self.report(&b)?;
            }
            "sync" | "approve" | "keep_both" => {
                ensure!(!b.paused, "resume this binding first");
                if action != "sync" {
                    let token = argument(args, "confirm")?;
                    ensure!(
                        b.detail["confirm"] == token,
                        "review the current changes first"
                    );
                    let changes: BTreeMap<String, String> =
                        serde_json::from_value(b.detail["decisions"].clone())?;
                    ensure!(
                        action == "approve" && b.phase == "deletions"
                            || action == "keep_both" && b.phase == "conflict",
                        "action does not match the preview"
                    );
                    b.approved.extend(changes);
                    self.save(&b)?;
                }
                self.process(&mut b)?;
            }
            "detach" => {
                if b.mapped.is_some() {
                    self.unmap(&mut b)?;
                }
                self.peer.call("binding.detach", &b.remote())?;
                self.db
                    .execute("DELETE FROM bindings WHERE id=?", [&b.id])?;
                return Ok(json!({"detached":true,"local":b.local,"cloud":b.cloud}));
            }
            _ => bail!("unsupported binding action"),
        }
        Ok(self.view(&b))
    }
}
