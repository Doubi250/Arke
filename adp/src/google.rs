//! Google Drive API v3 adapter. Never log Authorization headers or resumable session URLs.
use crate::{auth::Auth, model::*, provider::*};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Method, StatusCode,
    blocking::{Client, RequestBuilder, Response},
    header,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};
use url::Url;
mod connect;
mod download;
mod payload;
mod shortcuts;

const API: &str = "https://www.googleapis.com/drive/v3";
const MEDIA: &str = "https://www.googleapis.com/upload/drive/v3";
const FIELDS: &str = "id,name,mimeType,size,version,headRevisionId,modifiedTime,createdTime,parents,appProperties,trashed,starred,isAppAuthorized,ownedByMe,webViewLink,sha256Checksum,capabilities(canEdit,canModifyContent,canTrash,canDownload,canAddChildren,canRename,canCopy,canMoveItemWithinDrive)";

pub struct Google {
    pub auth: std::sync::Arc<Auth>,
    reads: download::Settings,
    http: Client,
    payload: payload::Transport,
    api: String,
    media: String,
    metadata: crate::limits::Gate<4>,
    downloads: std::sync::Arc<crate::limits::Gate<4>>,
    uploads: crate::limits::Uploads,
    thumbnails: crate::limits::Gate<4>,
}
fn string(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().into()
}
fn id(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "invalid Drive identifier"
    );
    Ok(s)
}
fn allowed(url: &str, media: bool) -> Result<Url> {
    let u = Url::parse(url)?;
    ensure!(
        u.username().is_empty() && u.password().is_none() && u.port().is_none(),
        "unexpected service authority"
    );
    let domain = u.domain().context("invalid service URL")?;
    ensure!(
        u.scheme() == "https"
            && (domain.ends_with(".googleapis.com")
                || !media && domain.ends_with(".googleusercontent.com")),
        "unexpected service URL"
    );
    Ok(u)
}
fn checked(res: Response) -> Result<Response> {
    if res.status().is_success() {
        return Ok(res);
    }
    let status = res.status();
    let error = res.json::<Value>().unwrap_or_default();
    Err(drive_error(status, error))
}
fn drive_error(status: StatusCode, error: Value) -> anyhow::Error {
    let reason = error["error"]["errors"][0]["reason"]
        .as_str()
        .or_else(|| error["error"]["status"].as_str())
        .unwrap_or("unavailable");
    let kind = match (status.as_u16(), reason) {
        (401, _) => "auth",
        (403, "storageQuotaExceeded") => "full",
        (429, _) | (403, "rateLimitExceeded" | "userRateLimitExceeded") => "limited",
        (403, _) => "denied",
        (409 | 412, _) => "conflict",
        (400, _) => "invalid",
        (404, _) => "missing",
        _ => "remote",
    };
    anyhow::anyhow!("{kind}: Google Drive {} ({reason})", status.as_u16())
}
fn rows(v: &mut Value, field: &str) -> Result<Vec<Remote>> {
    Ok(serde_json::from_value(
        v.get_mut(field)
            .map(Value::take)
            .unwrap_or_else(|| json!([])),
    )?)
}
/// Target ten seconds per request to amortize round trips on high-latency
/// links while keeping resumable checkpoints. Drive accepts a partial prefix and
/// reports the next byte in its Range header. Keep the server's offset.
fn next_chunk(bytes: u64, elapsed: Duration) -> u64 {
    const UNIT: u64 = 256 * 1024;
    let per_window = bytes.saturating_mul(10_000) / (elapsed.as_millis() as u64).max(1);
    per_window.clamp(2 * MIB, 64 * MIB) / UNIT * UNIT
}
fn received(headers: &header::HeaderMap) -> Result<u64> {
    match headers.get(header::RANGE) {
        Some(h) => Ok(h
            .to_str()?
            .strip_prefix("bytes=0-")
            .context("invalid resumable offset")?
            .parse::<u64>()?
            .checked_add(1)
            .context("invalid resumable offset")?),
        None => Ok(0),
    }
}

impl Google {
    pub fn new(home: &Path) -> Result<Self> {
        let http = Client::builder()
            .user_agent("ArkeDrivePool/0.1")
            // A fresh TLS connection over a high RTT proxy can exhaust a
            // small HTTP/2 flow-control window before one range has arrived.
            .http2_initial_stream_window_size(BLOCK as u32)
            .http2_initial_connection_window_size(4 * BLOCK as u32)
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            auth: Auth::new(home, http.clone()).into(),
            reads: Default::default(),
            payload: payload::Transport::new()?,
            http,
            api: API.into(),
            media: MEDIA.into(),
            metadata: Default::default(),
            downloads: Default::default(),
            uploads: Default::default(),
            thumbnails: Default::default(),
        })
    }
    fn send(&self, a: &str, req: RequestBuilder) -> Result<Response> {
        let token = self.auth.token(a)?;
        let res = req
            .bearer_auth(token)
            .send()
            .map_err(reqwest::Error::without_url)?;
        if res.status() == StatusCode::UNAUTHORIZED {
            self.auth.invalidate(a);
        }
        Ok(res)
    }
    fn json(&self, a: &str, req: RequestBuilder) -> Result<Value> {
        let _permit = self.metadata.enter();
        Ok(checked(self.send(a, req)?)?
            .json()
            .map_err(reqwest::Error::without_url)?)
    }
    fn file(&self, remote: &str) -> Result<String> {
        Ok(format!("{}/files/{}", self.api, id(remote)?))
    }
    fn meta(&self, t: &Target, previous: Option<&Remote>) -> Result<(RequestBuilder, Value)> {
        let mut value = json!({"name": t.name,"appProperties": fields(t)});
        let req = if let Some(o) = previous {
            t.check(o)?;
            let mut r = self.http.patch(self.file(&t.id)?);
            if o.name != t.name {
                ensure!(o.capabilities.can_rename, "denied: cannot rename file")
            }
            if o.parent() != t.parent {
                ensure!(
                    o.capabilities.can_move_item_within_drive,
                    "denied: cannot move to target parent"
                );
                r = r.query(&[
                    ("addParents", t.parent.as_str()),
                    ("removeParents", o.parent()),
                ]);
            }
            r
        } else {
            value["id"] = json!(t.id);
            value["parents"] = json!([t.parent]);
            if t.directory {
                value["mimeType"] = json!(FOLDER);
            }
            self.http.post(format!("{}/files", self.api))
        };
        Ok((req.query(&[("fields", FIELDS)]), value))
    }
    fn session_url(&self, url: &str) -> Result<Url> {
        #[cfg(test)]
        if self.media.starts_with("http://127.0.0.1:")
            && Url::parse(&self.media)?.origin() == Url::parse(url)?.origin()
        {
            return Ok(Url::parse(url)?);
        }
        allowed(url, true)
    }
    fn resume(
        &self,
        a: &str,
        session: &str,
        source: &Path,
        mut sent: u64,
        probe: bool,
        progress: &Progress,
    ) -> Result<Remote> {
        let u = self.session_url(session)?;
        let mut f = File::open(source)?;
        let size = f.metadata()?.len();
        if probe {
            let res = self.send(
                a,
                self.http
                    .put(u.clone())
                    .header(header::CONTENT_LENGTH, 0)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}")),
            )?;
            match res.status().as_u16() {
                308 => sent = received(res.headers())?,
                404 | 410 => {
                    progress("", 0)?;
                    bail!("retry: session expired")
                }
                _ => return Ok(checked(res)?.json().map_err(reqwest::Error::without_url)?),
            }
        }
        let mut chunk = BLOCK;
        loop {
            ensure!(sent <= size, "invalid upload resume offset");
            f.seek(SeekFrom::Start(sent))?;
            let rate = crate::traffic::limit(true);
            const UNIT: u64 = 256 * 1024;
            let cap = if rate == 0 {
                chunk
            } else {
                chunk.min((rate / UNIT).max(1) * UNIT)
            };
            let count = (size - sent).min(cap);
            crate::traffic::charge(true, count)?;
            let mut data = vec![0; count as usize];
            f.read_exact(&mut data)?;
            // Resolve credentials and acquire bandwidth before starting the
            // transport idle clock. An HTTP permit never covers a limiter wait.
            let token = self.auth.token(a)?;
            let (receipt, elapsed) = self.uploads.run(a, || -> Result<_> {
                crate::traffic::checkpoint()?;
                let start = std::time::Instant::now();
                let result = self.payload.upload(u.clone(), &token, sent, size, data);
                if let Err(error) = &result
                    && error.to_string().starts_with("auth:")
                {
                    self.auth.invalidate(a);
                }
                Ok((result?, start.elapsed()))
            })?;
            match receipt {
                payload::Receipt::Continue(next) => {
                    ensure!(next > sent && next <= size, "retry: no upload progress");
                    ensure!(next <= sent + count, "invalid upload receipt");
                    chunk = next_chunk(next - sent, elapsed);
                    sent = next;
                    progress(session, sent)?;
                }
                payload::Receipt::Expired => {
                    progress("", 0)?;
                    bail!("retry: session no longer available")
                }
                payload::Receipt::Complete(remote) => return Ok(*remote),
            }
        }
    }
}
impl Drive for Google {
    fn personal_root(&self, alias: &str) -> Result<String> {
        let o = self
            .stat(alias, "root")?
            .context("personal Drive unavailable")?;
        ensure!(o.dir() && !o.trashed, "invalid Drive root");
        Ok(o.id)
    }
    fn auth(&self) -> Option<&Auth> {
        Some(&self.auth)
    }
    fn full_scope(&self, alias: &str) -> Result<bool> {
        self.auth.full_scope(alias)
    }
    fn verify_member(&self, alias: &str, subject: &str) -> Result<String> {
        self.auth.verify_member(alias, subject)
    }
    fn quota(&self, a: &str) -> Result<Quota> {
        let v = self.json(
            a,
            self.http.get(format!("{}/about", self.api)).query(&[(
                "fields",
                "storageQuota(limit,usage,usageInDrive,usageInDriveTrash)",
            )]),
        )?;
        let q = &v["storageQuota"];
        Ok(Quota {
            capacity: string(q, "limit")
                .parse()
                .context("no individual account limit")?,
            used: string(q, "usage").parse()?,
            drive: string(q, "usageInDrive").parse().ok(),
            trash: string(q, "usageInDriveTrash").parse().ok(),
        })
    }
    fn generate(&self, a: &str) -> Result<String> {
        let v = self.json(
            a,
            self.http.get(format!(
                "{}/files/generateIds?count=1&space=drive",
                self.api
            )),
        )?;
        Ok(id(v["ids"][0].as_str().context("no generated ID")?)?.into())
    }
    fn shortcut_id(&self, alias: &str) -> Result<String> {
        self.reserve_shortcut(alias)
    }
    fn shortcut_info(&self, alias: &str, remote: &str, key: &str) -> Result<Option<LinkInfo>> {
        self.lookup_shortcut(alias, remote, key)
    }
    fn create_shortcut(&self, dest: &Target, original: &str) -> Result<()> {
        self.post_shortcut(dest, original)
    }
    fn permission_digest(&self, alias: &str, remote: &str) -> Result<String> {
        self.sample_permissions(alias, remote)
    }
    fn start(&self, a: &str) -> Result<String> {
        let v = self.json(
            a,
            self.http
                .get(format!("{}/changes/startPageToken", self.api)),
        )?;
        Ok(v["startPageToken"]
            .as_str()
            .context("missing change cursor")?
            .into())
    }
    fn files(&self, a: &str, page: &str, q: &str) -> Result<Page<Remote>> {
        let fields = format!("files({FIELDS}),nextPageToken,incompleteSearch");
        let mut req = self.http.get(format!("{}/files", self.api)).query(&[
            ("corpora", "user"),
            ("spaces", "drive"),
            ("pageSize", "1000"),
            ("fields", &fields),
        ]);
        if !page.is_empty() {
            req = req.query(&[("pageToken", page)]);
        }
        if !q.is_empty() {
            req = req.query(&[("q", q)]);
        }
        let mut v = self.json(a, req)?;
        ensure!(
            v["incompleteSearch"] != true,
            "incomplete listing; previous index retained"
        );
        Ok(Page {
            rows: rows(&mut v, "files")?,
            next: string(&v, "nextPageToken"),
            cursor: String::new(),
        })
    }
    fn changes(&self, a: &str, cursor: &str) -> Result<Page<Change>> {
        let fields =
            format!("nextPageToken,newStartPageToken,changes(removed,fileId,file({FIELDS}))");
        let req = self.http.get(format!("{}/changes", self.api)).query(&[
            ("spaces", "drive"),
            ("pageSize", "1000"),
            ("includeRemoved", "true"),
            ("fields", &fields),
            ("pageToken", cursor),
        ]);
        let mut v = self.json(a, req)?;
        let mut items = vec![];
        for entry in v["changes"].as_array_mut().into_iter().flatten() {
            items.push(Change {
                id: string(entry, "fileId"),
                file: if entry["removed"] == true {
                    None
                } else {
                    Some(serde_json::from_value(entry["file"].take())?)
                },
            });
        }
        let end = string(&v, "newStartPageToken");
        let next = string(&v, "nextPageToken");
        ensure!(
            !end.is_empty() || !next.is_empty(),
            "missing Drive change cursor"
        );
        Ok(Page {
            rows: items,
            next,
            cursor: end,
        })
    }
    fn stat(&self, a: &str, remote: &str) -> Result<Option<Remote>> {
        let _permit = self.metadata.enter();
        let res = self.send(
            a,
            self.http
                .get(self.file(remote)?)
                .query(&[("fields", FIELDS)]),
        )?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(checked(res)?.json()?))
    }
    fn range(&self, a: &str, remote: &str, offset: u64, size: u64) -> Result<Vec<u8>> {
        ensure!(size > 0 && size <= BLOCK, "invalid range");
        crate::traffic::ranges(offset, size, |offset, size| {
            let _permit = self.downloads.enter();
            let res = checked(
                self.send(
                    a,
                    self.http
                        .get(self.file(remote)?)
                        .query(&[("alt", "media")])
                        .header(
                            header::RANGE,
                            format!("bytes={offset}-{}", offset + size - 1),
                        ),
                )?,
            )?;
            ensure!(
                res.status() == StatusCode::PARTIAL_CONTENT
                    || offset == 0 && res.content_length() == Some(size),
                "server ignored Range"
            );
            if res.status() == StatusCode::PARTIAL_CONTENT {
                ensure!(
                    res.headers()
                        .get(header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(
                            |v| v.starts_with(&format!("bytes {offset}-{}/", offset + size - 1))
                        ),
                    "range not aligned"
                );
            }
            let mut out = Vec::with_capacity(size as usize + 1);
            crate::traffic::measured(res, false)
                .take(size + 1)
                .read_to_end(&mut out)?;
            ensure!(out.len() as u64 == size, "invalid download size");
            Ok(out)
        })
    }
    fn sequential(&self, a: &str, object: &Remote) -> Result<Option<crate::media::Media>> {
        let waiting = std::time::Instant::now();
        let Some(permit) = self.downloads.stream() else {
            return Ok(None);
        };
        self.reads.metrics.permit(waiting);
        let (body, cancel) = download::Reader::open(self, a, object, true)?;
        let mut stream =
            crate::media::Media::open(crate::traffic::measured(body, false), object, permit)?;
        stream.cancel = Some(cancel);
        Ok(Some(stream))
    }
    fn download_full(&self, a: &str, object: &Remote, out: &mut File) -> Result<()> {
        let waiting = std::time::Instant::now();
        let _permit = self.downloads.enter();
        self.reads.metrics.permit(waiting);
        let (body, _cancel) = download::Reader::open(self, a, object, false)?;
        let bytes = std::io::copy(
            &mut std::io::BufReader::with_capacity(
                1024 * 1024,
                crate::traffic::measured(body, false).take(object.size() + 1),
            ),
            out,
        )?;
        ensure!(bytes == object.size(), "incomplete direct download");
        Ok(())
    }
    fn download_metrics(&self) -> Option<Value> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut media = self.reads.metrics.snapshot();
        let connections = &self.payload.connections.0;
        let verifier = &self.payload.verifier_connections.0;
        let checks = verifier.attempts.load(Relaxed);
        media["identity_connections"] = json!(checks);
        media["connections"] = json!(connections.attempts.load(Relaxed) + checks);
        media["connect_us"] =
            json!(connections.micros.load(Relaxed) + verifier.micros.load(Relaxed));
        media["upload_body"] = json!(self.payload.meter.bytes.load(Relaxed));
        media["upload_first_ms"] = json!(self.payload.meter.first_ms.load(Relaxed));
        Some(media)
    }
    fn put(
        &self,
        t: &Target,
        body: Option<&Path>,
        session: &str,
        progress: &Progress,
    ) -> Result<Remote> {
        let a = &t.alias;
        let previous = if t.existing {
            Some(
                self.stat(a, &t.id)?
                    .context("conflict: source was removed")?,
            )
        } else {
            None
        };
        let (req, json) = self.meta(t, previous.as_ref())?;
        let Some(path) = body else {
            return Ok(serde_json::from_value(self.json(a, req.json(&json))?)?);
        };
        if !session.is_empty() {
            return self.resume(a, session, path, 0, true, progress);
        }
        let original = req.build()?;
        let url = if t.existing {
            format!("{}/files/{}", self.media, id(&t.id)?)
        } else {
            format!("{}/files", self.media)
        };
        let mut endpoint = Url::parse(&url)?;
        endpoint.set_query(original.url().query());
        let res = checked(
            self.send(
                a,
                self.http
                    .request(
                        if t.existing {
                            Method::PATCH
                        } else {
                            Method::POST
                        },
                        endpoint,
                    )
                    .query(&[("uploadType", "resumable")])
                    .header("X-Upload-Content-Type", "application/octet-stream")
                    .header("X-Upload-Content-Length", path.metadata()?.len())
                    .json(&json),
            )?,
        )?;
        let session = res
            .headers()
            .get(header::LOCATION)
            .context("missing resumable Location")?
            .to_str()?;
        self.session_url(session)?;
        progress(session, 0)?;
        self.resume(a, session, path, 0, false, progress)
    }
    fn trash(&self, a: &str, remote: &str, trash: bool) -> Result<Remote> {
        let r = self
            .http
            .patch(self.file(remote)?)
            .query(&[("fields", FIELDS)])
            .json(&json!({"trashed":trash}));
        Ok(serde_json::from_value(self.json(a, r)?)?)
    }
    fn thumbnail(&self, a: &str, remote: &str) -> Result<Vec<u8>> {
        let _permit = self.thumbnails.enter();
        let v = self.json(
            a,
            self.http
                .get(self.file(remote)?)
                .query(&[("fields", "thumbnailLink")]),
        )?;
        let url = allowed(v["thumbnailLink"].as_str().context("no thumbnail")?, false)?;
        let res = checked(self.send(a, self.http.get(url))?)?;
        ensure!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("image/")),
            "not a thumbnail"
        );
        let mut out = vec![];
        res.take(4 * MIB + 1).read_to_end(&mut out)?;
        ensure!(out.len() as u64 <= 4 * MIB, "oversized thumbnail");
        Ok(out)
    }
    fn export(&self, a: &str, remote: &str, mime: &str) -> Result<Vec<u8>> {
        let _permit = self.downloads.enter();
        let res = checked(
            self.send(
                a,
                self.http
                    .get(format!("{}/export", self.file(remote)?))
                    .query(&[("mimeType", mime)]),
            )?,
        )?;
        Ok(res.bytes()?.to_vec())
    }
    fn revisions(&self, a: &str, remote: &str) -> Result<Value> {
        let mut items = Vec::new();
        let mut page = String::new();
        loop {
            let mut req = self
                .http
                .get(format!("{}/revisions", self.file(remote)?))
                .query(&[(
                    "fields",
                    "nextPageToken,revisions(id,modifiedTime,size,keepForever,md5Checksum)",
                )]);
            if !page.is_empty() {
                req = req.query(&[("pageToken", &page)])
            }
            let mut v = self.json(a, req)?;
            if let Some(revs) = v["revisions"].as_array_mut() {
                items.append(revs)
            }
            page = string(&v, "nextPageToken");
            if page.is_empty() {
                break;
            }
        }
        Ok(Value::Array(items))
    }
    fn revision_info(&self, a: &str, remote: &str, rev: &str) -> Result<Value> {
        let url = format!("{}/revisions/{}", self.file(remote)?, id(rev)?);
        self.json(
            a,
            self.http
                .get(url)
                .query(&[("fields", "id,modifiedTime,size,keepForever,md5Checksum")]),
        )
    }
    fn revision(&self, a: &str, remote: &str, rev: &str, out: &mut File) -> Result<()> {
        let _permit = self.downloads.enter();
        let url = format!("{}/revisions/{}?alt=media", self.file(remote)?, id(rev)?);
        let mut res = checked(self.send(a, self.http.get(url))?)?;
        std::io::copy(&mut res, out)?;
        out.flush()?;
        Ok(())
    }
    fn copy(&self, a: &str, source: &str, t: &Target) -> Result<Remote> {
        let req = self
            .http
            .post(format!("{}/copy", self.file(source)?))
            .query(&[("fields", FIELDS)])
            .json(&json!({"id":t.id,"name":t.name,"parents":[t.parent],"appProperties":fields(t)}));
        Ok(serde_json::from_value(self.json(a, req)?)?)
    }
}

#[cfg(test)]
mod contract;
