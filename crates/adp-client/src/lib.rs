// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Versioned, user-local ADP transport shared by Arke and its CLI.
//! No Drive credentials, cloud client, WinFsp bindings or SQLite in the GUI.
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const LIMIT: u32 = 16 * 1024 * 1024;
static SERIAL: AtomicU64 = AtomicU64::new(1);

/// The same profile is used by the console, the daemon and the portable GUI.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("ADP_HOME").map(PathBuf::from).or_else(|| {
        if let Some(path) =
            std::env::var_os("ProgramData").map(|p| PathBuf::from(p).join("ArkeDrivePool"))
            && path.join("service.json").is_file()
        {
            return Some(path);
        }
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("ProgramData"))
            .map(|p| PathBuf::from(p).join("ArkeDrivePool"))
    })
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Only the local, per-launch ADP pipe is valid. Reject device, path and UNC redirects.
fn endpoint(data: &Value) -> io::Result<&str> {
    let pipe = data["pipe"].as_str().unwrap_or_default();
    let valid = pipe.strip_prefix(r"\\.\pipe\arke-adp-").is_some_and(|id| {
        id.len() == 36
            && id.bytes().enumerate().all(|(i, ch)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    ch == b'-'
                } else {
                    ch.is_ascii_hexdigit()
                }
            })
    });
    if data["v"] != 2 {
        return Err(invalid(
            "Different ADP version. Upgrade Arke and the daemon together.",
        ));
    }
    if !valid {
        return Err(invalid("Invalid ADP endpoint"));
    }
    Ok(pipe)
}

/// A per-user DOS mapping can shadow the service's global letter. Check both
/// the filesystem identity and the pool serial from the calling session.
#[cfg(windows)]
pub fn verify_volume(letter: char, pool: &str) -> io::Result<()> {
    use std::ptr::null_mut;
    let expected = pool
        .get(..8)
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .ok_or_else(|| invalid("Invalid pool ID"))?;
    if !letter.is_ascii_uppercase() {
        return Err(invalid("Invalid ADP drive letter"));
    }
    let letter = [letter as u16, u16::from(b':'), u16::from(b'\\'), 0];
    let mut serial = 0;
    let mut kind = [0u16; 64];
    // SAFETY: letter is terminated. Both outputs have their declared lengths.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW(
            letter.as_ptr(),
            null_mut(),
            0,
            &raw mut serial,
            null_mut(),
            null_mut(),
            kind.as_mut_ptr(),
            kind.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if serial != expected || !kind.starts_with(&[65, 68, 80, 0]) {
        return Err(invalid(
            "Drive letter points to a different volume in this session",
        ));
    }
    Ok(())
}

/// A service in session 0 cannot see a user's local drive mappings. Reject a
/// collision before the service can detach the current volume. The daemon also
/// checks its own namespace and clients verify the mounted volume separately.
#[cfg(windows)]
fn check_mount_target(session: &Value, method: &str, args: &Value) -> io::Result<()> {
    let target = match method {
        "settings.apply" | "settings.preview" => args["patch"]["letter"].as_str(),
        "mount.start" | "mount.remount" if session["mounted"] == false => {
            session["volume"].as_str()
        }
        _ => return Ok(()),
    };
    let Some(letter) = target
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
    else {
        return Ok(());
    };
    if !letter.is_ascii_uppercase()
        || (session["mounted"] == true
            && session["volume"]
                .as_str()
                .is_some_and(|v| v.starts_with(letter)))
    {
        return Ok(());
    }
    // SAFETY: GetLogicalDrives takes no pointers and reads the caller's drive mask.
    let drives = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error());
    }
    if drives & (1 << (letter as u8 - b'A')) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "drive letter already in use in this Windows session",
        ));
    }
    Ok(())
}

/// Validated user-session discovery record. A stale record still needs a live handshake.
pub fn runtime(root: &Path) -> io::Result<Value> {
    let data = serde_json::from_slice(&fs::read(root.join("runtime.json"))?)?;
    endpoint(&data)?;
    Ok(data)
}

#[cfg(windows)]
fn available(file: &File) -> io::Result<bool> {
    use std::ptr::null_mut;
    let mut bytes = 0;
    // SAFETY: this is our live, read-enabled named pipe and the output is writable.
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &raw mut bytes,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes != 0)
}
#[cfg(not(windows))]
fn available(_file: &File) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

fn receive(
    file: &mut File,
    mut buf: &mut [u8],
    cancel: &AtomicBool,
    start: Instant,
    timeout: Duration,
) -> io::Result<()> {
    while !buf.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if start.elapsed() > timeout {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if !available(file)? {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        }
        let n = file.read(buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Blocking. Use from a worker. Dropping a search closes the pipe so ADP stops scanning.
pub fn call(
    session: &Value,
    method: &str,
    args: &Value,
    cancel: &AtomicBool,
    timeout: Duration,
) -> io::Result<Value> {
    let mut opts = OpenOptions::new();
    #[cfg(windows)]
    opts.security_qos_flags(0x10000); // SECURITY_IDENTIFICATION
    let pipe = endpoint(session)?;
    #[cfg(windows)]
    check_mount_target(session, method, args)?;
    let start = Instant::now();
    let mut file = loop {
        match opts.read(true).write(true).open(pipe) {
            Err(e)
                if e.raw_os_error() == Some(231)
                    && start.elapsed() < Duration::from_millis(300) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            file => break file?,
        }
    };
    #[cfg(windows)]
    if let Some(expected) = session["pid"].as_u64() {
        let mut pid = 0;
        // SAFETY: the opened local pipe stays live throughout the query.
        if unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
                file.as_raw_handle(),
                &raw mut pid,
            )
        } == 0
            || u64::from(pid) != expected
        {
            return Err(invalid("ADP service changed. Reconnect to continue."));
        }
    }
    let id = format!(
        "{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    let req = serde_json::to_vec(&json!({"v":2,"id":id,"method":method,"params":args}))?;
    let size = u32::try_from(req.len())
        .ok()
        .filter(|s| *s <= LIMIT)
        .ok_or_else(|| invalid("ADP request too large"))?;
    file.write_all(&size.to_le_bytes())?;
    file.write_all(&req)?;
    let mut header = [0; 4];
    receive(&mut file, &mut header, cancel, start, timeout)?;
    let len = u32::from_le_bytes(header);
    if len > LIMIT {
        return Err(invalid("ADP reply too large"));
    }
    let mut data = vec![0; len as usize];
    receive(&mut file, &mut data, cancel, start, timeout)?;
    let mut reply: Value = serde_json::from_slice(&data)?;
    if reply["v"] != 2 || reply["id"] != id {
        return Err(invalid("ADP reply mismatch"));
    }
    if let Some(msg) = reply["error"].as_str() {
        return Err(io::Error::other(msg.to_owned()));
    }
    Ok(reply["result"].take())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn changing_letters_checks_drives_visible_to_the_caller()
    -> Result<(), Box<dyn std::error::Error>> {
        let drive = std::env::var("SystemDrive")?;
        let letter = drive
            .chars()
            .next()
            .ok_or("missing system drive letter")?
            .to_ascii_lowercase();
        let current = if letter == 'v' { "U:\\" } else { "V:\\" };
        let session = json!({"mounted":true,"volume":current});
        for method in ["settings.preview", "settings.apply"] {
            let err = check_mount_target(&session, method, &json!({"patch":{"letter":letter}}))
                .err()
                .ok_or("system drive is occupied")?;
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            check_mount_target(&session, method, &json!({"patch":{"show_trash":false}}))?;
        }
        let stopped = json!({"mounted":false,"volume":format!("{drive}\\")});
        let err = check_mount_target(&stopped, "mount.start", &Value::Null)
            .err()
            .ok_or("occupied since unmount")?;
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        check_mount_target(&session, "mount.stop", &Value::Null)?;
        Ok(())
    }

    #[test]
    fn accepts_only_versioned_local_adp_pipe() {
        let pipe = r"\\.\pipe\arke-adp-c923bcf2-98ad-4fa9-a13b-baf6646080ba";
        assert_eq!(endpoint(&json!({"pipe":pipe,"v":2})).ok(), Some(pipe));
        assert!(endpoint(&json!({"pipe":pipe,"v":3})).is_err());
        for path in [
            r"\\server\pipe\other",
            r"\\.\pipe\arke-adp-..\pipe",
            r"\\.\pipe\other",
        ] {
            assert!(endpoint(&json!({"pipe":path,"v":2})).is_err());
        }
    }
}
