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
