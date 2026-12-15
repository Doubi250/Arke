//! Candidate acceptance against a stopped profile's copy. The administrator
//! chooses a fresh UUID at install. Neither client paths nor caller-provided
//! Drive IDs are accepted by the direct provider benchmark.
use crate::{
    db,
    engine::{Engine, persist},
    model::*,
    provider::{Target, hash_file},
};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rand::RngCore;
#[cfg(test)]
mod desktop;
mod links;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Serialize, Deserialize)]
struct Receipt {
    account: String,
    id: String,
    parent: String,
    name: String,
    directory: bool,
    digest: String,
    version: String,
}
pub(crate) struct Trial {
    pub root: String,
    pub test_letter: Option<char>,
    folder: PathBuf,
    receipts: Mutex<Vec<Receipt>>,
    journal: PathBuf,
}
impl Trial {
    pub fn load(home: &Path) -> Result<Option<Self>> {
        let marker = home.join("validation.id");
        if !marker.try_exists()? {
            return Ok(None);
        }
        let id = uuid::Uuid::parse_str(fs::read_to_string(marker)?.trim())?;
        let root = format!("/ADP-check-{id}");
        let folder = home.join(format!("validation-{id}"));
        fs::create_dir_all(&folder)?;
        // An already installed service uses its own credentials and metadata.
        // Never write the temporary letter to the user's saved mount settings.
        let drive = folder.join("drive.txt");
        let test_letter = if drive.try_exists()? {
            Some(fs::read_to_string(drive)?.trim().parse::<char>()?)
        } else {
            None
        };
        let file = folder.join("receipts.json");
        let receipts = if file.try_exists()? {
            serde_json::from_slice(&fs::read(&file)?)?
        } else {
            vec![]
        };
        Ok(Some(Self {
            root,
            test_letter,
            folder,
            receipts: Mutex::new(receipts),
            journal: file,
        }))
    }
    fn save(&self, records: &[Receipt]) -> Result<()> {
        persist(&self.journal, &serde_json::to_vec(records)?)
    }
    fn create(
        &self,
        engine: &Engine,
        rows: &mut Vec<Receipt>,
        a: &str,
        parent: &str,
        name: &str,
        source: Option<&Path>,
    ) -> Result<Remote> {
        let directory = source.is_none();
        let index = if let Some(i) = rows
            .iter()
            .position(|r| r.account == a && r.parent == parent && r.name == name)
        {
            i
        } else {
            let id = engine.drive.generate(a)?;
            rows.push(Receipt {
                account: a.into(),
                id,
                parent: parent.into(),
                name: name.into(),
                directory,
                digest: String::new(),
                version: String::new(),
            });
            self.save(rows)?;
            rows.len() - 1
        };
        let record = &mut rows[index];
        let target = Target {
            alias: a.into(),
            id: record.id.clone(),
            parent: parent.into(),
            name: name.into(),
            directory,
            ..Default::default()
        };
        let previous = if record.version.is_empty() {
            None
        } else {
            engine.drive.stat(a, &record.id)?
        };
        let object = if let Some(object) = previous {
            object
        } else {
            ensure!(
                record.version.is_empty(),
                "test receipt lost its original object"
            );
            engine.drive.put(&target, source, "", &|_, _| Ok(()))?
        };
        ensure!(
            object.id == record.id
                && object.owned_by_me
                && !object.trashed
                && object.name == name
                && object.parent() == parent
                && object.dir() == directory
                && object.property("adp").is_empty(),
            "unexpected direct Drive receipt"
        );
        if let Some(p) = source {
            let hash = hash_file(p)?;
            ensure!(
                object.size() == p.metadata()?.len()
                    && hash.eq_ignore_ascii_case(&object.sha256_checksum),
                "invalid direct digest or length"
            );
            record.digest = hash;
        }
        record.version = object.version_key();
        self.save(rows)?;
        Ok(object)
    }
    fn refresh(e: &Engine, alias: &str) -> Result<()> {
        // A scheduled changes poll can overlap a relatively slow benchmark.
        let start = Instant::now();
        while e.synchronizing.lock().contains(alias) {
            ensure!(
                start.elapsed().as_secs() < 180,
                "still indexing the account"
            );
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        e.sync_account(alias, false)
    }
    fn seed(&self, e: &Engine, rows: &mut Vec<Receipt>) -> Result<Value> {
        let accounts = db::accounts(&e.db.lock())?;
        ensure!(
            (2..=4).contains(&accounts.len())
                && accounts.iter().all(|a| a.full_scope
                    && a.changes_allowed()
                    && a.active()
                    && !a.personal_root.is_empty()),
            "need 2-4 fully authorised accounts"
        );
        if rows.is_empty() {
            ensure!(
                db::lookup(&e.db.lock(), &self.root)?.is_none(),
                "acceptance root collision"
            );
        }
        for a in &accounts {
            let alias = &a.alias;
            let base = self.create(e, rows, alias, &a.personal_root, leaf(&self.root), None)?;
            let same = self.create(e, rows, alias, &base.id, "Merged", None)?;
            let split = self.create(e, rows, alias, &base.id, "Web", None)?;
            let path = self.folder.join("sample.txt");
            persist(&path, format!("Drive fixture {alias}").as_bytes())?;
            self.create(e, rows, alias, &same.id, "同名.txt", Some(&path))?;
            self.create(
                e,
                rows,
                alias,
                &split.id,
                &format!("member-{alias}.txt"),
                Some(&path),
            )?;
            Self::refresh(e, alias)?;
            // Take one explicit quota sample for each member of the trial, even
            // when the prior installation recently checked its account.
            e.quota(alias)?;
        }
        let root = e.stat(&self.root)?;
        let bindings = db::bindings(&e.db.lock(), &root.id)?;
        ensure!(
            bindings.len() == accounts.len()
                && bindings.iter().all(|(a, id)| rows
                    .iter()
                    .any(|r| r.account == *a && r.id == *id && r.name == leaf(&self.root))),
            "wrong fused root"
        );
        Ok(
            json!({"root":e.config().windows_path(&self.root),"members":accounts.len(),"registered":rows.len()}),
        )
    }
}
impl Engine {
    pub fn validating(&self) -> bool {
        self.validation.is_some()
    }
    pub(crate) fn permit_write(&self, path: &str) -> Result<()> {
        if let Some(t) = &self.validation {
            ensure!(
                under(path, &t.root),
                std::io::Error::from(std::io::ErrorKind::PermissionDenied)
            );
        }
        Ok(())
    }
    pub(crate) fn validation_call(&self, method: &str, args: &Value) -> Result<Value> {
        let t = self
            .validation
            .as_ref()
            .context("not an acceptance profile")?;
        ensure!(self.online(), "offline");
        if method == "accept.inspectSample" {
            return t.inspect_sample(self, args);
        }
        if method == "accept.trashShortcuts" {
            return t.trash_links(self);
        }
        if method == "accept.receipt" {
            let node = if let Some(id) = args["id"].as_str() {
                self.get(id)?
            } else {
                self.stat(args["path"].as_str().context("path required")?)?
            };
            self.permit_write(&node.path)?;
            let origins = db::bindings(&self.db.lock(), &node.id)?;
            let mut receipts = vec![];
            let mut rows = t.receipts.lock();
            for (alias, id) in origins {
                let file = self
                    .drive
                    .stat(&alias, &id)?
                    .context("missing cloud receipt")?;
                ensure!(file.id == id && file.owned_by_me, "unowned fixture");
                if !rows.iter().any(|r| r.account == alias && r.id == id) {
                    ensure!(
                        rows.iter()
                            .any(|r| r.account == alias && r.id == file.parent())
                            && file.property("adp") == self.config().pool,
                        "unregistered test file"
                    );
                    rows.push(Receipt {
                        account: alias.clone(),
                        id: id.clone(),
                        parent: file.parent().into(),
                        name: file.name.clone(),
                        directory: file.dir(),
                        digest: file.sha256_checksum.clone(),
                        version: file.version_key(),
                    });
                    t.save(&rows)?;
                }
                receipts.push(json!({"alias":alias,"id":file.id,"name":file.name,"parent":file.parent(),"trashed":file.trashed,"size":file.size(),"hash":file.sha256_checksum}));
            }
            return Ok(json!({"origins":receipts,"state":node.state,"id":node.id}));
        }
        let mut rows = t.receipts.lock();
        let payload = t.folder.join("payload.bin");
        match method {
            "accept.seed" => return t.seed(self, &mut rows),
            "accept.source" => {
                let size = args["mib"]
                    .as_u64()
                    .filter(|v| (1..=1024).contains(v))
                    .context("expect 1..1024 MiB")?;
                self.space(size * MIB)?;
                let mut rng = rand::rng();
                let mut data = vec![0; MIB as usize];
                let mut file = File::create(&payload)?;
                for _ in 0..size {
                    rng.fill_bytes(&mut data);
                    file.write_all(&data)?;
                }
                file.sync_all()?;
                return Ok(
                    json!({"source":payload,"sha256":hash_file(&payload)?,"bytes":size*MIB}),
                );
            }
            "accept.complete" => {
                ensure!(self.pending()?.is_empty(), "uncommitted changes");
                for item in rows.iter() {
                    let o = self
                        .drive
                        .stat(&item.account, &item.id)?
                        .context("missing test receipt")?;
                    ensure!(o.trashed, "remote sample not in trash");
                }
                return Ok(json!({"checked":rows.len(),"ok":!rows.is_empty()}));
            }
            _ => {}
        }
        let alias = args["alias"].as_str().context("alias required")?;
        let account = db::account(&self.db.lock(), alias)?;
        let base = rows
            .iter()
            .find(|r| {
                r.account == alias && r.parent == account.personal_root && r.name == leaf(&t.root)
            })
            .context("seed this account first")?
            .id
            .clone();
        if method == "accept.webRename" {
            let (from, to) = if args["undo"] == true {
                ("Web-renamed", "Web")
            } else {
                ("Web", "Web-renamed")
            };
            let r = rows
                .iter_mut()
                .find(|r| r.account == alias && r.parent == base && r.name == from)
                .context("web fixture missing")?;
            let current = self
                .drive
                .stat(alias, &r.id)?
                .context("web fixture missing")?;
            ensure!(
                current.parent() == base
                    && current.name == r.name
                    && !current.trashed
                    && current.dir()
                    && current.owned_by_me,
                "test folder changed"
            );
            let target = Target {
                alias: alias.into(),
                id: r.id.clone(),
                parent: base,
                name: to.into(),
                version: current.version_key(),
                directory: true,
                existing: true,
                ..Default::default()
            };
            let result = self.drive.put(&target, None, "", &|_, _| Ok(()))?;
            ensure!(
                result.id == target.id
                    && result.name == target.name
                    && result.parent() == target.parent,
                "unexpected web rename receipt"
            );
            r.name = target.name;
            r.version = result.version_key();
            t.save(&rows)?;
            Trial::refresh(self, alias)?;
            return Ok(json!({"ok":true}));
        }

        let index = args["index"]
            .as_u64()
            .filter(|n| *n <= 50)
            .context("expect trial 0..50")?;
        let name = format!("direct-{alias}-{index}.bin");
        let path = self.config().windows_path(&child(&t.root, &name));
        match method {
            "accept.upload" => {
                ensure!(
                    !rows
                        .iter()
                        .any(|r| r.account == alias && r.parent == base && r.name == name),
                    "use an unused trial index"
                );
                let epoch = now();
                let started = Instant::now();
                let object = t.create(self, &mut rows, alias, &base, &name, Some(&payload))?;
                let seconds = started.elapsed().as_secs_f64();
                Trial::refresh(self, alias)?;
                Ok(
                    json!({"path":path,"id":object.id,"bytes":object.size(),"sha256":object.sha256_checksum,"seconds":seconds,"epoch":epoch}),
                )
            }
            "accept.download" => {
                let record = rows
                    .iter()
                    .find(|r| r.account == alias && r.parent == base && r.name == name)
                    .context("upload this fixture first")?;
                let object = self
                    .drive
                    .stat(alias, &record.id)?
                    .context("test file missing")?;
                ensure!(
                    !object.trashed
                        && object.matches_version(&record.version)
                        && object.parent() == base
                        && object.name == name,
                    "direct sample changed"
                );
                self.space(object.size())?;
                let mut tmp = tempfile::NamedTempFile::new_in(self.config().cache.join("staging"))?;
                let started = Instant::now();
                self.drive
                    .download_full(alias, &object, tmp.as_file_mut())?;
                tmp.as_file().sync_all()?;
                let seconds = started.elapsed().as_secs_f64();
                let hash = hash_file(tmp.path())?;
                ensure!(
                    hash == record.digest && tmp.as_file().metadata()?.len() == object.size(),
                    "direct download integrity error"
                );
                Ok(json!({"bytes":object.size(),"sha256":hash,"seconds":seconds}))
            }
            _ => bail!("unknown acceptance method"),
        }
    }
}
