//! User-only ACLs and Windows DPAPI, shared by OAuth, upload sessions and IPC.
use anyhow::{Result, ensure};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

pub fn restrict(path: &std::path::Path, service: Option<&str>) -> Result<()> {
    let sid = sid()?;
    let mut cmd = std::process::Command::new("icacls.exe");
    cmd.arg(path).args([
        "/inheritance:r",
        "/grant:r",
        &format!("*{sid}:(OI)(CI)F"),
        "*S-1-5-18:(OI)(CI)F",
    ]);
    if let Some(user) = service {
        ensure!(
            user.starts_with("S-1-5-80-")
                && user[2..].chars().all(|c| c.is_ascii_digit() || c == '-'),
            "invalid virtual identity"
        );
        cmd.arg(format!("*{user}:(OI)(CI)F"));
    }
    ensure!(
        cmd.output()?.status.success(),
        "cannot secure {}",
        path.display()
    );
    Ok(())
}
pub fn sid() -> Result<String> {
    let mut handle = null_mut();
    // SAFETY: handle points to an owned token, opened for query only.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: process is the current process, handle is writable.
    ensure!(
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) } != 0,
        std::io::Error::last_os_error()
    );
    let mut buf = [0usize; 32];
    let mut size = 0;
    // SAFETY: the aligned buffer is large enough for TOKEN_USER plus SECURITY_MAX_SID_SIZE.
    let ok = unsafe {
        GetTokenInformation(
            handle,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut size,
        )
    };
    let err = std::io::Error::last_os_error();
    // SAFETY: this is the only token reference.
    unsafe { CloseHandle(handle) };
    ensure!(ok != 0, err);
    // SAFETY: GetTokenInformation initialized the TOKEN_USER in buf.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    // SAFETY: TOKEN_USER points into the live token buffer.
    unsafe { sid_text(user.User.Sid) }
}
unsafe fn sid_text(sid: *mut std::ffi::c_void) -> Result<String> {
    let mut text = null_mut();
    // SAFETY: the caller keeps the SID alive, Windows allocates a UTF-16 string.
    ensure!(
        unsafe { ConvertSidToStringSidW(sid, &mut text) } != 0,
        std::io::Error::last_os_error()
    );
    // SAFETY: ConvertSidToStringSidW returned a terminated wide string.
    let value = unsafe { winfsp::U16CStr::from_ptr_str(text) }.to_string_lossy();
    // SAFETY: Windows specifies LocalFree for the SID string.
    unsafe { LocalFree(text.cast()) };
    Ok(value)
}
/// Accept individual Windows / Microsoft Entra account SIDs only. No SDDL aliases.
pub fn user_sid(sid: &str) -> Result<()> {
    let parts = sid
        .strip_prefix("S-1-5-21-")
        .or_else(|| sid.strip_prefix("S-1-12-1-"));
    ensure!(
        parts.is_some_and(|p| p.split('-').count() == 4
            && p.split('-')
                .all(|v| v.parse::<u32>().is_ok_and(|n| n.to_string() == v))),
        "expected an individual user SID"
    );
    Ok(())
}
/// Persist individual users and per-service identities, never arbitrary SDDL.
pub fn grant_sid(value: &str) -> Result<()> {
    if let Some(parts) = value.strip_prefix("S-1-5-80-") {
        ensure!(
            parts.split('-').count() == 5
                && parts
                    .split('-')
                    .all(|n| n.parse::<u32>().is_ok_and(|v| v.to_string() == n)),
            "expected a service SID"
        );
        Ok(())
    } else {
        user_sid(value)
    }
}

pub fn resolve_account(value: &str) -> Result<String> {
    use windows_sys::Win32::Security::{LookupAccountNameW, SidTypeUser};
    let value = value.trim();
    if value.starts_with("S-") {
        grant_sid(value)?;
        return Ok(value.into());
    }
    ensure!(
        !value.is_empty() && !value.contains('\0'),
        "select a Windows user"
    );
    let name: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    let mut buf = [0usize; 16];
    let mut domain = [0u16; 256];
    let mut bytes = size_of_val(&buf) as u32;
    let mut units = domain.len() as u32;
    let mut kind = 0;
    // SAFETY: name is terminated, the SID and domain buffers are sized in bytes and UTF-16 units respectively.
    let ok = unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
            domain.as_mut_ptr(),
            &mut units,
            &mut kind,
        )
    };
    ensure!(ok != 0, std::io::Error::last_os_error());
    // SAFETY: LookupAccountNameW initialized this aligned SID.
    let result = unsafe { sid_text(buf.as_mut_ptr().cast()) }?;
    ensure!(
        kind == SidTypeUser || result.starts_with("S-1-5-80-"),
        "select an individual Windows user or service"
    );
    grant_sid(&result)?;
    Ok(result)
}

pub fn owner(home: &std::path::Path) -> Result<String> {
    let path = home.join("service.json");
    if !path.is_file() {
        return sid();
    }
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    ensure!(
        record["service_sid"] == sid()?,
        "service profile belongs to a different Windows identity"
    );
    let owner = record["owner"].as_str().unwrap_or_default();
    user_sid(owner)?;
    Ok(owner.to_owned())
}
pub fn descriptor(owner: &str, grants: &[crate::model::Access]) -> Result<Vec<u8>> {
    let sid = sid()?;
    let mut acl = format!("O:{sid}G:{sid}D:P(A;OICI;FA;;;{owner})(A;OICI;FA;;;SY)");
    if owner != sid {
        user_sid(owner)?;
        acl.push_str(&format!("(A;OICI;FA;;;{sid})"));
    }
    for grant in grants {
        grant_sid(&grant.sid)?;
        ensure!(grant.sid != owner, "owner already has full access");
        let rights = if grant.write { "0x1301bf" } else { "FRFX" };
        acl.push_str(&format!("(A;OICI;{rights};;;{})", grant.sid));
    }
    acl.push('\0');
    let s: Vec<u16> = acl.encode_utf16().collect();
    let mut ptr = null_mut();
    let mut len = 0;
    // SAFETY: s is a NUL-terminated SDDL. Both outputs are writable.
    ensure!(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(s.as_ptr(), 1, &mut ptr, &mut len)
        } != 0,
        std::io::Error::last_os_error()
    );
    // SAFETY: descriptor is a self-relative buffer of len bytes returned by Windows.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize) }.to_vec();
    // SAFETY: Windows owns the original allocation until here.
    unsafe { LocalFree(ptr) };
    Ok(bytes)
}
pub fn crypt(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len())?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    let ok = if encrypt {
        // SAFETY: input remains valid, out is a Windows-allocated result. No machine-wide flag.
        unsafe {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    } else {
        // SAFETY: same bounded input and output buffers as above.
        unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    ensure!(ok != 0, std::io::Error::last_os_error());
    // SAFETY: successful DPAPI result stays valid until LocalFree.
    let data = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    // SAFETY: DPAPI allocates with LocalAlloc.
    unsafe { LocalFree(out.pbData.cast()) };
    Ok(data)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn user_only() -> Result<()> {
        assert!(sid()?.starts_with("S-1-"));
        let name = std::env::var("USERNAME")?;
        assert_eq!(resolve_account(&name)?, sid()?);
        assert!(resolve_account("S-1-5-32-544").is_err());
        assert!(resolve_account("S-1-5-80-0").is_err());
        assert!(!descriptor(&sid()?, &[])?.is_empty());
        let v = crypt(b"refresh", true)?;
        assert_ne!(v, b"refresh");
        assert_eq!(crypt(&v, false)?, b"refresh");
        Ok(())
    }
}
