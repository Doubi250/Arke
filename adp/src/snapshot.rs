//! ZIP64 project snapshots. Restore into a new directory only; never reset a live checkout.
use crate::{db, engine::Engine, model::*, provider::hash_file};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    process::Command,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

#[derive(Serialize, Deserialize, Debug)]
pub struct Manifest {
    pub format: u32,
    pub created: i64,
    pub head: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    pub files: BTreeMap<String, String>,
    pub dependencies: Vec<String>,
}
fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;
    ensure!(
        out.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
fn safe(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|n| valid(n) && !n.eq_ignore_ascii_case(".git"))
}
fn excluded(name: &str) -> bool {
    matches!(
        name,
        ".env"
            | ".npmrc"
            | ".netrc"
            | ".credentials"
            | "credentials.json"
            | "id_rsa"
            | "id_ed25519"
            | "node_modules"
            | "target"
            | "dist"
            | "__pycache__"
            | ".venv"
            | ".git"
            | ".ssh"
            | ".aws"
            | ".cache"
    ) || name.starts_with(".env.")
        || name.starts_with("client_secret")
        || name.ends_with(".pem")
        || name.ends_with(".key")
}
fn enumerate(dir: &Path, sub: &str, items: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir.join(sub))? {
        let e = entry?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("unsupported source name"))?;
        if excluded(&lower(&name)) {
            continue;
        }
        let path = if sub.is_empty() {
            name
        } else {
            format!("{sub}/{name}")
        };
        let ty = e.file_type()?;
        use std::os::windows::fs::MetadataExt;
        if ty.is_symlink() || e.metadata()?.file_attributes() & 0x400 != 0 {
            continue;
        }
        if ty.is_dir() {
            enumerate(dir, &path, items)?;
        } else if ty.is_file() {
            items.push(path);
        }
    }
    Ok(())
}
fn add(w: &mut ZipWriter<File>, name: &str, path: &Path, m: &mut Manifest) -> Result<()> {
    let hash = hash_file(path)?;
    w.start_file(name, SimpleFileOptions::default().large_file(true))?;
    let mut f = File::open(path)?;
    std::io::copy(&mut f, w)?;
    ensure!(
        hash_file(path)? == hash,
        "source changed during snapshot: {name}"
    );
    m.files.insert(name.into(), hash);
    Ok(())
}
pub fn pack(dir: &Path, output: &Path) -> Result<Manifest> {
    pack_with(dir, output, &[])
}
pub(crate) fn pack_with(dir: &Path, output: &Path, include: &[String]) -> Result<Manifest> {
    use std::os::windows::fs::MetadataExt;
    let mut list = vec![];
    for rel in include {
        let rel = rel.replace('\\', "/");
        ensure!(
            safe(&rel) && !rel.split('/').any(|p| excluded(&lower(p))),
            "invalid or protected include path: {rel}"
        );
        let mut path = dir.to_owned();
        for part in rel.split('/') {
            path.push(part);
            ensure!(
                path.symlink_metadata()?.file_attributes() & 0x400 == 0,
                "links cannot be explicitly included: {rel}"
            );
        }
        ensure!(path.is_file(), "include a relative file, not a directory");
        list.push(rel);
    }
    ensure!(
        dir.is_dir() && !output.starts_with(dir),
        "bundle output must be outside the source"
    );
    let tmp = tempfile::tempdir_in(output.parent().context("invalid output path")?)?;
    let mut w = ZipWriter::new(File::create_new(output)?);
    let mut m = Manifest {
        format: 1,
        created: now(),
        head: None,
        branch: None,
        files: BTreeMap::new(),
        dependencies: vec![],
    };
    if dir.join(".git").exists() {
        let head = String::from_utf8(git(dir, &["rev-parse", "--verify", "HEAD"])?)?
            .trim()
            .to_owned();
        let branch = String::from_utf8(git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?)?;
        if branch.trim() != "HEAD" {
            m.branch = Some(branch.trim().to_owned());
        }
        let bundle = tmp.path().join("repo.bundle");
        git(
            dir,
            &[
                "bundle",
                "create",
                bundle.to_str().context("bundle path")?,
                "--branches",
                "--tags",
                "HEAD",
            ],
        )?;
        add(&mut w, "repo.bundle", &bundle, &mut m)?;
        let index = git(
            dir,
            &["diff", "--cached", "--binary", "--no-ext-diff", "HEAD"],
        )?;
        if !index.is_empty() {
            let path = tmp.path().join("index.patch");
            fs::write(&path, index)?;
            add(&mut w, "index.patch", &path, &mut m)?;
        }
        let index_entries = git(dir, &["ls-files", "--stage", "-z"])?;
        for entry in index_entries
            .split(|v| *v == 0)
            .filter(|s| s.starts_with(b"160000 "))
        {
            let entry = std::str::from_utf8(entry)?;
            let (object, name) = entry.split_once('\t').context("missing submodule name")?;
            let expected = object
                .split_whitespace()
                .nth(1)
                .context("missing submodule ID")?;
            let status = match git(&dir.join(name), &["rev-parse", "--verify", "HEAD"]) {
                Ok(s) if String::from_utf8_lossy(&s).trim() == expected => "checked out",
                _ => "missing or changed",
            };
            m.dependencies.push(format!(
                "submodule: {name}, commit {expected} ({status}, fetch separately)"
            ));
        }
        let names = git(
            dir,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )?;
        for name in names.split(|b| *b == 0).filter(|v| !v.is_empty()) {
            let name = std::str::from_utf8(name)?;
            let path = dir.join(name);
            if name.split('/').any(|s| excluded(&lower(s))) {
                m.dependencies.push(format!("excluded: {name}"));
                continue;
            }
            if path.is_dir() {
                continue;
            }
            if path.is_symlink() {
                m.dependencies.push(format!("link: {name}"));
                continue;
            }
            if path.exists() {
                list.push(name.into());
            }
        }
        if dir.join(".git/lfs").exists()
            || fs::read_to_string(dir.join(".gitattributes"))
                .is_ok_and(|s| s.contains("filter=lfs"))
        {
            m.dependencies
                .push("Git LFS history requires the original LFS remote".into());
            if let Ok(files) = git(dir, &["lfs", "ls-files", "-l"]) {
                let inventory = String::from_utf8(files)?;
                for row in inventory.lines() {
                    if let Some((oid, rel)) =
                        row.split_once(" * ").or_else(|| row.split_once(" - "))
                        && safe(rel)
                    {
                        let status = if hash_file(&dir.join(rel)).is_ok_and(|digest| digest == oid)
                        {
                            "content verified"
                        } else {
                            "object missing or modified"
                        };
                        m.dependencies.push(format!("LFS: {rel} {oid} ({status})"));
                    }
                }
            } else {
                m.dependencies.push(
                    "LFS inventory unavailable, install git-lfs to verify current objects".into(),
                );
            }
        }
        m.head = Some(head);
    } else {
        enumerate(dir, "", &mut list)?;
    }
    list.sort();
    list.dedup();
    for rel in list {
        ensure!(safe(&rel), "invalid source path {rel}");
        add(&mut w, &format!("files/{rel}"), &dir.join(&rel), &mut m)?;
    }
    w.start_file("manifest.json", SimpleFileOptions::default())?;
    w.write_all(&serde_json::to_vec_pretty(&m)?)?;
    w.finish()?.sync_all()?;
    Ok(m)
}
pub fn unpack(source: &Path, dst: &Path) -> Result<Manifest> {
    ensure!(!dst.exists(), "restore destination must not exist");
    let parent = dst.parent().context("missing destination parent")?;
    fs::create_dir_all(parent)?;
    let mut archive = ZipArchive::new(File::open(source)?)?;
    let mut json = String::new();
    archive
        .by_name("manifest.json")?
        .take(128 * MIB)
        .read_to_string(&mut json)?;
    let m: Manifest = serde_json::from_str(&json)?;
    ensure!(m.format == 1, "unsupported snapshot");
    let tmp = tempfile::tempdir_in(parent)?;
    let work = tmp.path().join("files");
    fs::create_dir(&work)?;
    for (key, hash) in &m.files {
        ensure!(
            matches!(key.as_str(), "repo.bundle" | "index.patch")
                || key.strip_prefix("files/").is_some_and(safe),
            "invalid archive path"
        );
        let target = tmp.path().join(key);
        fs::create_dir_all(target.parent().context("no parent")?)?;
        let mut f = File::create_new(&target)?;
        std::io::copy(&mut archive.by_name(key)?, &mut f)?;
        f.sync_all()?;
        ensure!(&hash_file(&target)? == hash, "checksum failed for {key}");
    }
    if let Some(head) = &m.head {
        ensure!(
            matches!(head.len(), 40 | 64) && head.bytes().all(|v| v.is_ascii_hexdigit()),
            "invalid Git revision"
        );
        git(&work, &["init", "-q"])?;
        git(
            &work,
            &[
                "fetch",
                "../repo.bundle",
                "HEAD",
                "refs/heads/*:refs/heads/*",
                "refs/tags/*:refs/tags/*",
                "--update-head-ok",
            ],
        )?;
        if let Some(branch) = &m.branch {
            let reference = format!("refs/heads/{branch}");
            git(&work, &["check-ref-format", &reference])?;
            let commit = git(&work, &["rev-parse", "--verify", &reference])?;
            ensure!(
                String::from_utf8(commit)?.trim() == head,
                "branch changed during capture"
            );
            git(&work, &["symbolic-ref", "HEAD", &reference])?;
        } else {
            git(&work, &["update-ref", "--no-deref", "HEAD", head])?;
        }
        git(&work, &["read-tree", head])?;
        if m.files.contains_key("index.patch") {
            git(&work, &["apply", "--cached", "--binary", "../index.patch"])?;
        }
    }
    fs::rename(&work, dst)?;
    Ok(m)
}
pub fn manifest(path: &Path) -> Result<Manifest> {
    let mut zip = ZipArchive::new(File::open(path)?)?;
    Ok(serde_json::from_reader(
        zip.by_name("manifest.json")?.take(128 * MIB),
    )?)
}
pub fn compare(a: &Path, b: &Path) -> Result<serde_json::Value> {
    let a = manifest(a)?;
    let b = manifest(b)?;
    let removed = a
        .files
        .keys()
        .filter(|k| !b.files.contains_key(*k))
        .collect::<Vec<_>>();
    let changed = b
        .files
        .keys()
        .filter(|k| a.files.get(*k) != b.files.get(*k))
        .collect::<Vec<_>>();
    Ok(serde_json::json!({"removed":removed,"added_or_changed":changed}))
}
impl Engine {
    pub fn snapshot(&self, source: &Path) -> Result<(Node, Manifest)> {
        self.snapshot_with(source, &[])
    }
    pub fn snapshot_with(&self, source: &Path, include: &[String]) -> Result<(Node, Manifest)> {
        ensure!(
            !source
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with(&format!("{}:", self.config().letter)),
            "select a project on a local volume"
        );
        let name = source
            .file_name()
            .context("choose a project directory")?
            .to_string_lossy();
        let id = uuid();
        let path = self
            .config()
            .cache
            .join("staging")
            .join(format!("snap-{id}.zip"));
        let m = pack_with(source, &path, include)?;
        self.enqueue_snapshot(&name, id, path, m)
    }
    pub(crate) fn enqueue_snapshot(
        &self,
        name: &str,
        id: String,
        path: std::path::PathBuf,
        m: Manifest,
    ) -> Result<(Node, Manifest)> {
        let hash = hash_file(&path)?;
        let mut parent = "/".to_owned();
        for part in ["01-Projects", name, "Snapshots"] {
            parent = child(&parent, part);
            if db::lookup(&self.db.lock(), &parent)?.is_none() {
                self.create(&parent, true)?;
            }
        }
        let n = self.import(&path, &child(&parent, &format!("{}-{id}.zip", m.created)))?;
        self.db.lock().execute(
            "INSERT INTO snapshots VALUES(?,?,?,?)",
            params![id, n.id, m.created, hash],
        )?;
        Ok((n, m))
    }
    pub(crate) fn verified_archive(&self, id: &str) -> Result<tempfile::NamedTempFile> {
        let (node, hash): (String, String) = self.db.lock().query_row(
            "SELECT node,sha256 FROM snapshots WHERE id=? OR node=?",
            params![id, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let n = self.get(&node)?;
        self.space(n.size)?;
        let mut temp = tempfile::NamedTempFile::new_in(self.config().cache.join("staging"))?;
        let claim = self.allocating.track(temp.path(), n.size);
        self.copy_content(&n, temp.as_file_mut())?;
        drop(claim);
        ensure!(
            hash_file(temp.path())? == hash,
            "snapshot checksum mismatch"
        );
        Ok(temp)
    }
    pub fn restore_snapshot(&self, id: &str, to: &Path) -> Result<Manifest> {
        let file = self.verified_archive(id)?;
        unpack(file.path(), to)
    }
    pub fn diff_snapshots(&self, a: &str, b: &str) -> Result<serde_json::Value> {
        let left = self.verified_archive(a)?;
        let right = self.verified_archive(b)?;
        compare(left.path(), right.path())
    }
    /// Produce a history-free delivery ZIP. The source archive SHA was checked
    /// above. Never include repo.bundle, index.patch or recovery metadata here.
    pub fn export_snapshot(&self, id: &str, to: &Path) -> Result<usize> {
        let file = self.verified_archive(id)?;
        let manifest = manifest(file.path())?;
        let mut input = ZipArchive::new(file)?;
        let mut temp =
            tempfile::NamedTempFile::new_in(to.parent().context("select output folder")?)?;
        let mut zip = ZipWriter::new(temp.as_file_mut());
        let mut count = 0;
        for key in manifest.files.keys() {
            if let Some(rel) = key.strip_prefix("files/") {
                ensure!(safe(rel), "invalid archive path");
                zip.start_file(rel, SimpleFileOptions::default().large_file(true))?;
                std::io::copy(&mut input.by_name(key)?, &mut zip)?;
                count += 1;
            }
        }
        zip.finish()?.sync_all()?;
        temp.persist_noclobber(to)?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_round_trip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("src");
        fs::create_dir(&dir)?;
        git(&dir, &["init", "-q"])?;
        fs::write(dir.join("hello"), "base")?;
        fs::write(dir.join("gone"), "removed")?;
        git(&dir, &["add", "."])?;
        git(
            &dir,
            &[
                "-c",
                "user.name=ADP",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "initial",
            ],
        )?;
        fs::write(dir.join("hello"), "staged")?;
        git(&dir, &["add", "hello"])?;
        fs::write(dir.join("hello"), "unstaged")?;
        fs::remove_file(dir.join("gone"))?;
        fs::write(dir.join("新建.txt"), "untracked")?;
        fs::write(dir.join(".env"), "private")?;
        let dest = tmp.path().join("restore");
        let z = tmp.path().join("project.zip");
        fs::write(dir.join(".gitignore"), "ignored.*\n")?;
        fs::write(dir.join("ignored.doc"), "required")?;
        fs::write(dir.join("ignored.tmp"), "skip")?;
        assert!(pack_with(&dir, &z, &[".env".into()]).is_err());
        assert!(pack_with(&dir, &z, &["../other".into()]).is_err());
        pack_with(&dir, &z, &["ignored.doc".into()])?;
        unpack(&z, &dest)?;
        assert_eq!(
            git(&dest, &["branch", "--show-current"])?,
            git(&dir, &["branch", "--show-current"])?
        );
        assert!(dest.join("ignored.doc").exists());
        assert!(!dest.join("ignored.tmp").exists());
        assert_eq!(fs::read_to_string(dest.join("hello"))?, "unstaged");
        assert_eq!(git(&dest, &["show", ":hello"])?, b"staged");
        assert!(!dest.join("gone").exists());
        assert!(!dest.join(".env").exists());
        assert!(dest.join("新建.txt").exists());
        assert!(unpack(&z, &dest).is_err());
        Ok(())
    }
}
