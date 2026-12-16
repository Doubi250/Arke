//! Display hints never authorize a download. Re-resolve the object, selected
//! revision and permissions through the owner's provider before saving.
use crate::{engine::Engine, model::*};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek},
    sync::atomic::{AtomicBool, Ordering},
};

fn length(row: &Value) -> Option<u64> {
    row["size"].as_str()?.parse().ok()
}
fn checksum(v: &Value, len: usize) -> Option<&str> {
    v.as_str()
        .filter(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
}
fn verdict(n: &Node, remote: &Remote, head: &str, row: &Value) -> &'static str {
    if n.virtual_doc() {
        return "export";
    }
    if !remote.capabilities.can_download {
        return "restricted";
    }
    if head.is_empty() || row["id"].as_str().is_none_or(str::is_empty) {
        return "unknown";
    }
    if row["id"] == head {
        return if n.state == "clean"
            && remote.matches_version(&n.version)
            && length(row) == Some(n.size)
            && remote.sha256_checksum.len() == 64
        {
            "current"
        } else {
            "sync"
        };
    }
    match row["keepForever"].as_bool() {
        Some(true)
            if length(row).is_some()
                && (checksum(&row["md5Checksum"], 32).is_some()
                    || checksum(&row["sha256Checksum"], 64).is_some()) =>
        {
            "kept"
        }
        Some(false) => "not_kept",
        _ => "unknown",
    }
}

fn verify<D: Digest>(out: &mut File, size: u64, expected: &str, cancel: &AtomicBool) -> Result<()> {
    ensure!(out.metadata()?.len() == size, "revision size mismatch");
    out.rewind()?;
    let mut h = D::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        let count = out.read(&mut buf)?;
        if count == 0 {
            break;
        }
        h.update(&buf[..count]);
    }
    let actual: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "revision checksum mismatch"
    );
    Ok(())
}
impl Engine {
    fn revision_target(&self, n: &Node) -> Result<(Remote, String)> {
        ensure!(
            self.online() && !n.dir && !n.deleted && !n.remote.is_empty(),
            "revision unavailable"
        );
        let current = self
            .drive
            .stat(&n.account, &n.remote)?
            .context("file no longer accessible")?;
        ensure!(
            !current.trashed && current.id == n.remote,
            "file no longer accessible"
        );
        let head = if self.config().demo {
            current.version.clone()
        } else {
            current.head_revision_id.clone()
        };
        Ok((current, head))
    }
    pub(crate) fn revision_list(&self, n: &Node) -> Result<Value> {
        let (current, head) = self.revision_target(n)?;
        let mut rows = self.drive.revisions(&n.account, &n.remote)?;
        for row in rows.as_array_mut().context("invalid revision list")? {
            let state = verdict(n, &current, &head, row);
            row["availability"] = json!(state);
            row["current"] = if head.is_empty() {
                Value::Null
            } else {
                json!(row["id"] == head)
            };
            row["canSave"] = json!(matches!(state, "current" | "kept"));
            row["object"] = json!(n.remote);
        }
        Ok(rows)
    }
    pub(crate) fn save_revision(
        &self,
        n: &Node,
        args: &Value,
        current: bool,
        out: &mut File,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let rev = args["revision"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("select a revision")?;
        ensure!(!n.virtual_doc(), "export Google documents instead");
        ensure!(
            args.get("object").is_none_or(|id| *id == n.remote),
            "selected file has changed"
        );
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        let (remote, head) = self.revision_target(n)?;
        ensure!(
            remote.capabilities.can_download,
            "denied: cannot download this file"
        );
        if current {
            ensure!(
                head == rev && n.state == "clean" && remote.matches_version(&n.version),
                "current revision changed, refresh the folder"
            );
            self.copy_content(n, out)?;
            verify::<Sha256>(out, n.size, &remote.sha256_checksum, cancel)?;
            let (after, latest) = self.revision_target(n)?;
            let local = self.get(&n.id)?;
            ensure!(
                after.capabilities.can_download
                    && latest == rev
                    && after.matches_version(&n.version)
                    && local.state == "clean"
                    && !local.deleted
                    && local.version == n.version
                    && local.generation == n.generation,
                "file changed during download"
            );
        } else {
            ensure!(head != rev, "use file.download for the current revision");
            let row = self.drive.revision_info(&n.account, &n.remote, rev)?;
            ensure!(
                row["id"] == rev && verdict(n, &remote, &head, &row) == "kept",
                "historical revision unavailable: only verified Keep Forever revisions can be saved"
            );
            self.drive.revision(&n.account, &n.remote, rev, out)?;
            let size = length(&row).unwrap();
            if let Some(md5) = checksum(&row["md5Checksum"], 32) {
                // Drive exposes only MD5 for historical blob revisions.
                verify::<md5::Md5>(out, size, md5, cancel)?;
            } else {
                verify::<Sha256>(out, size, row["sha256Checksum"].as_str().unwrap(), cancel)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lab_tests::{members, put},
        provider::Drive,
    };
    use std::{fs, io::Write};
    #[test]
    fn status_is_conservative_and_verified_bytes_are_required() -> Result<()> {
        let mut n = Node::new("/test", false);
        n.state = "clean".into();
        n.version = "33".into();
        let mut r = Remote {
            version: n.version.clone(),
            sha256_checksum: "a".repeat(64),
            ..Default::default()
        };
        r.capabilities.can_download = true;
        let mut row = json!({"id":"1","size":"0","md5Checksum":"d41d8cd98f00b204e9800998ecf8427e"});
        assert_eq!(verdict(&n, &r, "2", &row), "unknown");
        row["keepForever"] = json!(false);
        assert_eq!(verdict(&n, &r, "2", &row), "not_kept");
        row["keepForever"] = json!(true);
        assert_eq!(verdict(&n, &r, "2", &row), "kept");
        assert_eq!(verdict(&n, &r, "1", &row), "current");
        n.state = "dirty".into();
        assert_eq!(verdict(&n, &r, "1", &row), "sync");
        r.capabilities.can_download = false;
        assert_eq!(verdict(&n, &r, "2", &row), "restricted");
        n.mime = "application/vnd.google-apps.document".into();
        assert_eq!(verdict(&n, &r, "2", &row), "export");
        let mut tmp = tempfile::tempfile()?;
        let cancel = AtomicBool::new(false);
        let md5 = row["md5Checksum"].as_str().unwrap();
        verify::<md5::Md5>(&mut tmp, 0, md5, &cancel)?;
        tmp.write_all(b"wrong")?;
        assert!(verify::<md5::Md5>(&mut tmp, 5, md5, &cancel).is_err());
        Ok(())
    }
    #[test]
    fn broker_keeps_user_paths_local_and_cleans_up_on_disk_full() -> Result<()> {
        let (_root, _d, pool) = members(2)?;
        let n = put(&pool, "/broker.bin", b"original")?;
        let output = tempfile::tempdir()?;
        let target = output.path().join("verified.bin");
        let bridge = pool.home.join("bridge");
        fs::create_dir_all(&bridge)?;
        let args = json!({"id":n.id,"to":target,"revision":n.version,"object":n.remote});
        let cancel = AtomicBool::new(false);
        // A caller cannot instruct the service to write directly into a user folder.
        assert!(
            pool.bridge("file.download", &args, |_| unreachable!())
                .is_err()
        );
        assert!(!target.exists());
        for method in ["file.revision", "file.download"] {
            let result = crate::bridge::client(&pool.home, method, &args, |wire| {
                assert!(wire["to"].is_null());
                pool.bridge(method, wire, |params| {
                    let out = std::path::Path::new(params["to"].as_str().unwrap());
                    assert_eq!(out.parent(), Some(bridge.as_path()));
                    fs::write(out, b"partial")?;
                    // ERROR_DISK_FULL after a partial write to the service staging file.
                    Err(std::io::Error::from_raw_os_error(112).into())
                })
            });
            let err = result.unwrap_err().downcast::<std::io::Error>()?;
            assert_eq!(err.raw_os_error(), Some(112));
            assert_eq!(fs::read_dir(&bridge)?.count(), 0);
            assert_eq!(fs::read_dir(output.path())?.count(), 0);
        }
        crate::bridge::client(&pool.home, "file.download", &args, |wire| {
            pool.bridge("file.download", wire, |params| {
                pool.dispatch("file.download", params, &cancel)
            })
        })?;
        assert_eq!(fs::read(&target)?, b"original");
        assert_eq!(fs::read_dir(&bridge)?.count(), 0);
        Ok(())
    }

    #[test]
    fn legacy_request_current_selection_and_revocation_leave_no_partial_output() -> Result<()> {
        let (root, d, p) = members(2)?;
        let n = put(&p, "/blob", b"one")?;
        let dir = root.path().join("output");
        fs::create_dir(&dir)?;
        let target = dir.join("copy");
        let cancel = AtomicBool::new(false);
        let mut select = json!({"id":n.id,"to":target,"revision":n.version});
        assert_eq!(
            p.dispatch("file.revisions", &select, &cancel)?[0]["availability"],
            "current"
        );
        p.dispatch("file.download", &select, &cancel)?;
        assert_eq!(fs::read(&target)?, b"one");
        p.write(&n.id, 0, b"two", false, false)?;
        p.flush(&n.id)?;
        assert!(p.process(&n.id)?);
        assert!(p.dispatch("file.revision", &select, &cancel).is_err());
        assert_eq!(fs::read(&target)?, b"one");
        fs::remove_file(&target)?;
        assert!(p.dispatch("file.download", &select, &cancel).is_err());
        p.dispatch("file.revision", &select, &cancel)?;
        assert_eq!(fs::read(&target)?, b"one");
        fs::remove_file(&target)?;
        assert!(
            p.dispatch("file.revision", &select, &AtomicBool::new(true))
                .is_err()
        );
        select["object"] = json!("different");
        assert!(p.dispatch("file.revision", &select, &cancel).is_err());
        select["object"] = json!(n.remote);
        let mut revoked = d.stat("A", &n.remote)?.unwrap();
        revoked.capabilities.can_download = false;
        d.external("A", revoked)?;
        assert!(p.dispatch("file.revision", &select, &cancel).is_err());
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        Ok(())
    }
}
