//! Signed whole-tree versions reference immutable age objects by random
//! name, digest and slice. Unchanged small files keep their old references.
use super::*;
use crypto::Keys;
use std::{
    collections::BTreeSet,
    io::{self, Read},
};
pub(super) const GROUP: u64 = 32 * MIB;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Blob {
    pub bytes: u64,
    pub digest: String,
}
impl Blob {
    pub fn of(path: &Path) -> Result<Self> {
        Ok(Self {
            bytes: fs::metadata(path)?.len(),
            digest: hash_file(path)?,
        })
    }
    pub fn matches(&self, item: &Entry) -> bool {
        !item.dir && self.bytes == item.bytes && item.digest == self.digest
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Piece {
    object: String,
    start: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Manifest {
    format: u16,
    pub id: String,
    pub binding: String,
    pub parent: String,
    pub parent_hash: String,
    #[serde(default)]
    pub other_heads: BTreeMap<String, String>,
    pub origin: String,
    pub created: i64,
    pub application: String,
    pub files: Tree,
    pub objects: BTreeMap<String, Blob>,
    parts: BTreeMap<String, Piece>,
}
pub(super) fn object_id(name: &str) -> Result<&str> {
    let id = name
        .strip_suffix(".commit.age")
        .or_else(|| name.strip_suffix(".age"))
        .context("unexpected version object")?;
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == id,
        "invalid version object name"
    );
    Ok(id)
}
pub(super) fn content_equal(a: &Tree, b: &Tree) -> bool {
    a.len() == b.len() && a.iter().all(|(n, x)| b.get(n).is_some_and(|y| x.same(y)))
}
impl Manifest {
    pub fn validate(&self, keys: &Keys, id: &str) -> Result<()> {
        ensure!(
            self.format == 1 && self.id == id && self.binding == keys.binding,
            "wrong signed version"
        );
        uuid::Uuid::parse_str(id)?;
        if !self.parent.is_empty() {
            ensure!(
                self.parent != self.id && self.parent_hash.len() == 64,
                "invalid version ancestry"
            );
            uuid::Uuid::parse_str(&self.parent)?;
        }
        let mut names = BTreeSet::new();
        let mut objects = BTreeSet::new();
        for (name, e) in &self.files {
            relative(name)?;
            ensure!(names.insert(lower(name)), "case collision in version");
            if let Some((parent, _)) = name.rsplit_once('/') {
                ensure!(
                    self.files.get(parent).is_some_and(|v| v.dir),
                    "missing parent directory"
                );
            }
            if e.dir {
                ensure!(
                    !self.parts.contains_key(name),
                    "directory assigned file data"
                );
                continue;
            }
            let piece = self.parts.get(name).context("missing file object")?;
            let obj = self.objects.get(&piece.object).context("unknown object")?;
            object_id(&piece.object)?;
            ensure!(
                !piece.object.ends_with(".commit.age")
                    && piece.start <= obj.bytes
                    && e.bytes <= obj.bytes - piece.start,
                "invalid encrypted object range"
            );
            objects.insert(&piece.object);
        }
        ensure!(
            objects.len() == self.objects.len()
                && self.parts.len() == self.files.values().filter(|v| !v.dir).count(),
            "unused object references"
        );
        Ok(())
    }
    pub fn build(
        b: &Binding,
        keys: &Keys,
        dir: &Path,
        tree: Tree,
        prior: Option<(&Self, &str)>,
    ) -> Result<Self> {
        let mut m = Self {
            format: 1,
            id: uuid(),
            binding: b.id.clone(),
            origin: stable(&b.identity),
            parent: prior.map(|(p, _)| p.id.clone()).unwrap_or_default(),
            parent_hash: prior.map(|(_, h)| h.to_owned()).unwrap_or_default(),
            other_heads: BTreeMap::new(),
            application: b.app_version.clone(),
            created: now(),
            files: tree,
            objects: BTreeMap::new(),
            parts: BTreeMap::new(),
        };
        let mut batch = vec![];
        let mut total = 0;
        let mut groups = vec![];
        for (name, e) in &m.files {
            if e.dir {
                continue;
            }
            if let Some((p, _)) =
                prior.filter(|(p, _)| p.files.get(name).is_some_and(|old| old.same(e)))
            {
                let piece = &p.parts[name];
                m.objects
                    .insert(piece.object.clone(), p.objects[&piece.object].clone());
                m.parts.insert(name.clone(), piece.clone());
                continue;
            }
            if !batch.is_empty() && (total + e.bytes > GROUP || batch.len() >= 2048) {
                groups.push(std::mem::take(&mut batch));
                total = 0;
            }
            batch.push(name);
            total += e.bytes;
        }
        if !batch.is_empty() {
            groups.push(batch);
        }
        for group in groups {
            let object = format!("{}.age", uuid());
            let path = dir.join(&object);
            keys.encrypt(&path, |w| {
                let mut pos = 0;
                for name in group {
                    let e = &m.files[name];
                    m.parts.insert(
                        name.clone(),
                        Piece {
                            object: object.clone(),
                            start: pos,
                        },
                    );
                    let mut file = fs::File::open(local::file(b, name)?)?;
                    let mut digest = <sha2::Sha256 as sha2::Digest>::new();
                    let mut buf = [0u8; 64 * 1024];
                    let mut written = 0;
                    loop {
                        let len = file.read(&mut buf)?;
                        #[cfg(test)]
                        if written == 0 && len > 0 {
                            super::tests::interrupt_chunk(b, name)?;
                        }
                        if len == 0 {
                            break;
                        }
                        sha2::Digest::update(&mut digest, &buf[..len]);
                        w.write_all(&buf[..len])?;
                        written += len as u64;
                    }
                    ensure!(
                        written == e.bytes
                            && sha2::Digest::finalize(digest)
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>()
                                == e.digest,
                        "application changed during encryption"
                    );
                    pos += written;
                }
                Ok(())
            })?;
            m.objects.insert(object, Blob::of(&path)?);
        }
        m.validate(keys, &m.id)?;
        Ok(m)
    }
    pub fn commit(&self) -> String {
        format!("{}.commit.age", self.id)
    }
    pub fn restore(&self, keys: &Keys, dir: &Path, root: &Path) -> Result<()> {
        self.validate(keys, &self.id)?;
        let mut objects: BTreeMap<&str, Vec<(u64, &str)>> = BTreeMap::new();
        for (name, item) in &self.files {
            if item.dir {
                fs::create_dir(root.join(name))?;
            } else {
                let piece = &self.parts[name];
                objects
                    .entry(&piece.object)
                    .or_default()
                    .push((piece.start, name));
            }
        }
        for (object, mut parts) in objects {
            let path = dir.join(object);
            ensure!(
                Blob::of(&path)? == self.objects[object],
                "encrypted package changed"
            );
            let mut stream = keys.stream(&path)?;
            parts.sort_by_key(|&(offset, name)| (offset, self.files[name].bytes));
            let mut pos = 0;
            for (offset, name) in parts {
                ensure!(offset >= pos, "overlapping encrypted ranges");
                let skip = offset - pos;
                ensure!(
                    io::copy(&mut stream.by_ref().take(skip), &mut io::sink())? == skip,
                    "truncated package"
                );
                let output = root.join(name);
                let mut file = fs::File::create_new(&output)?;
                let size = self.files[name].bytes;
                ensure!(
                    io::copy(&mut stream.by_ref().take(size), &mut file)? == size,
                    "incomplete file"
                );
                file.sync_all()?;
                drop(file);
                ensure!(
                    hash_file(&output)? == self.files[name].digest,
                    "restored file checksum mismatch"
                );
                pos = offset + size;
            }
            // age authenticates the final chunk even when later members of
            // this package have been superseded in the selected version.
            io::copy(&mut stream, &mut io::sink())?;
        }
        Ok(())
    }
    pub fn restore_attributes(&self, root: &Path) -> Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
        };
        for (name, e) in self.files.iter().rev() {
            let path = root.join(name);
            let stamp = e.modified - 116_444_736_000_000_000;
            let value = filetime::FileTime::from_unix_time(
                stamp.div_euclid(10_000_000),
                stamp.rem_euclid(10_000_000) as u32 * 100,
            );
            filetime::set_file_mtime(&path, value)?;
            let attrs = e.attributes
                & (FILE_ATTRIBUTE_READONLY
                    | FILE_ATTRIBUTE_HIDDEN
                    | FILE_ATTRIBUTE_SYSTEM
                    | FILE_ATTRIBUTE_ARCHIVE);
            let wide = local::wide(&path);
            // SAFETY: a verified child of an owner-only new folder.
            if unsafe {
                SetFileAttributesW(
                    wide.as_ptr(),
                    if attrs == 0 {
                        FILE_ATTRIBUTE_NORMAL
                    } else {
                        attrs
                    },
                )
            } == 0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
}
