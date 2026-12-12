//! Google Desktop OAuth. Tokens, client JSON and upload session URLs are private to this user.
use crate::{
    engine::persist,
    model::{now, stable},
    security::crypt,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use parking_lot::Mutex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use url::Url;

const TOKEN: &str = "https://oauth2.googleapis.com/token";
const READ: &str = "https://www.googleapis.com/auth/drive.readonly";
const WRITE: &str = "https://www.googleapis.com/auth/drive.file";
#[derive(Deserialize)]
struct Desktop {
    installed: ClientInfo,
}
#[derive(Deserialize, Serialize, Clone)]
struct ClientInfo {
    client_id: String,
    client_secret: String,
}
#[derive(Deserialize)]
struct Grant {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
    scope: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Stored {
    sub: String,
    refresh_token: String,
}
#[derive(Deserialize)]
struct User {
    sub: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    email_verified: bool,
}
#[derive(Default)]
struct Bearer {
    email: String,
    token: String,
    until: i64,
}

pub struct Auth {
    home: PathBuf,
    http: Client,
    tokens: Mutex<HashMap<String, Arc<Mutex<Bearer>>>>,
    #[cfg(test)]
    pub(crate) fixture: Option<String>,
}
impl Auth {
    pub fn new(home: &Path, http: Client) -> Self {
        Self {
            home: home.join("auth"),
            http,
            tokens: Mutex::default(),
            #[cfg(test)]
            fixture: None,
        }
    }
    fn path(&self, alias: &str) -> PathBuf {
        self.home
            .join(stable(&alias.to_ascii_lowercase()) + ".dpapi")
    }
    fn info(&self) -> Result<ClientInfo> {
        Ok(serde_json::from_slice(&crypt(
            &fs::read(self.home.join("client.dpapi"))
                .context("run adp client import <desktop-client.json> first")?,
            false,
        )?)?)
    }
    pub fn import(&self, path: &Path) -> Result<()> {
        let info = serde_json::from_slice::<Desktop>(&fs::read(path)?)
            .context("expected Desktop OAuth client JSON")?
            .installed;
        ensure!(
            info.client_id.ends_with(".apps.googleusercontent.com")
                && !info.client_secret.is_empty(),
            "invalid desktop OAuth client"
        );
        fs::create_dir_all(&self.home)?;
        let dest = self.home.join("client.dpapi");
        if dest.exists() {
            ensure!(
                self.info()?.client_id == info.client_id,
                "different OAuth client: keep the original application to preserve file grants"
            )
        }
        persist(&dest, &crypt(&serde_json::to_vec(&info)?, true)?)
    }
    fn exchange(&self, form: &[(&str, &str)]) -> Result<Grant> {
        let c = self.info()?;
        let endpoint = TOKEN.to_owned();
        #[cfg(test)]
        let endpoint = self
            .fixture
            .as_ref()
            .map_or(endpoint, |base| format!("{base}/token"));
        let r = self.http.post(endpoint);
        let mut all = form.to_vec();
        all.extend([
            ("client_id", c.client_id.as_str()),
            ("client_secret", c.client_secret.as_str()),
        ]);
        let reply = r.form(&all).send()?;
        if !reply.status().is_success() {
            let error = reply.json::<serde_json::Value>()?;
            bail!(
                "auth: OAuth token endpoint rejected grant ({})",
                error["error"].as_str().unwrap_or("unknown")
            );
        }
        Ok(reply.json()?)
    }
    pub fn login(&self, show: impl FnOnce(&str) -> Result<()>) -> Result<(String, String)> {
        let client = self.info()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let redirect = format!("http://{}/", listener.local_addr()?);
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 48]>());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let mut url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client.client_id.as_str()),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("access_type", "offline"),
            ("scope", &format!("openid email {READ} {WRITE}")),
            ("prompt", "select_account consent"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ]);
        show(url.as_str())?;
        listener.set_nonblocking(true)?;
        let start = Instant::now();
        let code = loop {
            ensure!(
                start.elapsed() < Duration::from_secs(600),
                "authorization timed out"
            );
            let mut socket = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(80));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            socket.set_nonblocking(false)?;
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut line = String::new();
            use std::io::Read;
            BufReader::new(&socket).take(16384).read_line(&mut line)?;
            let mut parts = line.split_whitespace();
            let method = parts.next();
            let request = parts.next().unwrap_or("");
            if method != Some("GET") || !request.starts_with("/?") {
                socket.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n")?;
                continue;
            }
            let u = Url::parse(&redirect)?.join(request)?;
            let q = u.query_pairs().collect::<HashMap<_, _>>();
            if q.get("state").map(|v| v.as_ref()) != Some(state.as_str()) {
                socket.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")?;
                continue;
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to Arke Drive Pool to see the result. You can close this tab.")?;
            break q
                .get("code")
                .context("authorization cancelled")?
                .to_string();
        };
        let grant = self.exchange(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
        ])?;
        let scopes = grant
            .scope
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>();
        ensure!(
            scopes.contains(&READ) && scopes.contains(&WRITE),
            "both requested Drive permissions are required"
        );
        let sub = self.identify(&grant.access_token)?.sub;
        Ok((
            sub,
            grant
                .refresh_token
                .context("no refresh token; repeat consent")?,
        ))
    }
    fn identify(&self, token: &str) -> Result<User> {
        // Use Google's authenticated OIDC UserInfo endpoint, not local decoding of an unsigned claim.
        let endpoint = "https://openidconnect.googleapis.com/v1/userinfo".to_owned();
        #[cfg(test)]
        let endpoint = self
            .fixture
            .as_ref()
            .map_or(endpoint, |base| format!("{base}/userinfo"));
        let user: User = self
            .http
            .get(endpoint)
            .bearer_auth(token)
            .send()?
            .error_for_status()?
            .json()?;
        ensure!(!user.sub.is_empty(), "empty subject");
        Ok(user)
    }
    pub fn store(&self, alias: &str, sub: String, refresh_token: String) -> Result<()> {
        fs::create_dir_all(&self.home)?;
        persist(
            &self.path(alias),
            &crypt(&serde_json::to_vec(&Stored { sub, refresh_token })?, true)?,
        )?;
        self.tokens.lock().remove(alias);
        Ok(())
    }
    pub fn verify_member(&self, alias: &str, subject: &str) -> Result<String> {
        let stored: Stored = serde_json::from_slice(&crypt(&fs::read(self.path(alias))?, false)?)?;
        ensure!(stored.sub == subject, "auth: unexpected account identity");
        self.invalidate(alias);
        self.token(alias)?;
        let shared = self
            .tokens
            .lock()
            .get(alias)
            .cloned()
            .context("auth: expired during verification")?;
        Ok(shared.lock().email.clone())
    }
    pub fn invalidate(&self, alias: &str) {
        self.tokens.lock().remove(alias);
    }
    pub fn token(&self, alias: &str) -> Result<String> {
        let shared = self.tokens.lock().entry(alias.into()).or_default().clone();
        let mut token = shared.lock();
        if token.until > now() {
            return Ok(token.token.clone());
        }
        let saved: Stored = serde_json::from_slice(&crypt(
            &fs::read(self.path(alias)).context("auth: sign in again")?,
            false,
        )?)?;
        let grant = self.exchange(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &saved.refresh_token),
        ])?;
        let user = self.identify(&grant.access_token)?;
        ensure!(user.sub == saved.sub, "auth: OAuth subject changed");
        if user.email_verified {
            token.email = user.email;
        }
        if let Some(rotated) = grant.refresh_token {
            persist(
                &self.path(alias),
                &crypt(
                    &serde_json::to_vec(&Stored {
                        sub: saved.sub,
                        refresh_token: rotated,
                    })?,
                    true,
                )?,
            )?;
        }
        token.until = now() + (grant.expires_in - 90) * 1000;
        token.token = grant.access_token;
        Ok(token.token.clone())
    }
}
