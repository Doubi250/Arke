//! Serialized changes to the live WinFsp host. Never hold the SQL lock while stopping it.
use crate::{
    engine::{Engine, persist},
    ipc,
    model::*,
    security, volume,
};
use anyhow::{Context, Result, ensure};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use winfsp::host::FileSystemHost;

#[derive(Default)]
pub struct Mount {
    pool: OnceLock<Weak<Engine>>,
    pub(crate) pipe: OnceLock<String>,
    host: Mutex<Option<FileSystemHost<volume::Volume>>>,
    pub(crate) admission: RwLock<()>,
    pub(crate) drained: parking_lot::Condvar,
    pub(crate) cached: volume::CachedReaders,
    mounted: AtomicBool,
    error: Mutex<String>,
}

impl Engine {
    pub fn attach(self: &Arc<Self>, mount: bool) -> Result<()> {
        self.mount
            .pool
            .set(Arc::downgrade(self))
            .expect("already attached");
        if mount && let Err(e) = self.mount_control("mount.start", &Value::Null) {
            if !self.service {
                return Err(e);
            }
            *self.mount.error.lock() = e.to_string();
        }
        Ok(())
    }
    pub fn mounted(&self) -> bool {
        self.mount.mounted.load(Ordering::Acquire)
    }
    pub fn mount_error(&self) -> String {
        self.mount.error.lock().clone()
    }
    pub fn shutdown_volume(&self) {
        self.mount.host.lock().take();
        self.mount.mounted.store(false, Ordering::Release);
    }
    fn mount_here(&self, host: &mut Option<FileSystemHost<volume::Volume>>) -> Result<()> {
        let pool = self
            .mount
            .pool
            .get()
            .and_then(Weak::upgrade)
            .context("no daemon")?;
        *host = Some(volume::mount(pool)?);
        self.mount.mounted.store(true, Ordering::Release);
        self.mount.error.lock().clear();
        Ok(())
    }
    /// The caller holds the admission gate, so no new opens can slip in.
    /// The WinFsp Cleanup callback may still be draining the last handle.
    pub(crate) fn wait_closed(&self) -> Result<()> {
        let mut open = self.handles.lock();
        self.mount.drained.wait_while_for(
            &mut open,
            |handles| !handles.is_empty(),
            std::time::Duration::from_millis(750),
        );
        ensure!(open.is_empty(), "close open pool files first");
        Ok(())
    }
    fn detach(&self, host: &mut Option<FileSystemHost<volume::Volume>>) -> Result<()> {
        self.wait_closed()?;
        self.flush_all()?;
        host.take();
        self.mount.mounted.store(false, Ordering::Release);
        Ok(())
    }
    pub fn mount_control(&self, method: &str, args: &Value) -> Result<Value> {
        let mut host = self.mount.host.lock();
        let old = self.config();
        if let Some(id) = args.get("pool") {
            ensure!(*id == old.pool, "pool changed")
        }
        if let Some(rev) = args.get("revision") {
            ensure!(*rev == old.revision, "settings changed; refresh and retry")
        }
        let mapped = || -> Result<Vec<String>> {
            let c = self.db.lock();
            let mut q = c.prepare("SELECT id FROM app_roots WHERE mode='mapping' ORDER BY id")?;
            Ok(q.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        match method {
            "settings.apply" | "settings.preview" => {
                ensure!(
                    !self
                        .validation
                        .as_ref()
                        .is_some_and(|t| t.test_letter.is_some()),
                    "mount settings are locked during installed-service acceptance"
                );
                let mut value = serde_json::to_value(&*old)?;
                let patch = args["patch"]
                    .as_object()
                    .context("expected settings patch")?;
                for (key, new) in patch {
                    ensure!(
                        value.get(key).is_some()
                            && !matches!(key.as_str(), "pool" | "demo" | "revision" | "cache"),
                        "setting cannot be edited here: {key}"
                    );
                    value[key] = new.clone();
                }
                let mut next: Config = serde_json::from_value(value)?;
                next.letter = next.letter.to_ascii_uppercase();
                for grant in &mut next.access {
                    grant.sid = security::resolve_account(&grant.sid)?;
                }
                next.revision += 1;
                next.validate()?;
                security::descriptor(&self.owner, &next.access)?;
                let remount = host.is_some()
                    && (next.letter != old.letter
                        || next.mount_type != old.mount_type
                        || next.volume_name != old.volume_name
                        || next.access != old.access);
                if next.letter != old.letter {
                    ensure!(
                        !std::path::Path::new(&format!("{}:\\", next.letter)).try_exists()?,
                        "drive letter already in use"
                    );
                }
                let mappings = if remount || next.mount_type != old.mount_type {
                    mapped()?
                } else {
                    vec![]
                };
                if method == "settings.preview" {
                    return Ok(
                        json!({"settings":next,"remount":remount,"open":self.handles.lock().len(),"mappings":mappings}),
                    );
                }
                ensure!(
                    mappings.is_empty() || next.mount_type == "disk",
                    "restore mapped folders before switching to a network mount"
                );
                ensure!(
                    mappings.is_empty() || args["mappings"] == json!(mappings),
                    "mapped applications will be disconnected, review before remounting"
                );
                let bytes = toml::to_string_pretty(&next)?;
                let _gate = remount.then(|| self.mount.admission.write());
                if remount {
                    self.detach(&mut host)?
                }
                *self.cfg.write() = Arc::new(next);
                let result = (|| -> Result<()> {
                    if remount {
                        self.mount_here(&mut host)?;
                    }
                    persist(&self.home.join("config.toml"), bytes.as_bytes())
                })();
                if let Err(e) = result {
                    *self.cfg.write() = old;
                    if remount {
                        self.shutdown_host_under_lock(&mut host);
                        if let Err(recovery) = self.mount_here(&mut host) {
                            *self.mount.error.lock() = format!("{e}; remount: {recovery}");
                            ipc::publish(self)?;
                            anyhow::bail!("{}", self.mount_error())
                        }
                    }
                    return Err(e);
                }
                self.notify("/");
            }
            "mount.start" | "mount.stop" | "mount.remount" => {
                let _gate = self.mount.admission.write();
                if method != "mount.start" && host.is_some() {
                    let ids = mapped()?;
                    ensure!(
                        ids.is_empty() || args["mappings"] == json!(ids),
                        "mapped applications will be disconnected, review before unmounting"
                    );
                    self.detach(&mut host)?
                }
                if method != "mount.stop"
                    && host.is_none()
                    && let Err(e) = self.mount_here(&mut host)
                {
                    *self.mount.error.lock() = e.to_string();
                    ipc::publish(self)?;
                    return Err(e);
                }
            }
            _ => anyhow::bail!("unknown mount action"),
        }
        ipc::publish(self)?;
        self.events.publish(
            "settings",
            json!({"revision":self.config().revision,"mounted":self.mounted()}),
        );
        self.summary()
    }
    fn shutdown_host_under_lock(&self, host: &mut Option<FileSystemHost<volume::Volume>>) {
        host.take();
        self.mount.mounted.store(false, Ordering::Release);
    }
}
