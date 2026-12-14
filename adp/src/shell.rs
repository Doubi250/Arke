//! Per-user Explorer integration. No elevated registry writer. The service owns
//! the volume but the interactive user's shell owns its presentation.
use crate::{engine::persist, model::Config};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
};
#[link(name = "shell32")]
unsafe extern "system" {
    fn SHChangeNotify(event: i32, flags: u32, path: *const u16, other: *const u16);
}
fn refresh(letter: char) {
    let path: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    // SAFETY: synchronous notification with one valid NUL-terminated drive path.
    unsafe { SHChangeNotify(0x2000, 0x1005, path.as_ptr(), std::ptr::null()) }
}
#[derive(Serialize, Deserialize)]
struct Original {
    old: Option<String>,
    applied: String,
    created: bool,
}
#[derive(Serialize, Deserialize)]
struct Changes {
    letter: char,
    id: uuid::Uuid,
    icon: Option<Original>,
    label: Option<Original>,
}
impl Changes {
    fn icon_key(&self) -> String {
        format!(
            r"Software\Classes\Applications\Explorer.exe\Drives\{}\DefaultIcon",
            self.letter
        )
    }
    fn label_key(&self) -> String {
        format!(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##ADP#{}",
            &self.id.to_string()[..8]
        )
    }
}
fn current(path: &str, name: &str) -> Result<(Option<String>, bool)> {
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    match hk.open_subkey(path) {
        Ok(k) => match k.get_value::<String, _>(name) {
            Ok(text) => Ok((Some(text), false)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok((None, false)),
            Err(e) => Err(e.into()),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok((None, true)),
        Err(e) => Err(e.into()),
    }
}
fn plan(path: &str, name: &str, applied: String) -> Result<Original> {
    let (old, created) = current(path, name)?;
    Ok(Original {
        old,
        applied,
        created,
    })
}
fn set(path: &str, name: &str, o: &Original) -> Result<()> {
    let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(path)?;
    k.set_value(name, &o.applied)?;
    Ok(())
}
fn reset(path: &str, name: &str, o: &Original) -> Result<()> {
    if current(path, name)?.0.as_ref() != Some(&o.applied) {
        return Ok(());
    }
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    let k = hk.open_subkey_with_flags(path, KEY_SET_VALUE | KEY_READ)?;
    if let Some(old) = &o.old {
        k.set_value(name, old)?
    } else {
        k.delete_value(name)?
    }
    if o.created && k.enum_keys().next().is_none() && k.enum_values().next().is_none() {
        hk.delete_subkey(path)?;
    }
    Ok(())
}
fn revert(file: &Path) -> Result<()> {
    if !file.try_exists()? {
        return Ok(());
    }
    let record: Changes = serde_json::from_slice(&fs::read(file)?)?;
    ensure!(record.letter.is_ascii_uppercase(), "invalid saved drive");
    if let Some(icon) = &record.icon {
        reset(&record.icon_key(), "", icon)?;
    }
    if let Some(label) = &record.label {
        reset(&record.label_key(), "_LabelFromReg", label)?;
    }
    refresh(record.letter);
    fs::remove_file(file)?;
    Ok(())
}
fn apply(file: &Path, config: &Config) -> Result<()> {
    let mut record = Changes {
        letter: config.letter,
        id: uuid::Uuid::parse_str(&config.pool)?,
        icon: None,
        label: None,
    };
    if config.icon != "system" {
        let (name, bytes): (&str, &[u8]) = if config.icon == "cloud" {
            (
                "cloud.ico",
                include_bytes!(concat!(env!("OUT_DIR"), "/cloud.ico")),
            )
        } else {
            (
                "drive.ico",
                include_bytes!(concat!(env!("OUT_DIR"), "/drive.ico")),
            )
        };
        let path = file.with_file_name(name);
        if !path.is_file() || fs::read(&path)? != bytes {
            persist(&path, bytes)?;
        }
        record.icon = Some(plan(
            &record.icon_key(),
            "",
            format!("{},0", path.display()),
        )?);
    }
    if config.mount_type == "network" {
        record.label = Some(plan(
            &record.label_key(),
            "_LabelFromReg",
            config.volume_name.clone(),
        )?);
    }
    persist(file, &serde_json::to_vec(&record)?)?;
    if let Some(icon) = &record.icon {
        set(&record.icon_key(), "", icon)?;
    }
    if let Some(label) = &record.label {
        set(&record.label_key(), "_LabelFromReg", label)?;
    }
    refresh(record.letter);
    Ok(())
}

fn directory(home: &Path) -> Result<PathBuf> {
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("not a desktop session")?);
    Ok(base
        .join("ArkeDrivePool")
        .join("shell")
        .join(crate::model::stable(&home.to_string_lossy())))
}
/// Watch only the small local discovery file. No network requests or repeated API calls when idle.
pub fn watch(home: &Path, once: bool, restore: bool) -> Result<()> {
    let root = directory(home)?;
    fs::create_dir_all(&root)?;
    let record = root.join("changes.json");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(root.join("watch.lock"))?;
    let quit = root.join("stop.request");
    if let Err(error) = lock.try_lock() {
        if let std::fs::TryLockError::Error(e) = error {
            return Err(e.into());
        }
        if !restore {
            return Ok(());
        }
        // Only the owner can request shutdown in their own Shell profile.
        // Let the watcher put back values it owns before replacing the binary.
        fs::write(&quit, [])?;
        let start = std::time::Instant::now();
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    ensure!(
                        start.elapsed() < Duration::from_secs(12),
                        "shell companion did not stop"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    if quit.try_exists()? {
        fs::remove_file(&quit)?;
    }
    let _applications = (!once && !restore && home.join("service.json").is_file())
        .then(|| crate::bindings::watch(home))
        .transpose()?;
    let mut last = None;
    let mut first = true;
    loop {
        let stamp = fs::metadata(home.join("runtime.json"))
            .and_then(|m| m.modified())
            .ok();
        if first || stamp != last || restore {
            revert(&record)?;
            if restore {
                return Ok(());
            }
            if stamp.is_some() {
                let status = crate::ipc::call(home, "pool.status", &serde_json::Value::Null)?;
                if status["mounted"] == true {
                    let cfg: Config = serde_json::from_value(status["settings"].clone())?;
                    cfg.validate()?;
                    ensure!(status["pool"] == cfg.pool, "unexpected pool");
                    arke_adp_client::verify_volume(cfg.letter, &cfg.pool)?;
                    apply(&record, &cfg)?;
                }
            }
            first = false;
            last = stamp;
        }
        if once {
            return Ok(());
        }
        if quit.try_exists()? || (!home.join("service.json").is_file() && stamp.is_none()) {
            revert(&record)?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(900));
    }
}
