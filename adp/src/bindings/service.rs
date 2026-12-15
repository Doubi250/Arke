//! The management pipe already restricts callers to the pool owner. There
//! is deliberately no operation here that opens a caller-supplied local path.
use super::*;
use crate::{
    db,
    engine::{Engine, bucket},
    traffic::Lane,
};
use rusqlite::{Connection, OptionalExtension, params};
use tempfile::NamedTempFile;

fn folder(path: &str) -> Result<()> {
    ensure!(
        path != "/" && !source(path),
        "select a writable subfolder of the unified drive"
    );
    Ok(())
}
fn projected(c: &Connection, n: &Node) -> Result<Entry> {
    let digest = if n.dir {
        String::new()
    } else {
        db::object(c, &n.account, &n.remote)?
            .filter(|o| o.matches_version(&n.version))
            .map(|o| o.sha256_checksum.to_ascii_lowercase())
            .unwrap_or_default()
    };
    Ok(Entry {
        id: n.id.clone(),
        dir: n.dir,
        bytes: n.size,
        modified: n.modified,
        digest,
        account: n.account.clone(),
        remote: n.remote.clone(),
        version: n.version.clone(),
        generation: n.generation,
        attributes: n.attr,
    })
}
fn resolve(c: &Connection, id: &str) -> Result<Node> {
    let n = db::node(c, id)?;
    ensure!(
        n.dir && !n.readonly && !n.deleted && !n.virtual_doc(),
        "binding root unavailable"
    );
    folder(&n.path)?;
    Ok(n)
}
pub(crate) fn summaries(engine: &Engine, c: &Connection) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    let mut q = c.prepare(
        "SELECT id,mode,node,revision,paused,summary FROM app_roots WHERE owner=? ORDER BY rowid",
    )?;
    let mut rows = q.query([&engine.owner])?;
    while let Some(r) = rows.next()? {
        let node: String = r.get(2)?;
        let path = db::get(c, &node)?
            .filter(|n| !n.deleted)
            .map(|n| engine.config().windows_path(&n.path));
        items.push(json!({"id":r.get::<_,String>(0)?,"mode":r.get::<_,String>(1)?,
                        "node":node,"cloud":path,"revision":r.get::<_,i64>(3)?,"paused":r.get::<_,bool>(4)?,
                        "status":serde_json::from_str::<Value>(r.get_ref(5)?.as_str()?)?}));
    }

    Ok(items)
}
impl Engine {
    fn bound_folder(&self, args: &Value, write: bool) -> Result<(Node, Mode)> {
        let c = self.db.lock();
        let (node, rev, mode, paused) = c.query_row(
            "SELECT node,revision,mode,paused FROM app_roots WHERE id=? AND owner=?",
            params![argument(args, "id")?, self.owner],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )?;
        ensure!(args["revision"] == rev, "binding changed, refresh");
        if write {
            ensure!(
                !paused && self.online() && !self.background_paused(),
                "background sync paused"
            );
        }
        Ok((resolve(&c, &node)?, serde_json::from_value(json!(mode))?))
    }
    fn application_tree(&self, args: &Value) -> Result<Value> {
        let bound = if args["id"].is_string() {
            Some(self.bound_folder(args, false)?.0)
        } else {
            None
        };
        let c = self.db.lock();
        let path = match &bound {
            Some(root) => root.path.clone(),
            None => self.config().path(argument(args, "cloud")?)?,
        };
        folder(&path)?;
        let mut keys = db::accounts(&c)?
            .into_iter()
            .map(|a| (a.alias, a.sub))
            .collect::<Vec<_>>();
        keys.sort();
        let sequence = c.query_row("SELECT val FROM revisions WHERE id=1", [], |r| r.get(0))?;
        let mut result = Catalog {
            path: path.clone(),
            root: String::new(),
            items: Tree::new(),
            pending: 0,
            cursor: None,
            sequence,
            members: digest_of(&keys)?,
            unavailable: db::accounts(&c)?
                .into_iter()
                .filter(|a| !a.active())
                .map(|a| a.alias)
                .collect(),
        };
        let Some(root) = db::lookup(&c, &path)? else {
            ensure!(bound.is_none(), "binding root unavailable");
            return Ok(serde_json::to_value(result)?);
        };
        ensure!(
            root.dir && !root.readonly && bound.as_ref().is_none_or(|n| n.id == root.id),
            "folder changed or read-only"
        );
        result.root = root.id;
        if args["cursor"].is_null() {
            result.pending=usize::from(root.state!="clean")+c.query_row(
                "SELECT count(*) FROM nodes INDEXED BY outstanding WHERE deleted=1 AND state NOT IN ('clean','trashed','removed','replaced') AND key>=?1||'/' AND key<?1||'0'",
                [lower(&root.path)],|r|r.get::<_,i64>(0))? as usize;
        }
        let key = lower(&root.path);
        let after = args["cursor"].as_str().unwrap_or_default();
        let mut stmt = c.prepare_cached(
            "SELECT key,data FROM nodes
            WHERE deleted=0 AND key>=?1||'/' AND key<?1||'0' AND key>?2 ORDER BY key LIMIT 1001",
        )?;
        let mut rows = stmt.query(params![key, after])?;
        let mut last = String::new();
        let mut index = 0;
        while let Some(row) = rows.next()? {
            if index == 1000 {
                result.cursor = Some(last);
                break;
            }
            last = row.get(0)?;
            index += 1;
            let n: Node = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            if n.state != "clean" {
                result.pending += 1;
            }
            ensure!(
                !n.virtual_doc() && !n.readonly,
                "unsupported or read-only cloud item"
            );
            let relative = n
                .path
                .strip_prefix(&root.path)
                .context("cloud root changed")?
                .trim_start_matches('/');
            result.items.insert(relative.to_owned(), projected(&c, &n)?);
        }
        Ok(serde_json::to_value(result)?)
    }
    fn register_application(&self, args: &Value) -> Result<Value> {
        let mode: Mode = serde_json::from_value(args["mode"].clone())?;
        let id = uuid::Uuid::parse_str(argument(args, "id")?)?.to_string();
        let key = uuid::Uuid::parse_str(argument(args, "local_key")?)?.to_string();
        let cloud = self.config().path(argument(args, "cloud")?)?;
        folder(&cloud)?;
        if mode == Mode::Mapping {
            ensure!(
                self.config().mount_type == "disk",
                "mapping requires a fixed volume"
            );
        }
        let existing: Option<(String, String, String)> = self
            .db
            .lock()
            .query_row(
                "SELECT node,mode,local_key FROM app_roots WHERE id=?",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((node, kind, identity)) = existing {
            ensure!(
                kind == mode.name() && key == identity,
                "different binding already registered"
            );
            return Ok(json!({"node":node}));
        }
        let _register = self.registration.lock();
        {
            let c = self.db.lock();
            for entry in c
                .prepare("SELECT node FROM app_roots")?
                .query_map([], |r| r.get::<_, String>(0))?
            {
                let root = resolve(&c, &entry?)?;
                ensure!(
                    !under(&lower(&cloud), &lower(&root.path))
                        && !under(&lower(&root.path), &lower(&cloud)),
                    "overlapping cloud folder"
                );
            }
        }
        let mut path = String::new();
        for name in cloud.trim_start_matches('/').split('/') {
            path = child(&path, name);
            let exists = db::lookup(&self.db.lock(), &path)?;
            match exists {
                Some(n) => ensure!(n.dir && !n.readonly, "not a writable directory"),
                None => {
                    self.create(&path, true)?;
                }
            }
        }
        let root = self.stat(&cloud)?;
        if let Some(expected) = args["node"].as_str().filter(|s| !s.is_empty()) {
            ensure!(expected == root.id, "cloud directory changed");
        }
        self.db.lock().execute("INSERT INTO app_roots(id,owner,mode,node,local_key,revision,paused,summary) VALUES(?,?,?,?,?,1,0,'{}')",
            params![id,self.owner,mode.name(),root.id,key])?;
        self.events.publish("binding", json!({"id":id}));
        Ok(json!({"node":root.id,"revision":1}))
    }
    pub(crate) fn application(&self, method: &str, args: &Value) -> Result<Value> {
        ensure!(
            self.validation.is_none(),
            "bindings disabled in acceptance mode"
        );
        ensure!(args["pool"] == self.config().pool, "wrong drive pool");
        match method {
            "binding.tree" => self.application_tree(args),
            "binding.register" => self.register_application(args),
            "binding.previewPlacement" => {
                let c = self.db.lock();
                let cloud = self.config().path(argument(args, "cloud")?)?;
                folder(&cloud)?;
                let mut accounts = db::accounts(&c)?;
                let policy = &self.config().placement;
                let mut parents = BTreeMap::new();
                let mut rows = Vec::new();
                let entries: BTreeMap<String, u64> = serde_json::from_value(args["files"].clone())?;
                for (key, size) in entries {
                    let path = child(&cloud, relative(&key)?);
                    let preferred = if let Some(n) = db::lookup(&c, parent(&path))? {
                        crate::accounts::preference(&c, &n, policy)?
                    } else {
                        parents.get(parent(&path)).cloned().unwrap_or_default()
                    };
                    let target = choose_by(&accounts, &preferred, size, policy)
                        .ok()
                        .map(|v| v.alias.clone());
                    if let Some(alias) = &target {
                        let a = accounts.iter_mut().find(|a| &a.alias == alias).unwrap();
                        a.reserved += size;
                        if policy == "primary" {
                            parents.insert(path, alias.clone());
                        }
                    }
                    rows.push((key, target));
                }
                Ok(json!({"items":rows}))
            }
            "binding.list" => Ok(json!({"items":summaries(self,&self.db.lock())?})),
            "binding.state" | "binding.report" | "binding.detach" => {
                let id = argument(args, "id")?;
                let revision = args["revision"]
                    .as_i64()
                    .context("missing binding revision")?;
                let c = self.db.lock();
                let affected = match method {
                    "binding.state"=>c.execute("UPDATE app_roots SET paused=?,local_key=?,revision=revision+1 WHERE id=? AND owner=? AND revision=?",
                        params![args["paused"]==true,argument(args,"local_key")?,id,self.owner,revision])?,
                    "binding.report"=>{
                        let report=json!({"phase":args["phase"],"pending":args["pending"],"blocked":args["blocked"],
                            "last_success":args["last_success"],"versions":args["versions"],"bytes":args["bytes"]});
                        c.execute("UPDATE app_roots SET summary=? WHERE id=? AND owner=? AND revision=?",
                            params![report.to_string(),id,self.owner,revision])?
                    }
                    _=>c.execute("DELETE FROM app_roots WHERE id=? AND owner=? AND revision=?",params![id,self.owner,revision])?,
                };
                ensure!(
                    affected == 1
                        || method=="binding.state" && c.query_row(
                            "SELECT EXISTS(SELECT 1 FROM app_roots WHERE id=? AND owner=? AND paused=? AND local_key=? AND revision=?)",
                            params![id,self.owner,args["paused"]==true,argument(args,"local_key")?,revision+1], |r|r.get::<_,bool>(0))?
                        || method == "binding.detach"
                            && !c.query_row(
                                "SELECT EXISTS(SELECT 1 FROM app_roots WHERE id=?)",
                                [id],
                                |r| r.get::<_, bool>(0)
                            )?,
                    "binding revision changed"
                );
                drop(c);
                self.events
                    .publish("binding", json!({"id":id,"phase":args["phase"]}));
                Ok(json!({"ok":true}))
            }
            "binding.mutate" => {
                let (root, mode) = self.bound_folder(args, true)?;
                let name = relative(argument(args, "relative")?)?;
                let path = child(&root.path, name);
                ensure!(
                    mode != Mode::Hana,
                    "encrypted application versions are immutable"
                );
                match argument(args, "action")? {
                    "mkdir" => {
                        self.create(&path, true)?;
                    }
                    "move" | "trash" => {
                        let n = self.checked_application_node(&path, args)?;
                        if args["action"] == "move" {
                            let target = child(&root.path, relative(argument(args, "target")?)?);
                            self.rename_if_current(
                                &n.id,
                                &target,
                                false,
                                Some(&n),
                                crate::changes::Origin::Service,
                            )?;
                        } else {
                            self.delete_if_current(
                                &n.id,
                                Some(&n),
                                crate::changes::Origin::Service,
                            )?;
                        }
                    }
                    "pin" => {
                        let n = self.checked_application_node(&path, args)?;
                        self.pin(&n.id, true)?;
                    }
                    _ => bail!("unknown binding action"),
                }
                Ok(json!({"ok":true}))
            }
            "binding.pin" => {
                let (root, mode) = self.bound_folder(args, true)?;
                ensure!(mode == Mode::Mapping, "not a mapped directory");
                self.pin(&root.id, true)?;
                Ok(json!({"ok":true}))
            }
            _ => bail!("unsupported binding method"),
        }
    }
    fn checked_application_node(&self, path: &str, args: &Value) -> Result<Node> {
        let n = self.stat(path)?;
        let expected: Entry = serde_json::from_value(args["expected"].clone())?;
        ensure!(expected.current(&n), "remote file changed");
        Ok(n)
    }
    pub(crate) fn application_input(&self, args: &Value, temp: NamedTempFile) -> Result<Value> {
        ensure!(
            self.validation.is_none() && args["pool"] == self.config().pool,
            "wrong drive pool"
        );
        let (root, mode) = self.bound_folder(args, true)?;
        let name = relative(argument(args, "relative")?)?;
        let op = uuid::Uuid::parse_str(argument(args, "op")?)?.to_string();
        let path = child(&root.path, name);
        self.permit_write(&path)?;
        let size = temp.as_file().metadata()?.len();
        ensure!(
            args["bytes"] == size && args["digest"] == hash_file(temp.path())?,
            "source changed before delivery"
        );
        if mode == Mode::Hana {
            ensure!(
                super::versions::valid_object(name, temp.path())? && args["expected"].is_null(),
                "expected new encrypted object"
            );
        }
        let node = if args["expected"].is_null() {
            self.create_input(
                &path,
                false,
                None,
                Some(temp),
                (mode == Mode::Hana).then_some(root.id.as_str()),
                crate::changes::Origin::Service,
            )?
        } else {
            let old = self.checked_application_node(&path, args)?;
            self.mount.cached.wait_released(&[&old.id]);
            let _guard = self.writes[bucket(&old.id)].lock();
            let c = self.db.lock();
            let mut n = db::node(&c, &old.id)?;
            ensure!(
                !n.dir
                    && !n.deleted
                    && n.path == path
                    && n.state == "clean"
                    && old.version == n.version
                    && old.generation == n.generation
                    && !self.mount.cached.contains(&n.id)
                    && !self.handles.lock().contains_key(&n.id)
                    && !self.active.lock().contains(&n.id),
                "changed or in use"
            );
            db::ordinary(&c, &n.path)?;
            db::writable(&c, &n)?;
            let staged = self.dirty(&n.id);
            temp.persist_noclobber(&staged)?;
            n.mark("dirty");
            n.size = size;
            n.modified = now();
            if let Err(e) = db::save(&c, &n) {
                crate::cache::unlink(&staged)?;
                return Err(e);
            }
            drop(c);
            self.notify(&n.path);
            n
        };
        self.db.lock().execute(
            "INSERT OR REPLACE INTO app_jobs(node,binding,op,generation) VALUES(?,?,?,?)",
            params![node.id, argument(args, "id")?, op, node.generation as i64],
        )?;
        Ok(json!({"id":node.id,"generation":node.generation}))
    }
    pub(crate) fn application_output(
        &self,
        method: &str,
        args: &Value,
        to: &Path,
    ) -> Result<Value> {
        ensure!(
            self.validation.is_none() && args["pool"] == self.config().pool,
            "wrong drive pool"
        );
        let root = if method == "binding.verifyKit" {
            let path = self.config().path(argument(args, "cloud")?)?;
            folder(&path)?;
            let root = self.stat(&path)?;
            let name = argument(args, "relative")?;
            ensure!(
                root.dir
                    && !root.readonly
                    && args["archive"] == root.id
                    && name.ends_with(".commit.age")
                    && super::package::object_id(name).is_ok(),
                "expected a version commit"
            );
            root
        } else {
            self.bound_folder(args, false)?.0
        };
        ensure!(
            self.online() && !self.background_paused(),
            "background sync paused"
        );
        let path = child(&root.path, relative(argument(args, "relative")?)?);
        let n = self.checked_application_node(&path, args)?;
        ensure!(!n.dir, "select a file");
        let mut out = fs::File::create_new(to)?;
        self.traffic
            .run(Lane::Background, &n, || self.copy_content(&n, &mut out))?;
        out.sync_all()?;
        drop(out);
        self.checked_application_node(&path, args)?;
        let hash = hash_file(to)?;
        if let Some(expected) = args["expected"]["digest"]
            .as_str()
            .filter(|v| !v.is_empty())
        {
            ensure!(expected == hash, "remote checksum mismatch");
        }
        Ok(json!({"digest":hash,"bytes":n.size}))
    }
}
