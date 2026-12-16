//! Resolve by Drive identity. Writing is a separate, explicitly confirmed action.
//! Shortcut details and resource keys never become part of Remote::version_key.
use crate::{
    db,
    engine::Engine,
    model::*,
    provider::{LinkInfo, SHORTCUT, Target},
    transfer::hex,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

pub(crate) const CREATION: bool = true;
fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}

fn state(value: &str) -> Value {
    json!({"state":value})
}

impl Engine {
    fn indexed_location(&self, a: &Account, remote: &str) -> Result<Option<String>> {
        let c = self.db.lock();
        ensure!(db::account(&c, &a.alias)?.sub == a.sub, "account changed");
        let n = db::bound(&c, &a.alias, remote)?;
        Ok(n.filter(|n| {
            !n.deleted
                && !source(&n.path)
                && self
                    .validation
                    .as_ref()
                    .is_none_or(|t| under(&n.path, &t.root))
        })
        .map(|n| self.config().windows_path(&n.path)))
    }

    fn resolve_link(&self, node: &Node, cancel: &AtomicBool) -> Result<Value> {
        ensure!(node.mime == SHORTCUT, "select a Google Drive shortcut");
        let owner = db::account(&self.db.lock(), &node.account)?;
        if !self.online() || !owner.active() {
            return Ok(state("unverified"));
        }
        let lookup =
            |remote: &str, key: &str| match self.drive.shortcut_info(&node.account, remote, key) {
                Ok(Some(detail)) if !detail.file.trashed => Ok(detail),
                Ok(_) => Err(state("inaccessible")),
                Err(_) => Err(state("unverified")),
            };
        let original = match lookup(&node.remote, "") {
            Ok(info)
                if info.file.mime_type == SHORTCUT
                    && !info.target.is_empty()
                    && info.target != node.remote =>
            {
                info
            }
            Ok(_) => return Ok(state("inaccessible")),
            Err(v) => return Ok(v),
        };
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        let info = match lookup(&original.target, &original.target_key) {
            Ok(info) if info.file.mime_type != SHORTCUT => info,
            Ok(_) => return Ok(state("inaccessible")),
            Err(v) => return Ok(v),
        };
        let mut path = self.indexed_location(&owner, &original.target)?;
        if path.is_none() {
            // A shared target may be projected through a different account. The
            // link owner has already read this exact object without switching grants.
            let accounts = db::accounts(&self.db.lock())?;
            for a in accounts
                .into_iter()
                .filter(|a| a.alias != owner.alias && a.active())
            {
                path = self.indexed_location(&a, &original.target)?;
                if path.is_some() {
                    break;
                }
            }
        }
        // For resource-key access use the link's own web entry, without exposing the key.
        let web = if original.target_key.is_empty() {
            &original.target
        } else {
            &node.remote
        };
        Ok(
            json!({"state":"available","path":path,"name":info.file.name,
            "dir":info.file.dir(),"account":owner.label(),"link":format!("https://drive.google.com/open?id={web}"),
            "target":original.target}),
        )
    }

    pub(crate) fn shortcut_call(
        &self,
        method: &str,
        args: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        ensure!(args["pool"] == self.config().pool, "pool changed");
        let n = self.stat(field(args, "path")?)?;
        ensure!(
            !source(&n.path)
                && n.state == "clean"
                && n.id == args["id"]
                && !n.remote.is_empty()
                && args["remote"] == n.remote,
            "select a synchronized original"
        );
        self.permit_write(&n.path)?;
        if method == "shortcut.resolve" {
            return self.resolve_link(&n, cancel);
        }
        ensure!(CREATION, "shortcut creation is disabled");
        ensure!(self.online(), "offline");
        ensure!(
            n.mime != SHORTCUT && n.path != "/",
            "cannot link a shortcut or the pool root"
        );
        let operation = field(args, "operation")?;
        ensure!(operation.len() <= 128, "invalid shortcut operation");
        // Serialize with member edits, never with filesystem IO or database access.
        let _member = self.registration.lock();
        let plan = self.plan_shortcut(&n, args)?;
        let ticket = plan.existing(self, operation)?;
        if method == "shortcut.preview" {
            return Ok(
                json!({"state":"preview","account":plan.owner.label(),"source":plan.origin.label(),
                "folder":self.config().windows_path(&plan.folder),"name":plan.dest.name,"original":plan.original,
                "shared":plan.shared,"signature":plan.signature,"existing":ticket.is_some()}),
            );
        }
        ensure!(
            method == "shortcut.create" && args["signature"] == plan.signature,
            "preview this shortcut again"
        );
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        ensure!(
            args["check_only"] != true || ticket.is_some(),
            "shortcut receipt unavailable"
        );
        let result = plan.submit(self, operation, ticket, cancel)?;
        drop(_member);
        if result["state"] != "confirmed" {
            return Ok(result);
        }
        let alias = &plan.owner.alias;
        let id = field(&result, "remote")?;
        // Normal projection is the sole writer of .url nodes. The next poll also
        // reconciles the object when a poll was already active or Drive is lagging.
        let refreshed = self.sync_account(alias, false).is_ok();
        let path = self.indexed_location(&plan.owner, id)?;
        Ok(json!({"state":"confirmed","refreshed":refreshed,"path":path,"remote":id}))
    }
}

struct Plan {
    dest: Target,
    folder: String,
    owner: Account,
    origin: Account,
    target: String,
    original: String,
    shared: bool,
    intent: String,
    signature: String,
}
fn hash(v: Value) -> String {
    hex(v.to_string().as_bytes())
}

impl Engine {
    fn plan_shortcut(&self, n: &Node, args: &Value) -> Result<Plan> {
        let name = field(args, "name")?;
        ensure!(
            valid(name) && valid(&format!("{name}.url")),
            "invalid shortcut name"
        );
        let alias = field(args, "account")?;
        let parent = self.stat(field(args, "folder")?)?;
        ensure!(
            parent.dir && !source(&parent.path) && parent.state == "clean",
            "select a synchronized destination"
        );
        self.permit_write(&parent.path)?;
        let (origin, owner, parent_id) = {
            let c = self.db.lock();
            db::ordinary(&c, &parent.path)?;
            let origin = db::account(&c, &n.account)?;
            let owner = db::account(&c, alias)?;
            ensure!(
                origin.active() && owner.active() && owner.writable(),
                "account is not available for this action"
            );
            let id = if parent.path == "/" {
                if owner.full_scope {
                    owner.personal_root.clone()
                } else {
                    owner.root.clone()
                }
            } else {
                let mut origins = db::bindings(&c, &parent.id)?
                    .into_iter()
                    .filter(|(a, _)| a == alias);
                let (_, remote) = origins
                    .next()
                    .context("destination is not on the selected account")?;
                ensure!(origins.next().is_none(), "ambiguous physical destination");
                remote
            };
            ensure!(!id.is_empty(), "unknown physical destination");
            (origin, owner, id)
        };
        if let Some(trial) = &self.validation {
            trial.check_link_sample(&n.account, &n.remote, alias, &parent_id)?;
        }
        // Do not call physical_parent: it can create missing folders. No target
        // key or account fallback may convey permission to a different principal.
        let target = self
            .drive
            .shortcut_info(alias, &n.remote, "")?
            .filter(|info| !info.file.trashed && info.file.mime_type != SHORTCUT)
            .context("selected account cannot access this target")?;
        let physical = self
            .drive
            .shortcut_info(alias, &parent_id, "")?
            .filter(|info| {
                info.file.dir() && !info.file.trashed && info.file.can_write(owner.full_scope)
            })
            .context("destination is not writable")?;
        let intent = hash(json!([
            self.config().pool,
            owner.sub,
            parent_id,
            n.remote,
            name
        ]));
        let signature = hash(json!([
            intent,
            field(args, "operation")?,
            n.id,
            n.path,
            origin.sub,
            origin.label(),
            owner.label(),
            target.file.name,
            target.file.parents,
            parent.id,
            parent.path,
            physical.file.name,
            physical.file.parents,
            physical.shared
        ]));
        Ok(Plan {
            dest: Target {
                alias: alias.into(),
                parent: parent_id,
                name: name.into(),
                ..Default::default()
            },
            folder: parent.path,
            owner,
            origin,
            shared: physical.shared,
            target: n.remote.clone(),
            original: target.file.name,
            intent,
            signature,
        })
    }
}

impl Plan {
    fn keys(&self, operation: &str) -> (String, String) {
        (
            format!("shortcut:op:{}", hex(operation.as_bytes())),
            format!("shortcut:intent:{}", self.intent),
        )
    }
    fn existing(&self, e: &Engine, operation: &str) -> Result<Option<String>> {
        let (op, key) = self.keys(operation);
        let c = e.db.lock();
        let read = |k: &str| -> Result<Option<String>> {
            Ok(
                c.query_row("SELECT task FROM tickets WHERE node=?", [k], |row| {
                    row.get(0)
                })
                .optional()?,
            )
        };
        if let Some(other) = read(&op)? {
            ensure!(other == key, "operation belongs to another shortcut");
        }
        read(&key)
    }

    // Called with the member lock held. Two previews, late replies, a new
    // panel instance or a service restart all converge on the same ticket.
    fn reserve(&self, e: &Engine, operation: &str, remote: &str) -> Result<()> {
        let (op, key) = self.keys(operation);
        let c = e.db.lock();
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO tickets(node,task) VALUES(?,?),(?,?)",
            params![op, key, key, remote],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn matches(&self, info: &LinkInfo, id: &str) -> bool {
        let f = &info.file;
        f.id == id
            && !f.trashed
            && f.owned_by_me
            && f.mime_type == SHORTCUT
            && f.name == self.dest.name
            && f.parents.len() == 1
            && f.parent() == self.dest.parent
            && info.target == self.target
    }

    fn submit(
        &self,
        e: &Engine,
        operation: &str,
        ticket: Option<String>,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let alias = &self.dest.alias;
        let mut acknowledgement = "lookup";
        let id = if let Some(id) = ticket {
            id
        } else {
            let id = e.drive.shortcut_id(alias)?;
            ensure!(
                e.online() && !cancel.load(Ordering::Relaxed),
                "cancelled before writing"
            );
            let dest = Target {
                id: id.clone(),
                ..self.dest.clone()
            };
            self.reserve(e, operation, &id)?;
            acknowledgement = match e.drive.create_shortcut(&dest, &self.target) {
                Ok(()) => "accepted",
                Err(err) if err.to_string().starts_with("invalid:") => "rejected",
                Err(_) => "uncertain",
            };
            id
        };
        // GET the reserved ID even on 2xx. In particular never POST again
        // after a disconnect, 409, malformed reply or an inconclusive lookup.
        let Ok(Some(verified)) = e.drive.shortcut_info(alias, &id, "") else {
            return Ok(json!({"state":"unverified","receipt":acknowledgement}));
        };
        if !self.matches(&verified, &id) {
            return Ok(state("mismatch"));
        }
        if let Some(t) = &e.validation {
            t.record_link_sample(alias, &verified)?;
        }
        Ok(json!({"state":"confirmed","remote":id}))
    }
}
