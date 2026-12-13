//! One-use owner -> service migration. The runtime PID is checked against SCM
//! and the opened local pipe. Only ciphertext is passed through JSON IPC.
use crate::{
    engine::Engine,
    ipc,
    model::{now, uuid},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use parking_lot::Mutex;
use ring::{
    aead,
    agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519},
    hkdf,
    rand::SystemRandom,
};
use serde_json::{Value, json};
use std::{path::Path, ptr::null};
use windows_sys::Win32::System::Services::*;

struct Challenge {
    id: String,
    expires: i64,
    key: EphemeralPrivateKey,
}
#[derive(Default)]
pub struct Channel(Mutex<Option<Challenge>>);
fn ephemeral() -> Result<(EphemeralPrivateKey, String)> {
    let key = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("key generation failed"))?;
    let public = key
        .compute_public_key()
        .map_err(|_| anyhow::anyhow!("public key unavailable"))?;
    Ok((key, B64.encode(public.as_ref())))
}
fn shared(key: EphemeralPrivateKey, peer: &str, id: &str) -> Result<aead::LessSafeKey> {
    let public = UnparsedPublicKey::new(&X25519, B64.decode(peer)?);
    let prk = agreement::agree_ephemeral(key, &public, |bytes| {
        hkdf::Salt::new(hkdf::HKDF_SHA256, id.as_bytes()).extract(bytes)
    })
    .map_err(|_| anyhow::anyhow!("invalid service exchange"))?;
    let okm = prk
        .expand(&[b"ADP-v2-credentials"], &aead::AES_256_GCM)
        .map_err(|_| anyhow::anyhow!("key derivation failed"))?;
    Ok(aead::LessSafeKey::new(aead::UnboundKey::from(okm)))
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().context("invalid credential envelope")
}
fn seal(challenge: &Value, mut payload: Vec<u8>) -> Result<Value> {
    let (key, public) = ephemeral()?;
    let id = field(challenge, "id")?;
    let cipher = shared(key, field(challenge, "public")?, id)?;
    cipher
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key([0; 12]),
            aead::Aad::from(id),
            &mut payload,
        )
        .map_err(|_| anyhow::anyhow!("cannot seal transfer"))?;
    Ok(json!({"id":id,"public":public,"sealed":B64.encode(payload)}))
}
impl Channel {
    fn begin(&self) -> Result<Value> {
        let (key, public) = ephemeral()?;
        let id = uuid();
        *self.0.lock() = Some(Challenge {
            id: id.clone(),
            key,
            expires: now() + 30_000,
        });
        Ok(json!({"id":id,"public":public}))
    }
    fn open(&self, args: &Value) -> Result<Vec<u8>> {
        let c = self.0.lock().take().context("missing handoff request")?;
        ensure!(
            c.expires > now() && c.id == field(args, "id")?,
            "stale request"
        );
        let key = shared(c.key, field(args, "public")?, &c.id)?;
        let mut sealed = B64.decode(field(args, "sealed")?)?;
        let len = key
            .open_in_place(
                aead::Nonce::assume_unique_for_key([0; 12]),
                aead::Aad::from(c.id.as_str()),
                &mut sealed,
            )
            .map_err(|_| anyhow::anyhow!("untrusted handoff"))?
            .len();
        sealed.truncate(len);
        Ok(sealed)
    }
}
struct Handle(SC_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened once, exclusively for this query.
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}
fn server_pid(name: &str) -> Result<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut used = 0;
    // SAFETY: local SCM, read-only query, terminated name and sized process status buffer.
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        ensure!(!scm.is_null(), std::io::Error::last_os_error());
        let scm = Handle(scm);
        let svc = OpenServiceW(scm.0, wide.as_ptr(), SERVICE_QUERY_STATUS);
        ensure!(!svc.is_null(), std::io::Error::last_os_error());
        let svc = Handle(svc);
        ensure!(
            QueryServiceStatusEx(
                svc.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                size_of_val(&status) as u32,
                &mut used
            ) != 0,
            std::io::Error::last_os_error()
        );
    }
    ensure!(
        status.dwCurrentState == SERVICE_RUNNING,
        "service not running"
    );
    Ok(status.dwProcessId)
}
pub fn send(home: &Path, payload: Vec<u8>) -> Result<()> {
    let profile: Value = serde_json::from_slice(&std::fs::read(home.join("service.json"))?)?;
    let name = field(&profile, "name")?;
    ensure!(
        matches!(name, "ArkeDrivePool" | "ArkeDrivePoolLab")
            && profile["owner"] == crate::security::sid()?,
        "wrong service owner"
    );
    let runtime = arke_adp_client::runtime(home)?;
    ensure!(
        runtime["pid"] == server_pid(name)?,
        "unexpected service PID"
    );
    let challenge = ipc::call(home, "vault.begin", &Value::Null)?;
    let encrypted = seal(&challenge, payload)?;
    ipc::call(home, "vault.receive", &encrypted)?;
    Ok(())
}
impl Engine {
    pub(crate) fn vault(&self, method: &str, args: &Value) -> Result<Value> {
        ensure!(self.service, "not a service");
        if method == "vault.begin" {
            return self.channel.begin();
        }
        let data = self.channel.open(args)?;
        if self.config().demo {
            ensure!(data == b"ADP lab roundtrip", "not test data");
            let encrypted = crate::security::crypt(&data, true)?;
            crate::engine::persist(&self.home.join("test.dpapi"), &encrypted)?;
        } else {
            self.receive_credentials(&data)?;
        }
        Ok(json!({"installed":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_is_confidential_one_use_and_authenticated() -> Result<()> {
        let c = Channel::default();
        let packet = seal(&c.begin()?, b"private token".to_vec())?;
        assert!(!packet.to_string().contains("private token"));
        assert_eq!(c.open(&packet)?, b"private token");
        assert!(c.open(&packet).is_err());
        let mut bad = seal(&c.begin()?, vec![3, 4, 5])?;
        bad["sealed"] = json!(B64.encode([0; 23]));
        assert!(c.open(&bad).is_err());
        Ok(())
    }
}
