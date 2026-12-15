//! Resumable data requests. The HTTP stack polls bounded frames as socket /
//! HTTP2 capacity becomes available. This is an idle clock, not a commit
//! cursor. Only a Drive response can advance the persisted offset.
use super::*;
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use std::{
    convert::Infallible,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
    },
    task::{Context as TaskContext, Poll},
};
use tokio::{runtime::Runtime, sync::watch, time::timeout};

pub(super) fn runtime() -> Result<&'static Runtime> {
    static IO: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    IO.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("adp-payload")
            .enable_all()
            .build()
    })
    .as_ref()
    .map_err(|e| anyhow::anyhow!("data runtime: {e}"))
}

#[derive(Default)]
pub(super) struct UploadMeter {
    pub(super) bytes: AtomicU64,
    pub(super) first_ms: AtomicI64,
}

pub(super) struct Transport {
    pub(super) meter: Arc<UploadMeter>,
    pub(super) client: reqwest::Client,
    pub(super) verifier: reqwest::Client,
    pub(super) connections: super::connect::Connections,
    pub(super) verifier_connections: super::connect::Connections,
    pub(super) send_idle: Duration,
    pub(super) response_idle: Duration,
}
pub(super) enum Receipt {
    Continue(u64),
    Expired,
    Complete(Box<Remote>),
}
struct Frames {
    upload: Arc<UploadMeter>,
    first: bool,
    remaining: Bytes,
    demand: watch::Sender<usize>,
    meter: Box<dyn Fn(u64) + Send + Sync>,
}
impl Body for Frames {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.remaining.is_empty() {
            return Poll::Ready(None);
        }
        let size = self.remaining.len().min(64 * 1024);
        let frame = self.remaining.split_to(size);
        if self.first {
            self.upload.first_ms.store(now(), Relaxed);
            self.first = false;
        }
        self.upload.bytes.fetch_add(size as u64, Relaxed);
        (self.meter)(size as u64);
        self.demand.send_replace(self.remaining.len());
        Poll::Ready(Some(Ok(Frame::data(frame))))
    }
    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining.len() as u64)
    }
    fn is_end_stream(&self) -> bool {
        self.remaining.is_empty()
    }
}

impl Transport {
    pub(super) fn new() -> Result<Self> {
        let connections = super::connect::Connections::default();
        let verifier_connections = super::connect::Connections::default();
        let build = |counter: super::connect::Connections| {
            let builder = reqwest::Client::builder()
                .connector_layer(counter)
                .user_agent("ArkeDrivePool/0.1")
                .connect_timeout(Duration::from_secs(12))
                .http2_initial_stream_window_size(BLOCK as u32)
                .http2_initial_connection_window_size(4 * BLOCK as u32)
                .redirect(reqwest::redirect::Policy::none());
            #[cfg(test)]
            let builder = builder.no_proxy();
            builder.build()
        };
        Ok(Self {
            meter: Arc::default(),
            client: build(connections.clone())?,
            // Do not let queued HTTP/2 DATA block a revision check that must
            // finish before we can drain the media stream.
            verifier: build(verifier_connections.clone())?,
            connections,
            verifier_connections,
            send_idle: Duration::from_secs(45),
            response_idle: Duration::from_secs(90),
        })
    }

    pub(super) fn upload(
        &self,
        url: Url,
        token: &str,
        sent: u64,
        size: u64,
        bytes: Vec<u8>,
    ) -> Result<Receipt> {
        let count = bytes.len() as u64;
        let (tx, mut rx) = watch::channel(bytes.len());
        let body = Frames {
            first: sent == 0,
            upload: self.meter.clone(),
            remaining: bytes.into(),
            demand: tx,
            meter: Box::new(crate::traffic::meter(true)),
        };
        let mut request = self
            .client
            .put(url)
            .bearer_auth(token)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, count);
        if count != 0 {
            request = request.header(
                header::CONTENT_RANGE,
                format!("bytes {sent}-{}/{size}", sent + count - 1),
            );
        }
        runtime()?.block_on(async {
            let send = request.body(reqwest::Body::wrap(body)).send();
            tokio::pin!(send);
            let mut response = loop {
                let sending = *rx.borrow_and_update() != 0;
                let idle = if sending {
                    self.send_idle
                } else {
                    self.response_idle
                };
                tokio::select! {
                    result = &mut send => break result.map_err(reqwest::Error::without_url)?,
                    Ok(()) = rx.changed() => {},
                    _ = tokio::time::sleep(idle) => {
                        let phase = if sending {"send"} else {"response"};
                        bail!("retry: upload {phase} stalled for {} ms",idle.as_millis());
                    }
                }
            };
            let status = response.status();
            match status.as_u16() {
                308 => return Ok(Receipt::Continue(received(response.headers())?)),
                404 | 410 => return Ok(Receipt::Expired),
                _ => {}
            }
            let mut data = Vec::new();
            while let Some(chunk) = timeout(self.response_idle, response.chunk())
                .await
                .context("retry: upload response stalled")?
                .map_err(reqwest::Error::without_url)?
            {
                ensure!(
                    data.len() + chunk.len() <= MIB as usize,
                    "oversized upload receipt"
                );
                data.extend_from_slice(&chunk);
            }
            if !status.is_success() {
                return Err(drive_error(
                    status,
                    serde_json::from_slice(&data).unwrap_or_default(),
                ));
            }
            Ok(Receipt::Complete(serde_json::from_slice(&data)?))
        })
    }
}
