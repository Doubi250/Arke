//! Read only the CN locator and supported Windows process/registration data.
//! Never infer a live profile from a similarly named directory.
use super::*;
use std::io::Read;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::*,
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    },
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
};
fn setting(root: winreg::HKEY, path: &str) -> Result<Option<String>> {
    match RegKey::predef(root)
        .open_subkey(path)
        .and_then(|key| key.get_value::<String, _>("HANA_HOME"))
    {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn installed_version() -> Result<String> {
    let uninstall = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let root = RegKey::predef(hive);
        let entries = match root.open_subkey(uninstall) {
            Ok(key) => key,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for sub in entries.enum_keys() {
            let Ok(app) = entries.open_subkey(sub?) else {
                continue;
            };
            if app
                .get_value::<String, _>("DisplayName")
                .is_ok_and(|s| s.starts_with("小花助手"))
            {
                return Ok(app.get_value("DisplayVersion")?);
            }
        }
    }
    Ok("unknown".into())
}
pub(super) fn location(cfg: &Config) -> Result<Value> {
    ensure!(
        !cfg.demo,
        "the lab does not access the real Hana installation"
    );
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no user session")?)
        .join(r"HanaAgent\locators");
    let mut paths = Vec::new();
    for file in fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name().to_string_lossy().into_owned();
        if !name.starts_with("hana-cn-") || !name.ends_with(".json") {
            continue;
        }
        let locator: Value = serde_json::from_slice(&fs::read(file.path())?)?;
        if locator["editionId"] == "hana-cn" && locator["appId"] == "cn.hanaagent.desktop" {
            paths.push(argument(&locator, "homeDir")?.to_owned());
        }
    }
    let user = setting(HKEY_CURRENT_USER, "Environment")?;
    let machine = setting(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    )?;
    ensure!(!paths.is_empty(), "Hana-CN not located");
    Ok(json!({"roots":paths,"user":user,"machine":machine,"version":installed_version()?}))
}
pub(super) fn check_selection(b: &Binding, cfg: &Config) -> Result<String> {
    if cfg.demo {
        return Ok("synthetic".into());
    }
    let found = location(cfg)?;
    let path = lower(&b.local.to_string_lossy());
    ensure!(
        found["roots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|root| root.as_str().is_some_and(|s| lower(s) == path)),
        "choose the active CN profile from the official locator"
    );
    for name in ["user", "machine"] {
        if let Some(s) = found[name].as_str() {
            ensure!(
                lower(s) == path,
                "HANA_HOME disagrees with the selected profile"
            );
        }
    }
    Ok(argument(&found, "version")?.to_owned())
}
fn server(pid: u32, root: &Path) -> Result<bool> {
    let mut name = [0u16; 32768];
    let mut n = name.len() as u32;
    // SAFETY: process handle has query-only access. Inaccessible instances
    // prevent publishing an uncertain version.
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return Ok(true);
        }
        let ok = QueryFullProcessImageNameW(p, 0, name.as_mut_ptr(), &mut n);
        CloseHandle(p);
        if ok == 0 {
            return Ok(true);
        }
    }
    let path = PathBuf::from(String::from_utf16(&name[..n as usize])?);
    Ok(local::overlaps(&path, root))
}
pub(super) fn busy(b: &Binding, cfg: &Config) -> Result<bool> {
    if cfg.demo {
        return Ok(b.local.with_extension("running").is_file());
    }
    // SAFETY: the snapshot owns all entries during enumeration. The handle
    // is closed once even when an individual process vanishes.
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(handle, &mut entry);
        let mut desktop = false;
        let mut servers = vec![];
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            match String::from_utf16_lossy(&entry.szExeFile[..len])
                .to_lowercase()
                .as_str()
            {
                "小花助手.exe" => desktop = true,
                "hana-server.exe" => servers.push(entry.th32ProcessID),
                _ => {}
            }
            ok = Process32NextW(handle, &mut entry);
        }
        let end = std::io::Error::last_os_error();
        CloseHandle(handle);
        if end.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(end.into());
        }
        for id in servers {
            if server(id, &b.local)? {
                return Ok(true);
            }
        }
        Ok(desktop)
    }
}
pub(super) fn sqlite_checks(root: &Path, tree: &Tree, temp: &Path) -> Result<usize> {
    let mut count = 0;
    for (key, v) in tree {
        if v.dir || v.bytes < 16 {
            continue;
        }
        let file = root.join(relative(key)?);
        let mut header = [0; 16];
        fs::File::open(&file)?.read_exact(&mut header)?;
        if header != *b"SQLite format 3\0" {
            continue;
        }
        let scratch = tempfile::tempdir_in(temp)?;
        let dest = scratch.path().join("check.sqlite");
        fs::copy(&file, &dest)?;
        for suffix in ["-wal", "-journal"] {
            let k = format!("{key}{suffix}");
            if tree.contains_key(&k) {
                fs::copy(
                    root.join(&k),
                    scratch.path().join(format!("check.sqlite{suffix}")),
                )?;
            }
        }
        let db = rusqlite::Connection::open(&dest)?;
        let result: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(result == "ok", "isolated SQLite integrity check failed");
        count += 1;
    }
    Ok(count)
}
