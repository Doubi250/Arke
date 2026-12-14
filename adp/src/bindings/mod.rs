//! Owner-session application data. Only relative Drive paths, opaque root
//! identities, and brokered files cross the boundary to the volume service.
mod client;
mod crypto;
mod hana;
mod local;
mod mapping;
mod package;
mod reconcile;
mod service;
mod state;
mod tasks;
#[cfg(test)]
mod tests;
mod versions;
mod watch;

use crate::{model::*, provider::hash_file, security, transfer::hex};
use anyhow::{Context, Result, bail, ensure};
pub use client::command;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) use service::summaries;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
pub use watch::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Sync,
    Mapping,
    Hana,
}
impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Mapping => "mapping",
            Self::Hana => "hana",
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Entry {
    id: String,
    dir: bool,
    bytes: u64,
    modified: i64,
    digest: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    account: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    remote: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    version: String,
    generation: u64,
    attributes: u32,
}
impl Entry {
    fn same(&self, b: &Self) -> bool {
        self.dir == b.dir
            && (self.dir
                || self.bytes == b.bytes && !self.digest.is_empty() && self.digest == b.digest)
    }
    fn current(&self, n: &Node) -> bool {
        self.id == n.id
            && self.version == n.version
            && self.generation == n.generation
            && self.remote == n.remote
            && self.account == n.account
            && n.state == "clean"
            && !n.deleted
    }
}
type Tree = BTreeMap<String, Entry>;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Catalog {
    path: String,
    root: String,
    items: Tree,
    pending: usize,
    unavailable: Vec<String>,
    cursor: Option<String>,
    sequence: i64,
    members: String,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Binding {
    id: String,
    pool: String,
    owner: String,
    mode: Mode,
    local: PathBuf,
    identity: String,
    cloud: String,
    node: String,
    revision: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    phase: String,
    #[serde(default)]
    last_success: i64,
    #[serde(default)]
    detail: Value,
    #[serde(default)]
    recovery: String,
    recovery_only: bool,
    selection: String,
    #[serde(default)]
    app_version: String,
    members: String,
    mapped: Option<mapping::Link>,
    approved: BTreeMap<String, String>,
}
impl Binding {
    fn remote(&self) -> Value {
        json!({"pool":self.pool,"id":self.id,"mode":self.mode,"cloud":self.cloud,"node":self.node,
            "revision":self.revision,"local_key":stable(&self.identity),"paused":self.paused})
    }
}

fn argument<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {name}"))
}
fn relative(s: &str) -> Result<&str> {
    ensure!(s.split('/').all(valid), "invalid relative path");
    Ok(s)
}
fn digest_of(value: &impl Serialize) -> Result<String> {
    Ok(hex(&serde_json::to_vec(value)?))
}

trait Peer {
    fn call(&self, method: &str, args: &Value) -> Result<Value>;
}
struct Session<'a>(&'a Path);
impl Peer for Session<'_> {
    fn call(&self, method: &str, args: &Value) -> Result<Value> {
        crate::ipc::call(self.0, method, args)
    }
}
fn catalog(peer: &dyn Peer, args: &Value) -> Result<Catalog> {
    let mut page = args.clone();
    let mut result: Catalog = serde_json::from_value(peer.call("binding.tree", &page)?)?;
    while let Some(cursor) = result.cursor.take() {
        page["cursor"] = json!(cursor);
        let more: Catalog = serde_json::from_value(peer.call("binding.tree", &page)?)?;
        ensure!(
            more.root == result.root
                && more.path == result.path
                && result.sequence == more.sequence
                && result.members == more.members,
            "remote directory changed during scan"
        );
        result.pending += more.pending;
        result.items.extend(more.items);
        result.cursor = more.cursor;
    }
    Ok(result)
}

pub fn has_journal(home: &Path) -> Result<bool> {
    Ok(state::directory(home)?.join("state.sqlite3").try_exists()?)
}
