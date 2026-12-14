//! Local import/export in service mode. Only the desktop opens user-chosen
//! paths or runs Git. The service accepts a single random name in its inbox.
use crate::{engine::Engine, model::*, snapshot};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

fn argument(args: &Value, key: &str) -> Result<PathBuf> {
    let p = PathBuf::from(args[key].as_str().context("file path required")?);
    ensure!(p.is_absolute(), "select an absolute path");
    Ok(p)
}
fn direction(method: &str) -> Option<bool> {
    match method {
        "snapshot.create" | "pool.reconcile" | "file.import" | "binding.put" => Some(true),
        "binding.fetch" | "binding.verifyKit" => Some(false),
        "snapshot.restore" | "pool.export" | "snapshot.export" | "file.download"
        | "file.revision" | "file.export" => Some(false),
        _ => None,
    }
}
pub fn client(
    home: &Path,
    method: &str,
    args: &Value,
    send: impl FnOnce(&Value) -> Result<Value>,
) -> Result<Value> {
    if method == "snapshot.compare" {
        return snapshot::compare(&argument(args, "source")?, &argument(args, "to")?);
    }
    let Some(input) = direction(method) else {
        return send(args);
    };
    let mut params = args.clone();
    let id = uuid();
    let file = home.join("bridge").join(&id);
    let key = if !input {
        "to"
    } else if method == "pool.reconcile" {
        "from"
    } else {
        "source"
    };
    let local = argument(args, key)?;
    params[key] = Value::Null;
    params["bridge"] = json!(id);
    let result = (|| -> Result<Value> {
        if input {
            let mut source = if method == "snapshot.create" {
                let include = serde_json::from_value::<Vec<String>>(
                    args.get("include").cloned().unwrap_or_else(|| json!([])),
                )?;
                params["project"] =
                    json!(local.file_name().context("project name")?.to_string_lossy());
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("snapshot.zip");
                snapshot::pack_with(&local, &path, &include)?;
                File::open(path)?
            } else {
                File::open(&local)?
            };
            let mut dest = File::create_new(&file)?;
            std::io::copy(&mut source, &mut dest)?;
            dest.sync_all()?;
        }
        let mut reply = send(&params)?;
        if input {
            return Ok(reply);
        }
        if method == "snapshot.restore" {
            return Ok(json!(snapshot::unpack(&file, &local)?));
        }
        let mut temp = tempfile::NamedTempFile::new_in(local.parent().context("missing parent")?)?;
        std::io::copy(&mut File::open(&file)?, temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&local)?;
        reply["path"] = json!(local);
        Ok(reply)
    })();
    crate::cache::unlink(&file)?;
    result
}
impl Engine {
    pub(crate) fn bridge(
        &self,
        method: &str,
        args: &Value,
        run: impl FnOnce(&Value) -> Result<Value>,
    ) -> Result<Value> {
        ensure!(
            method != "snapshot.compare",
            "compare snapshots using the desktop client"
        );
        let Some(input) = direction(method) else {
            return run(args);
        };
        let id = uuid::Uuid::parse_str(
            args["bridge"]
                .as_str()
                .context("use the desktop file broker")?,
        )?;
        let path = self.home.join("bridge").join(id.to_string());
        let mut params = args.clone();
        if !input {
            if matches!(method, "binding.fetch" | "binding.verifyKit") {
                return self.application_output(method, args, &path);
            }
            if method == "snapshot.restore" {
                let src =
                    self.verified_archive(args["id"].as_str().context("missing snapshot")?)?;
                let mut dst = File::create_new(path)?;
                std::io::copy(&mut File::open(src.path())?, &mut dst)?;
                dst.sync_all()?;
                return Ok(json!({"verified":true}));
            }
            params["to"] = json!(path);
            return run(&params);
        }
        let mut src = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x00200000)
            .open(&path)?;
        let meta = src.metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & 0x400 == 0,
            "not a regular file"
        );
        self.space(meta.len())?;
        let mut temp = tempfile::NamedTempFile::new_in(self.config().cache.join("staging"))?;
        let claim = self.allocating.track(temp.path(), meta.len());
        std::io::copy(&mut src, temp.as_file_mut())?;
        drop(claim);
        temp.as_file().sync_all()?;
        match method {
            "binding.put" => self.application_input(args, temp),
            "snapshot.create" => {
                let name = args["project"]
                    .as_str()
                    .filter(|name| valid(name))
                    .context("invalid project")?;
                let manifest = snapshot::manifest(temp.path())?;
                ensure!(manifest.format == 1, "invalid snapshot");
                let id = uuid();
                let dest = self
                    .config()
                    .cache
                    .join("staging")
                    .join(format!("snap-{id}.zip"));
                temp.persist_noclobber(&dest)?;
                let (n, m) = self.enqueue_snapshot(name, id, dest, manifest)?;
                Ok(
                    json!({"id":n.id,"path":self.config().windows_path(&n.path),"files":m.files.len(),"dependencies":m.dependencies}),
                )
            }
            "file.import" => {
                let n = self.create_with(
                    args["path"].as_str().context("missing destination")?,
                    false,
                    None,
                    Some(temp),
                )?;
                self.info(&n)
            }
            _ => {
                params["from"] = json!(temp.path());
                run(&params)
            }
        }
    }
}
