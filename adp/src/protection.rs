//! Internal extension point only. Document-provider integration is not
//! advertised by this release and is independent of encrypted backups.
use anyhow::{Result, bail, ensure};
use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
struct Capabilities {
    inspect: bool,
    prepare_upload: bool,
    managed_access: bool,
}
#[derive(Debug, PartialEq, Eq)]
enum Status {
    Unknown,
    VerifiedPlain,
    VerifiedCiphertext,
}
#[derive(Debug, PartialEq, Eq)]
struct FileVersion<'a> {
    id: &'a str,
    generation: u64,
    bytes: u64,
    digest: &'a str,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Ordinary,
    Protected,
}
struct Prepared<'a> {
    source: &'a FileVersion<'a>,
    version: &'a FileVersion<'a>,
    status: Status,
}
trait Provider {
    fn capabilities(&self) -> Capabilities;
    fn inspect(&self, version: &FileVersion) -> Result<Status>;
    fn prepare_upload<'a>(
        &'a self,
        file: &'a FileVersion<'a>,
        policy: Policy,
    ) -> Result<Prepared<'a>>;
    fn access_status(&self, application: &str, version: &FileVersion) -> Result<Option<bool>>;
}
struct Unavailable;
impl Provider for Unavailable {
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn inspect(&self, _: &FileVersion) -> Result<Status> {
        Ok(Status::Unknown)
    }
    fn prepare_upload<'a>(
        &'a self,
        file: &'a FileVersion<'a>,
        policy: Policy,
    ) -> Result<Prepared<'a>> {
        if policy == Policy::Protected {
            bail!("document protection unavailable")
        }
        Ok(Prepared {
            source: file,
            version: file,
            status: Status::Unknown,
        })
    }
    fn access_status(&self, _: &str, _: &FileVersion) -> Result<Option<bool>> {
        Ok(None)
    }
}
impl<'a> Prepared<'a> {
    fn verified(self, source: &FileVersion, policy: Policy) -> Result<&'a FileVersion<'a>> {
        ensure!(self.source == source, "stale source version");
        ensure!(
            policy == Policy::Ordinary || self.status == Status::VerifiedCiphertext,
            "protection unverified"
        );
        Ok(self.version)
    }
}
pub(super) fn check_request(args: &Value) -> Result<()> {
    if let Some(policy) = args.get("protection") {
        ensure!(
            policy == "ordinary"
                || policy == "protected" && Unavailable.capabilities().prepare_upload,
            "document protection unavailable"
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    struct Example<'a>(FileVersion<'a>);
    impl Provider for Example<'_> {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                inspect: true,
                prepare_upload: true,
                managed_access: false,
            }
        }
        fn inspect(&self, v: &FileVersion) -> Result<Status> {
            Ok(if v == &self.0 {
                Status::VerifiedCiphertext
            } else {
                Status::VerifiedPlain
            })
        }
        fn prepare_upload<'a>(
            &'a self,
            file: &'a FileVersion<'a>,
            _: Policy,
        ) -> Result<Prepared<'a>> {
            Ok(Prepared {
                source: file,
                version: &self.0,
                status: self.inspect(&self.0)?,
            })
        }
        fn access_status(&self, _: &str, _: &FileVersion) -> Result<Option<bool>> {
            Ok(None)
        }
    }

    /// Use the actual service broker and queue with a test-only producer. The
    /// bytes in this test are synthetic and have no vendor-specific format.
    #[test]
    fn import_allocation_and_verified_retry() -> Result<()> {
        use crate::{
            bridge,
            engine::Engine,
            provider::{Drive, hash_file},
        };
        use fs2::FileExt;
        use std::{fs, path::Path, sync::atomic::AtomicBool};
        let (home, drive, initial) = crate::lab_tests::lab(2)?;
        let other = match std::env::var_os("ADP_TEST_IMPORT_CACHE") {
            Some(path) => tempfile::tempdir_in(path)?,
            None => tempfile::tempdir()?,
        };
        let mut cfg = (*initial.config()).clone();
        cfg.cache = other.path().to_owned();
        drop(initial);
        let mut p = Engine::open(home.path(), cfg, drive.clone())?;
        let data = home.path().join("local.bin");
        let protected = home.path().join("example.dat");
        let original = vec![0x63u8; (2 * crate::model::MIB) as usize + 3];
        fs::write(&data, &original)?;
        let source_hash = hash_file(&data)?;
        let before = FileVersion {
            id: "file",
            generation: 1,
            bytes: original.len() as u64,
            digest: &source_hash,
        };
        let allocated =
            |path: &Path| -> Result<u64> { Ok(fs::File::open(path)?.allocated_size()?) };
        let direct = p.import(&data, "/regular")?;
        assert!(!p.dirty(&direct.id).exists());
        assert!(p.process(&direct.id)?);
        assert_eq!(hash_file(&data)?, source_hash);
        let first = p.get(&direct.id)?;
        assert_eq!(
            drive
                .stat(&first.account, &first.remote)?
                .unwrap()
                .sha256_checksum,
            source_hash
        );
        assert_eq!(p.metrics.snapshot()["snapshot_copy"]["bytes"], 0);
        let source_bytes = allocated(&data)?;
        // A provider may add metadata or padding. Neither the old size nor
        // the plaintext digest can be used for placement or confirmation.
        let transformed = vec![0xc7u8; original.len() + 8192];
        fs::write(&protected, &transformed)?;
        let prepared_hash = hash_file(&protected)?;
        let example = Example(FileVersion {
            id: "opaque",
            generation: 1,
            bytes: transformed.len() as u64,
            digest: &prepared_hash,
        });
        let sealed = example
            .prepare_upload(&before, Policy::Protected)?
            .verified(&before, Policy::Protected)?;
        let cancel = AtomicBool::new(false);
        p.service = true;
        let args = json!({"path":"/prepared","source":protected});
        assert!(p.dispatch("file.import", &args, &cancel).is_err());
        let mut bridge_bytes = 0;
        let mut cache_bytes = 0;
        let reply = bridge::client(home.path(), "file.import", &args, |token| {
            assert!(token["source"].is_null());
            let input = home
                .path()
                .join("bridge")
                .join(token["bridge"].as_str().unwrap());
            bridge_bytes = allocated(&input)?;
            let item = p.dispatch("file.import", token, &cancel)?;
            let dirty = p.dirty(item["id"].as_str().unwrap());
            cache_bytes = allocated(&dirty)?;
            assert_eq!(hash_file(&dirty)?, sealed.digest);
            assert_eq!(hash_file(&input)?, sealed.digest);
            Ok(item)
        })?;
        assert_eq!(fs::read_dir(home.path().join("bridge"))?.count(), 0);
        assert!(cache_bytes >= sealed.bytes && bridge_bytes >= sealed.bytes);
        let id = reply["id"].as_str().unwrap();
        for alias in ["A", "B"] {
            drive.fault(alias, "after-commit")?;
        }
        assert!(p.process(id).is_err());
        // A new generation is saved by the owner between upload and retry.
        fs::write(&data, b"new unprotected version")?;
        let mut saved = Vec::new();
        for alias in ["A", "B"] {
            saved.extend(
                drive
                    .files(alias, "", "trashed=false")?
                    .rows
                    .into_iter()
                    .filter(|o| o.property("node") == id),
            );
        }
        assert_eq!(saved.len(), 1);
        assert_eq!(p.get(id)?.state, "retry");
        p.retry(id)?;
        assert!(p.process(id)?);
        let node = p.get(id)?;
        let remote = drive.stat(&node.account, &node.remote)?.unwrap();
        assert_eq!(remote.id, saved[0].id);
        assert_eq!(remote.version, saved[0].version);
        assert_eq!(remote.size(), sealed.bytes);
        assert_eq!(remote.sha256_checksum, sealed.digest);
        assert_eq!(fs::read(&data)?, b"new unprotected version");
        assert_eq!(hash_file(&protected)?, prepared_hash);
        assert_eq!(p.summary()?["pending"], 0);
        assert_eq!(p.metrics.snapshot()["snapshot_copy"]["bytes"], 0);
        let volume = |p: &Path| {
            p.components()
                .next()
                .unwrap()
                .as_os_str()
                .to_string_lossy()
                .into_owned()
        };
        println!(
            "import: {}",
            json!({"source_volume":volume(home.path()),"existing":source_bytes,
            "standalone_extra_staging":0,"delivered":sealed.bytes,"bridge":bridge_bytes,
            "cache_volume":volume(other.path()),"staging":cache_bytes,"body_peak":cache_bytes+bridge_bytes,
            "digest":remote.sha256_checksum,"retry_same_content":true})
        );
        Ok(())
    }
    #[test]
    fn provider_off_by_default_no_vendor_calls_or_stale_results() -> Result<()> {
        let before = FileVersion {
            id: "item",
            generation: 1,
            bytes: 4,
            digest: "abcd",
        };
        let after = FileVersion {
            generation: 2,
            ..before
        };
        let provider = Unavailable;
        assert_eq!(provider.capabilities(), Capabilities::default());
        assert_eq!(provider.inspect(&before)?, Status::Unknown);
        assert_eq!(provider.access_status("app", &before)?, None);
        let normal = provider
            .prepare_upload(&before, Policy::Ordinary)?
            .verified(&before, Policy::Ordinary)?;
        assert_eq!(normal, &before);
        assert!(provider.prepare_upload(&before, Policy::Protected).is_err());
        let example = Example(FileVersion {
            id: "sealed",
            generation: 1,
            bytes: 17,
            digest: "different",
        });
        let prepared = example
            .prepare_upload(&before, Policy::Protected)?
            .verified(&before, Policy::Protected)?;
        assert_eq!(prepared.bytes, 17);
        assert_ne!(prepared.digest, before.digest);
        assert!(
            example
                .prepare_upload(&before, Policy::Protected)?
                .verified(&after, Policy::Protected)
                .is_err()
        );
        let (_, _, pool) = crate::lab_tests::lab(2)?;
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(
            pool.dispatch("binding.put", &json!({"protection":"protected"}), &stop)
                .unwrap_err()
                .to_string()
                .contains("protection unavailable")
        );
        let status = pool.summary()?;
        assert!(status["capabilities"].get("protection").is_none());
        assert_eq!(status["pending"], 0);
        Ok(())
    }
}
