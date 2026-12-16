//! Bounded sequential reading from a single version-checked Drive response.
//! The caller still commits every 8 MiB block under its normal cache lock.
use crate::model::{BLOCK, Node, Remote};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

pub struct Media {
    remote: String,
    key: String,
    part: u64,
    supplied: Receiver<Result<Vec<u8>>>,
    request: Sender<()>,
    // Dropping the stream also interrupts a pending remote read.
    pub(crate) cancel: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Media {
    pub(crate) fn open(
        mut body: impl Read + Send + 'static,
        file: &Remote,
        permit: impl Send + 'static,
    ) -> Result<Self> {
        let mut left = file.size();
        let expected = file.sha256_checksum.clone();
        let (send, supplied) = mpsc::channel();
        let (request, demand) = mpsc::channel();
        // Each accepted block returns exactly one credit. A slow application
        // can leave at most two blocks here. A seek/close drops both channels.
        request.send(())?;
        request.send(())?;
        std::thread::Builder::new()
            .name("adp-media".into())
            .spawn(move || {
                let _permit = permit;
                let mut hash = Sha256::new();
                while left > 0 && demand.recv_timeout(Duration::from_secs(2)).is_ok() {
                    let part = (|| -> Result<Vec<u8>> {
                        let size = BLOCK.min(left);
                        let mut data = vec![0; size as usize];
                        body.read_exact(&mut data)?;
                        hash.update(&data);
                        left -= size;
                        if left == 0 {
                            ensure!(
                                body.read(&mut [0; 1])? == 0,
                                "Drive response exceeded the recorded size"
                            );
                            ensure!(
                                hash.finalize_reset()
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<String>()
                                    .eq_ignore_ascii_case(&expected),
                                "sequential Drive response did not match its digest"
                            );
                        }
                        Ok(data)
                    })();
                    let failed = part.is_err();
                    if send.send(part).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            remote: file.id.clone(),
            key: file.version_key(),
            part: 0,
            supplied,
            request,
            cancel: None,
        })
    }

    // A response is tied to one physical object and a verified metadata snapshot.
    // After a seek, remote update or idle timeout use the ordinary range reader.
    pub(crate) fn next(&mut self, node: &Node, part: u64) -> Result<Option<Vec<u8>>> {
        if self.remote != node.remote || self.key != node.version || self.part != part {
            return Ok(None);
        }
        let Ok(packet) = self.supplied.recv() else {
            return Ok(None);
        };
        let data = packet?;
        self.part += 1;
        let _ = self.request.send(());
        Ok(Some(data))
    }
}
