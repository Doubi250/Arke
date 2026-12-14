use super::*;
use reconcile::{Action, Pair};
use state::Agent;

impl Binding {
    pub fn set(&mut self, phase: &str, mut detail: Value) {
        // Waiting for a writer or a key changes the active job, not the last inventory.
        if self.mode == Mode::Hana && detail.get("versions").is_none() {
            for key in ["versions", "bytes", "last_restore"] {
                if let Some(previous) = self.detail.get(key) {
                    detail[key] = previous.clone();
                }
            }
        }
        self.phase = phase.into();
        self.detail = detail;
    }
    pub fn success(&mut self, phase: &str, detail: Value) {
        self.last_success = now();
        self.approved.clear();
        self.set(phase, detail);
    }
}
pub(super) fn fetch(
    peer: &dyn Peer,
    b: &Binding,
    name: &str,
    remote: &Entry,
    to: &Path,
) -> Result<String> {
    let mut a = b.remote();
    a["relative"] = json!(name);
    a["expected"] = json!(remote);
    a["to"] = json!(to);
    let reply = peer.call("binding.fetch", &a)?;
    let digest = hash_file(to)?;
    ensure!(
        reply["digest"] == digest
            && fs::metadata(to)?.len() == remote.bytes
            && (remote.digest.is_empty() || remote.digest == digest),
        "download checksum mismatch"
    );
    Ok(digest)
}
pub(super) fn send(
    peer: &dyn Peer,
    b: &Binding,
    name: &str,
    source: &Path,
    data: &Entry,
    expected: Option<&Entry>,
    op: &str,
) -> Result<()> {
    let mut a = b.remote();
    a["relative"] = json!(name);
    a["expected"] = json!(expected);
    a["source"] = json!(source);
    a["bytes"] = json!(data.bytes);
    a["digest"] = json!(data.digest);
    a["op"] = json!(op);
    peer.call("binding.put", &a)?;
    Ok(())
}
fn key(
    b: &Binding,
    name: &str,
    a: &Action,
    l: Option<&Entry>,
    r: Option<&Entry>,
) -> Result<String> {
    Ok(stable(&digest_of(&(&b.id, name, a, l, r))?))
}
fn next_name(name: &str, l: &Tree, r: &Tree) -> String {
    let prefix = &name[..name.len() - leaf(name).len()];
    for n in 2.. {
        let candidate = format!("{prefix}{}", numbered(leaf(name), n));
        if !l
            .keys()
            .chain(r.keys())
            .any(|s| s.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    unreachable!()
}

struct Batch<'a> {
    peer: &'a dyn Peer,
    binding: &'a Binding,
    local: &'a Tree,
    remote: &'a Tree,
}
impl Batch<'_> {
    fn execute(&self, name: &str, action: &Action, op: &str) -> Result<()> {
        let b = self.binding;
        let l = self.local.get(name);
        let r = self.remote.get(name);
        local::verify_root(b)?;
        let path = local::file(b, name)?;
        let mutate = |verb: &str, to: &str| -> Result<()> {
            let mut a = b.remote();
            a["relative"] = json!(name);
            a["expected"] = json!(r);
            a["action"] = json!(verb);
            a["target"] = json!(to);
            a["op"] = json!(op);
            self.peer.call("binding.mutate", &a)?;
            Ok(())
        };
        match action {
            Action::Send => {
                let data = l.unwrap();
                local::matches(&path, data)?;
                if data.dir {
                    mutate("mkdir", "")?;
                } else {
                    send(self.peer, b, name, &path, data, r, op)?;
                }
            }
            Action::Receive => local::receive(self.peer, b, name, r.unwrap(), l, op)?,
            Action::TrashCloud => {
                ensure!(!path.try_exists()?, "local file reappeared before removal");
                mutate("trash", "")?;
            }
            Action::TrashLocal => {
                local::retire(b, name, l.unwrap(), op)?;
            }
            Action::MoveCloud(to) => {
                mutate("move", to)?;
            }
            Action::MoveLocal(to) => {
                local::matches(&path, l.unwrap())?;
                local::move_new(&path, &local::file(b, to)?)?;
            }
            Action::Conflict => {
                // Keep the remote version at its original path. Materialize
                // the local edit under a new name; restore a one-sided edit
                // on the next pass rather than deleting the surviving copy.
                if let (Some(item), Some(_)) = (l, r) {
                    local::matches(&path, item)?;
                    let next = next_name(name, self.local, self.remote);
                    local::move_new(&path, &local::file(b, &next)?)?;
                }
            }
        }
        Ok(())
    }
}
impl Agent<'_> {
    pub fn cycle(&self) -> Result<Value> {
        let mut items = Vec::new();
        for mut b in self.active()? {
            if !b.paused {
                self.process(&mut b)?;
            }
            items.push(self.view(&b));
        }
        Ok(json!({"items":items}))
    }
    pub fn process(&self, b: &mut Binding) -> Result<()> {
        let previous = self.view(b);
        if let Err(e) = self.advance(b) {
            b.set("blocked", json!({"reason":e.to_string(),"pending":1}));
        }
        if self.view(b) != previous {
            self.report(b)?;
        }
        Ok(())
    }
    fn advance(&self, b: &mut Binding) -> Result<()> {
        if b.mode == Mode::Hana {
            return self.version_sync(b);
        }
        if !self.ready() {
            b.set(
                "offline",
                json!({"reason":"background sync paused or offline"}),
            );
            return Ok(());
        }
        if b.mapped.is_some() {
            return self.check_mapping(b);
        }
        local::verify_root(b)?;
        let mut remote = catalog(self.peer, &b.remote())?;
        b.cloud.clone_from(&remote.path);
        ensure!(b.node == remote.root, "cloud root changed");
        if !remote.unavailable.is_empty() || b.members != remote.members {
            b.set(
                "missing_member",
                json!({"unavailable":remote.unavailable,"confirm":remote.members}),
            );
            return Ok(());
        }
        if remote.pending > 0 {
            b.set("queued", json!({"pending":remote.pending}));
            return Ok(());
        }
        let mut base = self.baseline(b)?;
        let previous = base
            .iter()
            .map(|(k, v)| (k.clone(), v.local.clone()))
            .collect();
        let local = local::scan(&b.local, &previous, true, b.mode)?;
        local::verify_root(b)?;
        for (name, entry) in &mut remote.items {
            if entry.dir || !entry.digest.is_empty() {
                continue;
            }
            if let Some(p) = base.get(name).filter(|p| {
                p.remote.id == entry.id
                    && p.remote.version == entry.version
                    && p.remote.remote == entry.remote
                    && p.remote.account == entry.account
                    && !entry.version.is_empty()
            }) {
                entry.digest.clone_from(&p.remote.digest);
            } else {
                let work = tempfile::tempdir_in(&self.dir)?;
                entry.digest = fetch(self.peer, b, name, entry, &work.path().join("check"))?;
            }
        }
        let remote = remote.items;
        let mut done = Vec::new();
        // A missing acknowledgement is resolved by the observed peer and
        // original intent. A subsequent edit must compare against that pair.
        let mut q = self
            .db
            .prepare("SELECT name,op,intent FROM jobs WHERE binding=? ORDER BY rowid")?;
        let mut rows = q.query([&b.id])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let op: String = row.get(1)?;
            let (action, l, r): (Action, Option<Entry>, Option<Entry>) =
                serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            let here = local.get(&name);
            let there = remote.get(&name);
            match (action, l, r) {
                (Action::Send, Some(a), _) if there.is_some_and(|v| a.same(v)) => {
                    base.insert(
                        name.clone(),
                        Pair {
                            local: a,
                            remote: there.unwrap().clone(),
                        },
                    );
                }
                (Action::Receive, _, Some(r)) if here.is_some_and(|v| r.same(v)) => {
                    base.insert(
                        name.clone(),
                        Pair {
                            local: here.unwrap().clone(),
                            remote: r,
                        },
                    );
                }
                (Action::MoveCloud(to), _, _) if there.is_none() && remote.contains_key(&to) => {
                    reconcile::rekey(&mut base, &name, &to)
                }
                (Action::MoveLocal(to), _, _) if here.is_none() && local.contains_key(&to) => {
                    reconcile::rekey(&mut base, &name, &to)
                }
                (Action::TrashCloud, _, _) if there.is_none() => {}
                (Action::TrashLocal, _, _) if here.is_none() => {}
                (Action::Conflict, _, _) if here.is_none() || there.is_none() => {
                    base.remove(&name);
                }
                _ if here.zip(there).is_none_or(|(a, b)| !a.same(b)) => continue,
                _ => {}
            }
            done.push((name, op, None));
        }
        drop(rows);
        drop(q);
        for (k, pair) in &base {
            if !local.contains_key(k) && !remote.contains_key(k) {
                done.push((
                    k.clone(),
                    stable(&format!("{}:{k}", b.id)),
                    Some(serde_json::to_string(pair)?),
                ));
            }
        }
        let mut plan = reconcile::plan(&base, &local, &remote);
        if !done.is_empty() || !plan.agreed.eq(&base) {
            self.remember(b, &plan.agreed, &done)?;
        }
        if plan.changes.is_empty() {
            if b.mode == Mode::Mapping {
                return self.map(b, &local);
            }
            if b.phase != "ready" || base != plan.agreed || !done.is_empty() {
                b.success("ready", json!({"pending":0,"files":local.len()}));
            }
            return Ok(());
        }
        for (phase, needs) in [
            (
                "conflict",
                plan.changes
                    .iter()
                    .filter(|(_, a)| matches!(a, Action::Conflict))
                    .collect::<Vec<_>>(),
            ),
            (
                "deletions",
                plan.changes
                    .iter()
                    .filter(|(_, a)| a.deletion())
                    .collect::<Vec<_>>(),
            ),
        ] {
            if needs.is_empty() || phase == "deletions" && needs.len() == 1 {
                continue;
            }
            let mut decisions = BTreeMap::new();
            for (name, a) in needs {
                let op = key(b, name, a, local.get(name), remote.get(name))?;
                if b.approved.get(name) != Some(&op) {
                    decisions.insert(name.clone(), op);
                }
            }
            if !decisions.is_empty() {
                let confirm = digest_of(&decisions)?;
                b.set(
                    phase,
                    json!({"pending":plan.changes.len(),"decisions":decisions,"confirm":confirm}),
                );
                return Ok(());
            }
        }
        let batch = Batch {
            peer: self.peer,
            binding: b,
            local: &local,
            remote: &remote,
        };
        let mut completed = Vec::new();
        for (name, a) in plan.changes.iter().take(128) {
            let l = local.get(name);
            let r = remote.get(name);
            let op = key(b, name, a, l, r)?;
            self.stage(b, name, &op, &(a, l, r))?;
            let result = batch.execute(name, a, &op);
            self.finish(&op, &result)?;
            result?;
            match a {
                Action::MoveLocal(to) | Action::MoveCloud(to) => {
                    reconcile::rekey(&mut plan.agreed, name, to);
                    completed.push((name.clone(), op, None));
                }
                Action::Conflict => {
                    plan.agreed.retain(|k, _| !under(k, name));
                    completed.push((name.clone(), op, None));
                    break;
                }
                _ => {}
            }
        }
        if !completed.is_empty() {
            self.remember(b, &plan.agreed, &completed)?;
        }
        b.set("queued", json!({"pending":plan.changes.len()}));
        Ok(())
    }
}
