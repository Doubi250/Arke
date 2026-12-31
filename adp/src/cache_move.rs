//! Verified, exclusive cache moves. Only clean, unpinned blocks are reclaimable.
use crate::{
    engine::{Engine, persist},
    ipc,
    model::*,
    provider::hash_file,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
};
const DIRS: [&str; 5] = ["dirty", "clean", "thumbnails", "staging", "recovery"];
fn entries(dir: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut files = vec![];
    for f in fs::read_dir(dir)? {
        let f = f?;
        let m = f.metadata()?;
        ensure!(
            m.is_file() && m.file_attributes() & 0x400 == 0,
            "unexpected item in the cache"
        );
        files.push((f.path(), m.len()));
    }
    Ok(files)
}
pub fn validate_destination(path: &Path, cfg: &Config) -> Result<()> {
    let Some(Component::Prefix(p)) = path.components().next() else {
        anyhow::bail!("select a local fixed drive")
    };
    let Prefix::Disk(letter) = p.kind() else {
        anyhow::bail!("select a local disk, not a network path")
    };
    let drive = char::from(letter).to_ascii_uppercase();
    ensure!(
        drive != cfg.letter
            && path.is_absolute()
            && path
                .components()
                .all(|p| !matches!(p, Component::ParentDir)),
        "cache cannot be inside the mounted drive"
    );
    let root: Vec<u16> = format!("{drive}:\\\0").encode_utf16().collect();
    // SAFETY: the drive string is NUL terminated.
    ensure!(
        unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) } == 3,
        "select a fixed local drive"
    );
    for part in path.ancestors() {
        if part.try_exists()? {
            let m = fs::symlink_metadata(part)?;
            ensure!(
                m.is_dir() && m.file_attributes() & 0x400 == 0,
                "junctions, files and symlinks cannot be used as cache roots"
            );
        }
    }
    let old = cfg.cache.to_string_lossy().to_lowercase();
    ensure!(
        !Path::new(&path.to_string_lossy().to_lowercase()).starts_with(&old),
        "choose a different cache root"
    );
    Ok(())
}
/// Count only the tail of active whole-file copies. The written prefix is
/// already charged to the volume, even before the file receives its final name.
#[derive(Default)]
pub(crate) struct Allocating(parking_lot::Mutex<std::collections::HashMap<PathBuf, u64>>);
pub(crate) struct CopyClaim<'a> {
    registry: &'a Allocating,
    destination: PathBuf,
}
impl Drop for CopyClaim<'_> {
    fn drop(&mut self) {
        self.registry.0.lock().remove(&self.destination);
    }
}
impl Allocating {
    pub(crate) fn track(&self, dest: &Path, length: u64) -> CopyClaim<'_> {
        self.0.lock().insert(dest.to_owned(), length);
        CopyClaim {
            registry: self,
            destination: dest.to_owned(),
        }
    }
    fn remaining(&self) -> Result<u64> {
        let mut count = 0;
        for (dest, total) in self.0.lock().iter() {
            let written = match fs::metadata(dest) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e.into()),
            };
            count += total.saturating_sub(written);
        }
        Ok(count)
    }
}
impl Engine {
    pub fn cache_stats(&self) -> Result<Value> {
        let cfg = self.config();
        let mut stats = json!({"cache":cfg.cache,"limit":cfg.cache_max,"cleanup":cfg.cleanup});
        let mut used = 0u64;
        for dir in DIRS {
            let bytes = entries(&cfg.cache.join(dir))?
                .iter()
                .map(|(_, n)| n)
                .sum::<u64>();
            stats[dir] = json!(bytes);
            used += bytes;
        }
        // Keep retained blocks of edited files in the original pinned total.
        // Only clean, current files have pending downloads to budget for.
        let (pinned, remaining) = {
            let db = self.db.lock();
            let pinned = db.query_row(
                "SELECT COALESCE(sum(bytes),0) FROM blocks b JOIN nodes n ON b.node=n.id
                 WHERE n.pinned=1 AND n.deleted=0 AND b.version=json_extract(n.data,'$.version')",
                [],
                |r| r.get::<_, i64>(0),
            )?;
            let remaining = db.query_row(
                "SELECT COALESCE(sum(MAX(0, n.size - (SELECT COALESCE(sum(bytes),0) FROM blocks b
                    WHERE b.node=n.id AND b.version=json_extract(n.data,'$.version')))),0)
                 FROM nodes n INDEXED BY pins WHERE n.pinned=1 AND n.dir=0 AND n.deleted=0
                    AND n.state='clean' AND json_extract(n.data,'$.mime') NOT LIKE 'application/vnd.google-apps.%'",
                [], |r| r.get::<_, i64>(0),
            )?;
            (pinned as u64, remaining as u64)
        };
        let copies = self.allocating.remaining()?;
        let free = fs2::available_space(&cfg.cache)?;
        let reclaimable = stats["clean"].as_u64().unwrap().saturating_sub(pinned)
            + stats["thumbnails"].as_u64().unwrap();
        stats["total"] = json!(used);
        stats["free"] = json!(free);
        stats["pinned"] = json!(pinned);
        stats["reclaimable"] = json!(reclaimable);
        stats["retained"] = json!(used.saturating_sub(reclaimable));
        stats["pending_pins"] = json!(remaining);
        stats["pending_copies"] = json!(copies);
        stats["local_writable"] = json!(
            free.saturating_sub(cfg.min_free)
                .saturating_sub(remaining)
                .saturating_sub(copies)
        );
        Ok(stats)
    }
    pub(crate) fn clean_cache(&self) -> Result<Value> {
        let before = self.cache_stats()?;
        self.evict(u64::MAX)?;
        self.trim_to(0)?;
        let mut after = self.cache_stats()?;
        after["released"] = json!(
            before["total"]
                .as_u64()
                .unwrap()
                .saturating_sub(after["total"].as_u64().unwrap())
        );
        Ok(after)
    }
    pub(crate) fn relocate_cache(&self, base: &Path, revision: Option<u64>) -> Result<Value> {
        let _gate = self.storage.write();
        let _admission = self.mount.admission.write();
        ensure!(
            self.handles.lock().is_empty() && self.active.lock().is_empty(),
            "close files and wait for transfers before moving the cache"
        );
        let old = self.config();
        ensure!(
            revision.is_none_or(|r| r == old.revision),
            "settings changed, refresh"
        );
        let dest = base.join(&old.pool);
        validate_destination(&dest, &old)?;
        ensure!(!self.db.lock().query_row("SELECT EXISTS(SELECT 1 FROM tickets t JOIN nodes n ON n.id=t.node WHERE n.state='import')",[],|r|r.get::<_,bool>(0))?,"complete pending imports first");
        self.flush_all()?;
        let mut next = (*old).clone();
        next.cache = dest.clone();
        next.revision += 1;
        next.validate()?;
        let config = toml::to_string_pretty(&next)?;
        if self.service {
            ensure!(
                fs::read_to_string(dest.join(".adp-ready"))? == old.pool,
                "select the cache folder using Drive Pool or adp cache move"
            );
        } else if !dest.try_exists()? {
            fs::create_dir_all(&dest)?;
            crate::security::restrict(&dest, None)?;
        }
        let ready = dest.join(".adp-ready");
        for item in fs::read_dir(&dest)? {
            ensure!(item?.path() == ready, "choose a fresh cache location");
        }
        let needed = self.cache_stats()?["total"]
            .as_u64()
            .context("cache bytes")?;
        ensure!(
            fs2::available_space(&dest)? >= needed.saturating_add(next.min_free),
            "not enough cache space"
        );
        let mut copied = vec![];
        let mut dirs = vec![];
        let result = (|| -> Result<()> {
            for key in DIRS {
                let target = dest.join(key);
                fs::create_dir(&target)?;
                dirs.push(target.clone());
                for (p, bytes) in entries(&old.cache.join(key))? {
                    let out = target.join(p.file_name().context("invalid cache entry")?);
                    let mut input = fs::File::open(&p)?;
                    let mut file = fs::File::create_new(&out)?;
                    copied.push((p.clone(), out.clone()));
                    ensure!(
                        std::io::copy(&mut input, &mut file)? == bytes,
                        "cache changed during copy"
                    );
                    file.sync_all()?;
                    ensure!(
                        hash_file(&out)? == hash_file(&p)?,
                        "cache checksum mismatch"
                    );
                }
            }
            persist(&self.home.join("config.toml"), config.as_bytes())
        })();
        if let Err(e) = result {
            for (_, new) in &copied {
                fs::remove_file(new)?;
            }
            for dir in dirs {
                fs::remove_dir(dir)?;
            }
            return Err(e);
        }
        *self.cfg.write() = Arc::new(next);
        ipc::publish(self)?;
        self.events
            .publish("settings", json!({"revision":old.revision+1}));
        let mut leftovers = vec![];
        for (p, _) in copied {
            if fs::remove_file(&p).is_err() {
                leftovers.push(p);
            }
        }
        if ready.exists() {
            fs::remove_file(ready)?;
        }
        Ok(json!({"cache":dest,"verified":needed,"retained":leftovers}))
    }
}
