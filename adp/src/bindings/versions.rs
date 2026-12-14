use super::*;
use crypto::Keys;
pub(super) use hana::{check_selection, location};
use package::{Blob, Manifest, content_equal, object_id};
use rusqlite::{OptionalExtension, params};
use state::Agent;
use std::{collections::BTreeSet, io::Read};

pub(super) fn valid_object(name: &str, path: &Path) -> Result<bool> {
    if object_id(name).is_err() {
        return Ok(false);
    }
    let mut prefix = [0u8; 22];
    fs::File::open(path)?.read_exact(&mut prefix)?;
    Ok(prefix.starts_with(b"age-encryption.org/v1\n"))
}
#[derive(Debug, Serialize, Deserialize, Clone)]
struct Record {
    id: String,
    parent: String,
    parent_hash: String,
    #[serde(default)]
    other_heads: BTreeMap<String, String>,
    created: i64,
    application: String,
    device: String,
    files: usize,
    bytes: u64,
    added: u64,
    commit: Blob,
    references: BTreeMap<String, Blob>,
    accounts: BTreeMap<String, String>,
    phase: String,
    last_restore: i64,
}
impl Record {
    fn new(m: &Manifest, dir: &Path, phase: &str) -> Result<Self> {
        let commit = Blob::of(&dir.join(m.commit()))?;
        let added = m
            .objects
            .iter()
            .filter(|(name, _)| dir.join(name).is_file())
            .map(|(_, v)| v.bytes)
            .sum::<u64>()
            + commit.bytes;
        Ok(Self {
            id: m.id.clone(),
            parent: m.parent.clone(),
            parent_hash: m.parent_hash.clone(),
            other_heads: m.other_heads.clone(),
            created: m.created,
            device: m.origin.clone(),
            application: m.application.clone(),
            files: m.files.len(),
            bytes: m.files.values().map(|e| e.bytes).sum(),
            added,
            commit,
            references: m.objects.clone(),
            accounts: BTreeMap::new(),
            phase: phase.into(),
            last_restore: 0,
        })
    }
    fn commit_name(&self) -> String {
        format!("{}.commit.age", self.id)
    }
    fn inspect(&mut self, tree: &Tree, unavailable: &[String]) -> Vec<String> {
        let mut missing = vec![];
        let marker = self.commit_name();
        for (name, blob) in self.references.iter().chain([(&marker, &self.commit)]) {
            if let Some(e) = tree.get(name).filter(|e| blob.matches(e)) {
                self.accounts.insert(name.clone(), e.account.clone());
                if !unavailable.contains(&e.account) {
                    continue;
                }
            }
            missing.push(name.clone());
        }
        missing
    }
}
impl Agent<'_> {
    fn vault(&self, b: &Binding) -> Result<PathBuf> {
        let path = self.dir.join("versions").join(&b.id);
        state::private(&path)?;
        // Tempfile atomically publishes long randomized names via MoveFileExW.
        // Give its source and destination the native extended directory prefix.
        Ok(fs::canonicalize(path)?)
    }
    fn key(&self, b: &Binding) -> Result<Keys> {
        Keys::load(&self.vault(b)?.join("key.dpapi"), b)
    }
    pub fn enroll(&self, b: &mut Binding, args: &Value) -> Result<()> {
        let kit = Path::new(argument(args, "kit")?);
        ensure!(kit.is_absolute(), "choose an absolute recovery file path");
        local::plain(kit)?;
        let parent = fs::canonicalize(kit.parent().context("choose a recovery folder")?)?;
        let kit = parent.join(kit.file_name().context("choose a recovery file")?);
        ensure!(
            !local::overlaps(&kit, &b.local)
                && !local::overlaps(&kit, &self.dir)
                && !local::overlaps(&kit, &self.cfg.cache)
                && !local::overlaps(&kit, Path::new(&self.cfg.windows_path("/"))),
            "save the recovery kit outside this profile and the pool"
        );
        let password = argument(args, "passphrase")?;
        let keys = if kit.try_exists()? {
            let keys = Keys::read_kit(&kit, password)?;
            ensure!(keys.binding == b.id, "choose a new recovery kit file");
            keys
        } else {
            let keys = Keys::generate(&b.id)?;
            keys.write_kit(&kit, password)?;
            keys
        };
        b.recovery = keys.fingerprint()?;
        keys.store(&self.vault(b)?.join("key.dpapi"))
    }
    fn record(&self, b: &Binding, r: &Record) -> Result<()> {
        self.db.execute("INSERT INTO versions VALUES(?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET phase=excluded.phase,
            metadata=excluded.metadata WHERE versions.binding=excluded.binding",
            params![r.id,b.id,r.created,r.parent,r.phase,serde_json::to_string(r)?])?;
        Ok(())
    }
    fn head(&self, b: &Binding) -> Result<Option<Record>> {
        let v: Option<String> = self
            .db
            .query_row(
                "SELECT metadata FROM versions v JOIN heads h ON v.id=h.version WHERE h.binding=?",
                [&b.id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.map(|v| serde_json::from_str(&v)).transpose()?)
    }
    fn point(&self, b: &Binding, r: &Record) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        self.record(b, r)?;
        tx.execute(
            "INSERT OR REPLACE INTO heads VALUES(?,?)",
            params![b.id, r.id],
        )?;
        tx.commit()?;
        Ok(())
    }
    fn records(&self, b: &Binding) -> Result<Vec<Record>> {
        let mut q = self.db.prepare(
            "SELECT metadata FROM versions WHERE binding=? ORDER BY created DESC,rowid DESC",
        )?;
        let mut rows = q.query([&b.id])?;
        let mut records = vec![];
        while let Some(r) = rows.next()? {
            records.push(serde_json::from_str(r.get_ref(0)?.as_str()?)?);
        }
        Ok(records)
    }
    fn read_manifest(&self, b: &Binding, keys: &Keys, record: &Record) -> Result<Manifest> {
        let path = self.vault(b)?.join(record.commit_name());
        ensure!(Blob::of(&path)? == record.commit, "version receipt changed");
        let m: Manifest = keys.verify(&path)?;
        m.validate(keys, &record.id)?;
        ensure!(m.objects == record.references, "object references changed");
        Ok(m)
    }
    fn build_version(&self, b: &mut Binding, keys: &Keys) -> Result<Option<Record>> {
        local::verify_root(b)?;
        b.app_version = check_selection(b, &self.cfg)?;
        if hana::busy(b, &self.cfg)? {
            b.set(
                "waiting_app",
                json!({"pending":1,"unprotected_since":b.last_success}),
            );
            return Ok(None);
        }
        let dir = self.vault(b)?;
        if !b.selection.is_empty() {
            let selection = b.selection.clone();
            let mut rows = self.records(b)?;
            let selected = rows
                .iter()
                .find(|r| r.id == selection && r.phase == "confirmed" && r.last_restore != 0)
                .context("restore the selected version first")?;
            let mut m = self.read_manifest(b, keys, selected)?;
            let tree = local::scan(&b.local, &Tree::new(), true, Mode::Hana)?;
            ensure!(
                content_equal(&m.files, &tree),
                "selected copy has new changes, review before switching"
            );
            let heads = tips(&rows)?;
            m.parent = selected.id.clone();
            m.parent_hash = selected.commit.digest.clone();
            m.other_heads = rows
                .drain(..)
                .filter(|r| r.id != selection && heads.contains(&r.id))
                .map(|r| (r.id, r.commit.digest))
                .collect();
            m.id = uuid();
            m.created = now();
            m.origin = stable(&b.identity);
            m.files = tree;
            m.validate(keys, &m.id)?;
            keys.sign(&dir.join(m.commit()), &m)?;
            let row = Record::new(&m, &dir, "staged")?;
            b.selection.clear();
            let tx = self.db.unchecked_transaction()?;
            self.record(b, &row)?;
            self.save(b)?;
            tx.execute(
                "INSERT OR REPLACE INTO heads VALUES(?,?)",
                params![b.id, row.id],
            )?;
            tx.commit()?;
            return Ok(Some(row));
        }
        let prior = self.head(b)?;
        let old = prior
            .as_ref()
            .map(|v| self.read_manifest(b, keys, v))
            .transpose()?;
        let empty = Tree::new();
        let tree = local::scan(
            &b.local,
            old.as_ref().map_or(&empty, |v| &v.files),
            true,
            Mode::Hana,
        )?;
        if old.as_ref().is_some_and(|m| {
            m.files == tree || m.origin != stable(&b.identity) && content_equal(&m.files, &tree)
        }) {
            return Ok(None);
        }
        let check = hana::sqlite_checks(&b.local, &tree, &dir)?;
        let work = tempfile::tempdir_in(&dir)?;
        let m = Manifest::build(
            b,
            keys,
            work.path(),
            tree,
            old.as_ref()
                .zip(prior.as_ref())
                .map(|(p, r)| (p, r.commit.digest.as_str())),
        )?;
        local::verify_root(b)?;
        ensure!(
            !hana::busy(b, &self.cfg)?
                && m.files == local::scan(&b.local, &m.files, true, Mode::Hana)?,
            "application changed before publication"
        );
        keys.sign(&work.path().join(m.commit()), &m)?;
        let verified: Manifest = keys.verify(&work.path().join(m.commit()))?;
        verified.validate(keys, &m.id)?;
        let row = Record::new(&m, work.path(), "staged")?;
        for e in fs::read_dir(work.path())? {
            let e = e?;
            local::move_new(&e.path(), &dir.join(e.file_name()))?;
        }
        self.point(b, &row)?;
        b.set(
            "queued",
            json!({"pending":row.references.len()+1,"pending_bytes":row.added,"databases":check}),
        );
        Ok(Some(row))
    }
    fn inventory(&self, b: &Binding, keys: &Keys) -> Result<Catalog> {
        let mut remote = catalog(self.peer, &b.remote())?;
        ensure!(remote.root == b.node, "unexpected application root");
        let dir = self.vault(b)?;
        let known = self
            .records(b)?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect::<BTreeMap<_, _>>();
        for (name, item) in &mut remote.items {
            let id = object_id(name)?;
            ensure!(!item.dir, "unexpected folder in the encrypted archive");
            if item.digest.is_empty()
                && remote.pending == 0
                && !remote.unavailable.contains(&item.account)
            {
                let check = tempfile::tempdir_in(&dir)?;
                item.digest =
                    tasks::fetch(self.peer, b, name, item, &check.path().join("verified"))?;
            }
            if remote.pending > 0
                || !name.ends_with(".commit.age")
                || remote.unavailable.contains(&item.account)
            {
                continue;
            }
            let path = dir.join(name);
            if let Some(r) = known.get(id) {
                ensure!(
                    r.commit.matches(item),
                    "remote version replaced or corrupted"
                );
            }
            if !path.try_exists()? {
                let tmp = tempfile::tempdir_in(&dir)?;
                let path_tmp = tmp.path().join("sealed");
                tasks::fetch(self.peer, b, name, item, &path_tmp)?;
                let m: Manifest = keys.verify(&path_tmp)?;
                m.validate(keys, id)?;
                local::move_new(&path_tmp, &path)?;
            }
            if !known.contains_key(id) {
                ensure!(hash_file(&path)? == item.digest, "version name collision");
                let m: Manifest = keys.verify(&path)?;
                m.validate(keys, id)?;
                let row = Record::new(&m, &dir, "confirmed")?;
                self.record(b, &row)?;
            }
        }
        Ok(remote)
    }
    fn upload_version(&self, b: &mut Binding, r: &mut Record, remote: &Catalog) -> Result<bool> {
        let dir = self.vault(b)?;
        let mut staged = 0;
        let mut bytes = 0;
        let marker = r.commit_name();
        for (name, blob) in r.references.iter().chain([(&marker, &r.commit)]) {
            if name == &marker && staged != 0 {
                break;
            }
            if let Some(e) = remote.items.get(name) {
                ensure!(blob.matches(e), "an immutable object was replaced");
                continue;
            }
            let path = dir.join(name);
            ensure!(
                path.is_file() && Blob::of(&path)? == *blob,
                "missing encrypted object, restore its account first"
            );
            ensure!(
                self.status["largest"].as_u64().unwrap_or_default() >= blob.bytes,
                "no account can hold the entire object"
            );
            let v = Entry {
                bytes: blob.bytes,
                digest: blob.digest.clone(),
                ..Default::default()
            };
            tasks::send(self.peer, b, name, &path, &v, None, object_id(name)?)?;
            staged += 1;
            bytes += v.bytes;
            if staged == 64 {
                break;
            }
        }
        if staged > 0 {
            b.set(
                "queued",
                json!({"pending":staged,"pending_bytes":bytes,"version":r.id}),
            );
            return Ok(false);
        }
        ensure!(
            r.inspect(&remote.items, &remote.unavailable).is_empty(),
            "incomplete cloud version"
        );
        r.phase = "confirmed".into();
        self.record(b, r)?;
        for name in r.references.keys() {
            crate::cache::unlink(&dir.join(name))?;
        }
        b.last_success = now();
        Ok(true)
    }
    pub fn version_sync(&self, b: &mut Binding) -> Result<()> {
        let Ok(keys) = self.key(b) else {
            b.set("waiting_key", json!({"pending":1}));
            return Ok(());
        };
        let mut remote = None;
        let state = self.sync_state();
        if state == "ready" {
            let inventory = self.inventory(b, &keys)?;
            b.cloud.clone_from(&inventory.path);
            if inventory.pending > 0 {
                b.set("queued", json!({"pending":inventory.pending}));
                return Ok(());
            }
            if !inventory.unavailable.is_empty() || b.members != inventory.members {
                b.set(
                    "missing_member",
                    json!({"unavailable":inventory.unavailable,"confirm":inventory.members}),
                );
                return Ok(());
            }
            remote = Some(inventory);
        }
        if let Some(tree) = &remote {
            for mut row in self
                .records(b)?
                .into_iter()
                .rev()
                .filter(|r| r.phase == "staged")
            {
                if !self.upload_version(b, &mut row, tree)? {
                    return Ok(());
                }
            }
        }
        b.phase.clear();
        let new = self.build_version(b, &keys)?;
        if b.phase == "waiting_app" {
            return Ok(());
        }
        let Some(tree) = remote else {
            b.phase = state.into();
            return Ok(());
        };
        if let Some(mut row) = new
            && !self.upload_version(b, &mut row, &tree)?
        {
            return Ok(());
        }
        let mut rows = self.records(b)?;
        let mut missing = 0;
        let mut stored = BTreeMap::new();
        for row in &mut rows {
            if !row.inspect(&tree.items, &tree.unavailable).is_empty() {
                missing += 1;
            }
            for (k, obj) in &row.references {
                stored.insert(k.clone(), obj.bytes);
            }
            stored.insert(row.commit_name(), row.commit.bytes);
        }
        let heads = tips(&rows)?;
        let current = self.head(b)?.context("missing local version")?;
        let phase = if missing > 0 {
            "missing_objects"
        } else if heads.len() > 1 {
            "branches"
        } else if !heads.contains(&current.id) {
            "remote_newer"
        } else {
            "ready"
        };
        b.set(phase,json!({"versions":rows.len(),"missing":missing,"heads":heads,"version":current.id,
            "pending":0,"objects":stored.len(),"bytes":stored.values().sum::<u64>(),"last_upload":current.added,
            "last_restore":rows.iter().map(|v|v.last_restore).max().unwrap_or_default()}));
        Ok(())
    }
    pub fn versions(&self, b: &Binding) -> Result<Value> {
        ensure!(b.mode == Mode::Hana, "this is not a version archive");
        let keys = self.key(b)?;
        let remote = self.inventory(b, &keys)?;
        let mut rows = self.records(b)?;
        let heads = tips(&rows)?;
        let mut list = vec![];
        for row in &mut rows {
            let missing = row.inspect(&remote.items, &remote.unavailable);
            let accounts: BTreeSet<_> = row.accounts.values().collect();
            let ready = row.phase == "confirmed" && missing.is_empty() && remote.pending == 0;
            list.push(json!({"id":row.id,"parent":row.parent,"created":row.created,"bytes":row.bytes,"added":row.added,
                "files":row.files,"device":row.device,"application":row.application,"phase":row.phase,
                "accounts":accounts,"missing":missing,"ready":ready,"last_restore":row.last_restore}));
        }
        Ok(json!({"heads":heads,"items":list}))
    }
    pub fn check_rebind(&self, b: &Binding, next: &Path) -> Result<()> {
        let keys = self.key(b)?;
        let current = if b.selection.is_empty() {
            self.head(b)?.context("create a verified version first")?
        } else {
            self.records(b)?
                .into_iter()
                .find(|r| r.id == b.selection && r.last_restore != 0 && r.phase == "confirmed")
                .context("restore and verify this version first")?
        };
        let m = self.read_manifest(b, &keys, &current)?;
        let tree = local::scan(next, &Tree::new(), true, Mode::Hana)?;
        ensure!(
            content_equal(&m.files, &tree),
            "choose a verified copy of the current version"
        );
        Ok(())
    }
}
fn tips(rows: &[Record]) -> Result<BTreeSet<String>> {
    let all: BTreeMap<_, _> = rows.iter().map(|v| (&v.id, &v.commit.digest)).collect();
    let mut tips: BTreeSet<_> = rows.iter().map(|v| v.id.clone()).collect();
    for r in rows {
        if !r.parent.is_empty() {
            ensure!(
                all.get(&r.parent) == Some(&&r.parent_hash),
                "unverified or missing parent version"
            );
            tips.remove(&r.parent);
        }
        for (id, hash) in &r.other_heads {
            ensure!(
                all.get(id) == Some(&hash) && id != &r.id,
                "unverified branch ancestry"
            );
            tips.remove(id);
        }
    }
    Ok(tips)
}

#[derive(Serialize, Deserialize)]
struct Restore {
    id: String,
    version: String,
    revision: u64,
    target: PathBuf,
}
impl Agent<'_> {
    /// Import never starts watching an empty folder. The owner can restore
    /// a selected version first without making it this device's writer.
    pub fn recover(&self, args: &Value) -> Result<Value> {
        let path = PathBuf::from(argument(args, "kit")?);
        ensure!(path.is_absolute(), "choose a local recovery kit");
        local::plain(&path)?;
        let keys = Keys::read_kit(&path, argument(args, "passphrase")?)?;
        let cloud = self.cfg.path(argument(args, "cloud")?)?;
        let tree = catalog(self.peer, &json!({"pool":self.cfg.pool,"cloud":cloud}))?;
        ensure!(
            !tree.root.is_empty() && tree.pending == 0,
            "wait for the archive to be available"
        );
        let mut b = if let Some(b) = self.active()?.into_iter().find(|v| v.id == keys.binding) {
            ensure!(
                b.node == tree.root && b.recovery == keys.fingerprint()?,
                "kit does not match this binding"
            );
            b
        } else {
            let local = self.dir.join("recovery").join(&keys.binding);
            state::private(&local)?;
            Binding {
                id: keys.binding.clone(),
                name: "Hana-CN".into(),
                mode: Mode::Hana,
                pool: self.cfg.pool.clone(),
                owner: self.owner.clone(),
                identity: local::inspect(&local, false)?.id,
                local,
                cloud,
                node: tree.root.clone(),
                revision: 1,
                members: tree.members.clone(),
                recovery: keys.fingerprint()?,
                recovery_only: true,
                paused: true,
                phase: "recovery".into(),
                ..Default::default()
            }
        };
        let prior = self.peer.call("binding.list", &json!({"pool":b.pool}))?;
        let same = prior["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == b.id);
        if let Some(row) = same {
            ensure!(
                row["node"] == tree.root && row["mode"] == "hana",
                "wrong archive root"
            );
            b.revision = row["revision"]
                .as_u64()
                .context("missing binding revision")?;
        }
        // Authenticate a commit before adopting a directory or saving keys.
        let (name, item) = tree
            .items
            .iter()
            .find(|(k, e)| k.ends_with(".commit.age") && !tree.unavailable.contains(&e.account))
            .context("no committed versions available")?;
        let tmp = tempfile::tempdir_in(&self.dir)?;
        let sealed = tmp.path().join("verify");
        let mut read =
            json!({"pool":b.pool,"cloud":tree.path,"relative":name,"expected":item,"to":sealed});
        read["archive"] = json!(tree.root);
        self.peer.call("binding.verifyKit", &read)?;
        let m: Manifest = keys.verify(&sealed)?;
        m.validate(&keys, object_id(name)?)?;
        if same.is_none() {
            self.peer.call("binding.register", &b.remote())?;
        }
        keys.store(&self.vault(&b)?.join("key.dpapi"))?;
        self.save(&b)?;
        let versions = self.versions(&b)?;
        Ok(json!({"binding":self.view(&b),"versions":versions}))
    }
    fn restore_check(
        &self,
        b: &Binding,
        v: &str,
        dest: &Path,
    ) -> Result<(Record, Catalog, String)> {
        ensure!(
            b.mode == Mode::Hana && self.sync_state() == "ready",
            "connect the archive before restoring"
        );
        let parent = dest.parent().context("choose a new local folder")?;
        ensure!(
            dest.file_name().and_then(|f| f.to_str()).is_some_and(valid) && !dest.try_exists()?,
            "restore only into a new folder"
        );
        local::checked(dest, &self.cfg, &[&self.dir, self.home], true)?;
        ensure!(
            !self
                .active()?
                .iter()
                .any(|v| local::overlaps(&v.local, dest)),
            "restore outside active folders"
        );
        let keys = self.key(b)?;
        let remote = self.inventory(b, &keys)?;
        let records = self.records(b)?;
        tips(&records)?;
        let mut record = records
            .into_iter()
            .find(|row| row.id == v && row.phase == "confirmed")
            .context("unconfirmed version")?;
        let missing = record.inspect(&remote.items, &remote.unavailable);
        ensure!(
            remote.pending == 0 && missing.is_empty(),
            "missing, changed or unconfirmed encrypted objects"
        );
        self.read_manifest(b, &keys, &record)?;
        let mut need = record.bytes;
        let packed = record.references.values().map(|v| v.bytes).sum::<u64>();
        if self.dir.components().next() == dest.components().next() {
            need += packed;
        }
        ensure!(
            fs2::available_space(parent)? >= need && fs2::available_space(&self.dir)? >= packed,
            "not enough local space for a verified restore"
        );
        let check = digest_of(&(
            &b.id,
            b.revision,
            &record.id,
            &record.commit,
            &record.references,
            dest,
            local::inspect(parent, false)?.id,
        ))?;
        Ok((record, remote, check))
    }
    pub fn restore_preview(&self, args: &Value) -> Result<Value> {
        let b = self.one(args)?;
        let target = PathBuf::from(argument(args, "target")?);
        let version = argument(args, "version")?.to_owned();
        let (row, _, sum) = self.restore_check(&b, &version, &target)?;
        let request = Restore {
            id: b.id,
            version,
            revision: b.revision,
            target,
        };
        let token = self.preview_ticket(&request, &sum)?;
        Ok(
            json!({"token":token,"target":request.target,"files":row.files,"bytes":row.bytes,"version":row.id,
            "application":row.application,"created":row.created,"overwrite":false}),
        )
    }
    pub fn restore(&self, args: &Value) -> Result<Value> {
        let (req, hash) = self.ticket::<Restore>(args)?;
        let b = self.one(&json!({"id":req.id}))?;
        let (mut row, tree, sum) = self.restore_check(&b, &req.version, &req.target)?;
        ensure!(
            sum == hash && req.revision == b.revision,
            "restore preview changed"
        );
        let keys = self.key(&b)?;
        let m = self.read_manifest(&b, &keys, &row)?;
        let objects = tempfile::tempdir_in(self.vault(&b)?)?;
        for (name, blob) in &m.objects {
            let path = objects.path().join(name);
            ensure!(
                tasks::fetch(self.peer, &b, name, &tree.items[name], &path)? == blob.digest,
                "object checksum mismatch"
            );
        }
        let parent = req.target.parent().unwrap();
        let tmp = tempfile::tempdir_in(parent)?;
        security::restrict(tmp.path(), None)?;
        let root = tmp.path().join("verified");
        fs::create_dir(&root)?;
        m.restore(&keys, objects.path(), &root)?;
        let verified = local::scan(&root, &Tree::new(), true, Mode::Hana)?;
        ensure!(
            content_equal(&m.files, &verified),
            "restored content differs from the signed version"
        );
        let databases = hana::sqlite_checks(&root, &verified, &self.dir)?;
        m.restore_attributes(&root)?;
        local::plain(parent)?;
        // A large, newly populated directory can transiently return
        // ERROR_ACCESS_DENIED while Windows closes the last child handle.
        let mut delay = 25;
        loop {
            match local::move_new(&root, &req.target) {
                Ok(()) => break,
                Err(e)
                    if delay <= 800
                        && e.downcast_ref::<std::io::Error>()
                            .is_some_and(|io| matches!(io.raw_os_error(), Some(5 | 32))) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                    delay *= 2;
                    local::plain(parent)?;
                }
                Err(e) => {
                    return Err(e).context(
                        "cannot publish the verified folder, close open handles and retry",
                    );
                }
            }
        }
        row.last_restore = now();
        self.record(&b, &row)?;
        if b.recovery_only {
            self.point(&b, &row)?;
        }
        Ok(
            json!({"restored":true,"target":req.target,"version":m.id,"files":m.files.len(),
            "databases":databases,"bytes":row.bytes,"application":m.application}),
        )
    }
}
