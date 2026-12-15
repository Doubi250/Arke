//! One reader per Drive response. The cursor counts delivered bytes, never
//! HTTP frames. Only a verified continuation can join an existing prefix.
use super::*;
use bytes::Bytes;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct Stats {
    opens: AtomicU64,
    retries: AtomicU64,
    stalled: AtomicU64,
    bytes: AtomicU64,
    headers_ms: AtomicU64,
    identity_us: AtomicU64,
    identity_stalls: AtomicU64,
    identity_checks: AtomicU64,
    max_gap_ms: AtomicU64,
    first_byte_ms: AtomicU64,
    permit_us: AtomicU64,
    waiting_us: AtomicU64,
    downstream_us: AtomicU64,
    first_byte_us: AtomicU64,
    resumed_bytes: AtomicU64,
    last_gap_us: AtomicU64,
}
impl Stats {
    pub(super) fn permit(&self, started: Instant) {
        self.permit_us
            .fetch_add(started.elapsed().as_micros() as u64, Relaxed);
    }
    pub(super) fn snapshot(&self) -> Value {
        json!({"opens":self.opens.load(Relaxed),"retries":self.retries.load(Relaxed),
            "stalls":self.stalled.load(Relaxed),"bytes":self.bytes.load(Relaxed),
            "identity_us":self.identity_us.load(Relaxed),"identity_stalls":self.identity_stalls.load(Relaxed),
            "identity_checks":self.identity_checks.load(Relaxed),"headers_ms":self.headers_ms.load(Relaxed),"first_byte_ms":self.first_byte_ms.load(Relaxed),
            "max_gap_ms":self.max_gap_ms.load(Relaxed),"last_gap_us":self.last_gap_us.load(Relaxed),
            "permit_us":self.permit_us.load(Relaxed),"waiting_us":self.waiting_us.load(Relaxed),
            "downstream_us":self.downstream_us.load(Relaxed),"first_byte_us":self.first_byte_us.load(Relaxed),
            "resumed_bytes":self.resumed_bytes.load(Relaxed)})
    }
}

#[derive(Clone)]
pub(super) struct Settings {
    pub(super) metrics: Arc<Stats>,
    pub(super) idle: Duration,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            metrics: Arc::default(),
            idle: Duration::from_secs(30),
        }
    }
}

pub(super) struct Reader {
    client: reqwest::Client,
    verifier: reqwest::Client,
    auth: Arc<Auth>,
    alias: String,
    url: String,
    expected: Remote,
    settings: Settings,
    cancel: oneshot::Receiver<()>,
    response: Option<reqwest::Response>,
    pending: Bytes,
    offset: u64,
    retries: u8,
    start: Instant,
    delivered: Option<Instant>,
    longest_wait: u64,
}

impl Reader {
    pub(super) fn open(
        google: &Google,
        alias: &str,
        file: &Remote,
        verify: bool,
    ) -> Result<(Self, oneshot::Sender<()>)> {
        let (tx, cancel) = oneshot::channel();
        let mut reader = Self {
            client: google.payload.client.clone(),
            verifier: google.payload.verifier.clone(),
            auth: google.auth.clone(),
            alias: alias.into(),
            url: google.file(&file.id)?,
            expected: file.clone(),
            settings: google.reads.clone(),
            cancel,
            response: None,
            pending: Bytes::new(),
            offset: 0,
            retries: 0,
            start: Instant::now(),
            delivered: None,
            longest_wait: 0,
        };
        reader.settings.metrics.opens.fetch_add(1, Relaxed);
        reader.connect(verify)?;
        Ok((reader, tx))
    }

    fn retry(&mut self) -> Result<()> {
        ensure!(self.retries < 2, "retry: download recovery exhausted");
        ensure!(
            self.offset == 0
                || (!self.expected.head_revision_id.is_empty()
                    && self.expected.version_key().starts_with("revision:")),
            "cannot resume unverified media"
        );
        self.response = None;
        self.retries += 1;
        self.settings.metrics.retries.fetch_add(1, Relaxed);
        Ok(())
    }

    fn connect(&mut self, verify: bool) -> Result<()> {
        let rt = payload::runtime()?;
        loop {
            ensure!(
                matches!(
                    self.cancel.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ),
                "media cancelled"
            );
            let token = self.auth.token(&self.alias)?;
            let mut request = self
                .client
                .get(&self.url)
                .bearer_auth(&token)
                .query(&[("alt", "media")]);
            if self.offset > 0 {
                request = request.header(header::RANGE, format!("bytes={}-", self.offset));
            }
            let started = Instant::now();
            let headers = rt.block_on(async {
                tokio::select! {
                    _=&mut self.cancel=>bail!("media cancelled"),
                    v=tokio::time::timeout(self.settings.idle,request.send())=>Ok(v)
                }
            })?;
            let stats = &self.settings.metrics;
            stats
                .headers_ms
                .fetch_add(started.elapsed().as_millis() as u64, Relaxed);
            let response = match headers {
                Ok(Ok(res)) => res,
                Ok(Err(e)) if self.retries >= 2 => return Err(e.without_url().into()),
                other => {
                    if other.is_err() {
                        stats.stalled.fetch_add(1, Relaxed);
                    }
                    self.retry()?;
                    continue;
                }
            };
            let code = response.status();
            if !code.is_success() {
                if code == StatusCode::UNAUTHORIZED {
                    self.auth.invalidate(&self.alias);
                }
                let err = rt
                    .block_on(async {
                        tokio::time::timeout(self.settings.idle, response.json()).await
                    })
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                return Err(drive_error(code, err));
            }
            let size = self.expected.size();
            if self.offset == 0 {
                ensure!(code == StatusCode::OK, "unexpected initial media status");
            } else {
                let range = format!("bytes {}-{}/{size}", self.offset, size - 1);
                ensure!(
                    code == StatusCode::PARTIAL_CONTENT
                        && response
                            .headers()
                            .get(header::CONTENT_RANGE)
                            .is_some_and(|h| h == range.as_str()),
                    "invalid download continuation"
                );
            }
            ensure!(
                response
                    .content_length()
                    .is_none_or(|len| len == size - self.offset),
                "invalid full response size"
            );
            // Check after the server has selected this response and before
            // exposing any bytes. A resume cannot rely on just the file name.
            if verify || self.retries != 0 {
                let req = self
                    .verifier
                    .get(&self.url)
                    .bearer_auth(&token)
                    .query(&[("fields", FIELDS)]);
                let started = Instant::now();
                stats.identity_checks.fetch_add(1, Relaxed);
                let checked = rt.block_on(async {
                    let read = async {
                        let res = req.send().await.map_err(reqwest::Error::without_url)?;
                        let status = res.status();
                        if status == StatusCode::UNAUTHORIZED {
                            self.auth.invalidate(&self.alias);
                        }
                        if !status.is_success() {
                            return Err(drive_error(status, res.json().await.unwrap_or_default()));
                        }
                        Ok(res.json().await.map_err(reqwest::Error::without_url)?)
                    };
                    tokio::select! {
                        _=&mut self.cancel=>bail!("media cancelled"),
                        v=tokio::time::timeout(self.settings.idle,read)=>v.map_err(|_| {
                            stats.identity_stalls.fetch_add(1, Relaxed);
                            anyhow::anyhow!("retry: download identity check stalled")
                        })?
                    }
                });
                stats
                    .identity_us
                    .fetch_add(started.elapsed().as_micros() as u64, Relaxed);
                let current: Remote = checked?;
                ensure!(
                    !current.trashed
                        && current.id == self.expected.id
                        && current.size() == size
                        && current.version_key() == self.expected.version_key(),
                    "file changed before sequential read"
                );
            }
            self.response = Some(response);
            return Ok(());
        }
    }

    fn fill(&mut self) -> Result<()> {
        let rt = payload::runtime()?;
        while self.pending.is_empty() {
            let Some(res) = self.response.as_mut() else {
                return Ok(());
            };
            let started = Instant::now();
            if let Some(delivered) = self.delivered.take() {
                self.settings.metrics.downstream_us.fetch_add(
                    started.duration_since(delivered).as_micros() as u64,
                    Relaxed,
                );
            }
            // This clock runs only while actually awaiting network data, not
            // while WinFsp, disk I/O or the two-credit consumer is paused.
            let next = rt.block_on(async {
                tokio::select! {
                    _=&mut self.cancel=>bail!("media cancelled"),
                    result=tokio::time::timeout(self.settings.idle,res.chunk())=>Ok(result)
                }
            })?;
            let stats = &self.settings.metrics;
            let waited = started.elapsed().as_micros() as u64;
            self.longest_wait = self.longest_wait.max(waited);
            stats.waiting_us.fetch_add(waited, Relaxed);
            stats.max_gap_ms.fetch_max(waited / 1000, Relaxed);
            let left = self.expected.size() - self.offset;
            match next {
                Ok(Ok(Some(chunk))) => {
                    ensure!(chunk.len() as u64 <= left, "download exceeded file size");
                    if self.offset == 0 && !chunk.is_empty() {
                        let first = self.start.elapsed().as_micros() as u64;
                        stats.first_byte_us.fetch_add(first, Relaxed);
                        stats.first_byte_ms.fetch_add(first / 1000, Relaxed);
                    }
                    stats.bytes.fetch_add(chunk.len() as u64, Relaxed);
                    if self.retries != 0 {
                        stats.resumed_bytes.fetch_add(chunk.len() as u64, Relaxed);
                    }
                    self.delivered = Some(Instant::now());
                    self.pending = chunk;
                }
                Ok(Ok(None)) if left == 0 => {
                    stats.last_gap_us.store(self.longest_wait, Relaxed);
                    self.response = None;
                    return Ok(());
                }
                failure => {
                    if failure.is_err() {
                        stats.stalled.fetch_add(1, Relaxed);
                    }
                    ensure!(left != 0, "incomplete download response");
                    self.retry()?;
                    self.connect(true)?;
                }
            }
        }
        Ok(())
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.fill().map_err(io::Error::other)?;
        let count = self.pending.len().min(out.len());
        out[..count].copy_from_slice(&self.pending.split_to(count));
        self.offset += count as u64;
        Ok(count)
    }
}
