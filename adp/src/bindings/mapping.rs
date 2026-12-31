//! Reversible NTFS junctions. The substitute name uses the mounted WinFsp
//! device instance, never a drive letter which another volume can inherit.
use super::*;
use state::Agent;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use windows_sys::Win32::{
    Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, QueryDosDeviceW,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT},
        SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
    },
};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Link {
    pub target: String,
    pub backup: PathBuf,
    pub before: Option<PathBuf>,
    pub new: Option<PathBuf>,
}

fn device(cfg: &Config, cloud: &str) -> Result<String> {
    ensure!(cfg.mount_type == "disk", "mapping requires a fixed volume");
    arke_adp_client::verify_volume(cfg.letter, &cfg.pool)?;
    let name = local::wide(Path::new(&format!("{}:", cfg.letter)));
    let mut out = [0u16; 1024];
    // SAFETY: the name is terminated and out has the given length.
    if unsafe { QueryDosDeviceW(name.as_ptr(), out.as_mut_ptr(), out.len() as u32) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let prefix = String::from_utf16(
        &out[..out
            .iter()
            .position(|&v| v == 0)
            .context("invalid device path")?],
    )?;
    let guid = prefix
        .strip_prefix(r"\Device\Volume{")
        .and_then(|v| v.strip_suffix('}'))
        .context("not a WinFsp volume device")?;
    uuid::Uuid::parse_str(guid)?;
    arke_adp_client::verify_volume(cfg.letter, &cfg.pool)?;
    Ok(format!(
        r"\??\GLOBALROOT{prefix}{}",
        cloud.replace('/', r"\")
    ))
}
fn ioctl(path: &Path, code: u32, input: &[u8], out: &mut [u8]) -> Result<usize> {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(code == FSCTL_SET_REPARSE_POINT)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut count = 0;
    // SAFETY: no overlapped I/O, exactly the supplied slice lengths are used.
    if unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut count,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(count as usize)
}
#[test]
fn a_nested_junction_is_rejected_without_following_its_target() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("source");
    let outside = temp.path().join("separate");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    fs::write(outside.join("foreign"), b"untouched")?;
    let link = root.join("do-not-follow");
    for dest in [&root, &outside] {
        let name = dest.to_str().unwrap();
        junction(&link, &format!(r"\??\{name}"), name)?;
        let error = local::scan(&root, &Tree::new(), true, Mode::Sync).unwrap_err();
        assert!(error.to_string().contains("unsupported link"));
        assert!(local::plain(&link).is_err());
        fs::remove_dir(&link)?;
    }
    assert_eq!(fs::read(outside.join("foreign"))?, b"untouched");
    Ok(())
}

fn junction(path: &Path, target: &str, display: &str) -> Result<()> {
    let sub: Vec<_> = target.encode_utf16().collect();
    let label: Vec<_> = display.encode_utf16().collect();
    let length = 12 + 2 * (sub.len() + label.len());
    ensure!(length + 8 <= 16384, "junction path is too long");
    // REPARSE_DATA_BUFFER.MountPointReparseBuffer. Offsets/lengths are
    // byte counts, excluding each UTF-16 string's terminating zero.
    let mut data = Vec::with_capacity(length + 8);
    data.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for n in [
        length,
        0,
        0,
        sub.len() * 2,
        sub.len() * 2 + 2,
        label.len() * 2,
    ] {
        data.extend_from_slice(&(n as u16).to_le_bytes());
    }
    for v in sub.into_iter().chain([0]).chain(label).chain([0]) {
        data.extend_from_slice(&v.to_le_bytes());
    }
    fs::create_dir(path)?;
    ioctl(path, FSCTL_SET_REPARSE_POINT, &data, &mut [])?;
    check(path, target)?;
    ensure!(
        path.is_dir(),
        "cannot open the verified fixed volume junction"
    );
    Ok(())
}
fn check(path: &Path, target: &str) -> Result<()> {
    let mut out = [0u8; 16384];
    let len = ioctl(path, FSCTL_GET_REPARSE_POINT, &[], &mut out)?;
    ensure!(
        len >= 16 && out[..4] == IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes(),
        "not the original junction"
    );
    let start = 16 + u16::from_le_bytes([out[8], out[9]]) as usize;
    let end = start + u16::from_le_bytes([out[10], out[11]]) as usize;
    ensure!(
        end <= len
            && out[start..end]
                .iter()
                .copied()
                .eq(target.encode_utf16().flat_map(u16::to_le_bytes)),
        "junction target changed outside Drive Pool"
    );
    Ok(())
}
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn swap(from: &Path, replacement: &Path, backup: &Path) -> Result<()> {
    local::move_new(from, backup).context("close the application using this folder")?;
    if let Err(e) = local::move_new(replacement, from) {
        local::move_new(backup, from)
            .context("recover the original folder from the recorded backup")?;
        return Err(e);
    }
    Ok(())
}
fn equivalent(a: &Tree, b: &Tree) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(name, v)| b.get(name).is_some_and(|e| e.same(v)))
}
impl Agent<'_> {
    pub fn map(&self, b: &mut Binding, local: &Tree) -> Result<()> {
        let target = device(&self.cfg, &b.cloud)?;
        self.peer.call("binding.pin", &b.remote())?;
        let history = local::history(b)?;
        let tmp = tempfile::tempdir_in(&history)?;
        let path = tmp.path().join("mapping");
        junction(&path, &target, &self.cfg.windows_path(&b.cloud))?;
        let actual = local::scan(&path, &Tree::new(), true, Mode::Mapping)?;
        ensure!(
            equivalent(local, &actual),
            "pinned contents differ from the local folder"
        );
        local::verify_root(b)?;
        ensure!(
            local == &local::scan(&b.local, &Tree::new(), true, Mode::Mapping)?,
            "local folder changed while pinning"
        );
        ensure!(device(&self.cfg, &b.cloud)? == target, "volume changed");
        let backup = history.join(uuid());
        b.mapped = Some(Link {
            target,
            backup: backup.clone(),
            before: Some(backup.clone()),
            new: Some(path.clone()),
        });
        self.save(b)?;
        swap(&b.local, &path, &backup)?;
        self.commit_link(b)
    }
    fn commit_link(&self, b: &mut Binding) -> Result<()> {
        let link = b.mapped.as_mut().unwrap();
        check(&b.local, &link.target)?;
        link.before = None;
        link.new = None;
        let backup = link.backup.clone();
        b.success("mapped", json!({"backup":backup,"pending":0}));
        self.save(b)
    }
    pub fn check_mapping(&self, b: &mut Binding) -> Result<()> {
        let link = b.mapped.as_ref().unwrap().clone();
        if let (Some(previous), Some(next)) = (&link.before, &link.new) {
            if !exists(&b.local)? && exists(previous)? {
                local::move_new(previous, &b.local)?;
            }
            if !exists(previous)? {
                if *previous == link.backup {
                    local::verify_root(b)?;
                    b.mapped = None;
                    b.phase = "queued".into();
                    return self.save(b);
                }
                let old =
                    serde_json::from_slice::<Link>(&fs::read(next.with_extension("previous"))?)?;
                check(&b.local, &old.target)?;
                b.mapped = Some(old);
                return self.save(b);
            }
            if link.target.is_empty() {
                ensure!(
                    local::inspect(&b.local, false)?.id == b.identity,
                    "restored folder changed"
                );
                b.mapped = None;
                b.paused = true;
                b.set("restored", json!({"backup":link.backup}));
                return self.save(b);
            }
            return self.commit_link(b);
        }
        check(&b.local, &link.target)?;
        let cloud = catalog(self.peer, &b.remote())?;
        ensure!(cloud.root == b.node, "cloud folder changed");
        b.cloud = cloud.path;
        let next = device(&self.cfg, &b.cloud)?;
        if next == link.target {
            ensure!(b.local.is_dir(), "mapped drive is unavailable");
            b.set(
                "mapped",
                json!({"backup":link.backup,"pending":cloud.pending}),
            );
            return Ok(());
        }
        let history = local::history(b)?;
        let pending = history.join(uuid());
        let old = history.join(uuid());
        junction(&pending, &next, &self.cfg.windows_path(&b.cloud))?;
        fs::write(
            pending.with_extension("previous"),
            serde_json::to_vec(&link)?,
        )?;
        b.mapped = Some(Link {
            target: next,
            backup: link.backup,
            before: Some(old.clone()),
            new: Some(pending.clone()),
        });
        self.save(b)?;
        swap(&b.local, &pending, &old)?;
        self.commit_link(b)?;
        fs::remove_dir(old)?;
        fs::remove_file(pending.with_extension("previous"))?;
        Ok(())
    }
    pub fn unmap(&self, b: &mut Binding) -> Result<()> {
        self.restore_on_volume(b, |path| fs2::available_space(path))
    }
    pub(super) fn restore_on_volume(
        &self,
        b: &mut Binding,
        available: impl FnOnce(&Path) -> std::io::Result<u64>,
    ) -> Result<()> {
        self.check_mapping(b)?;
        let Some(link) = b.mapped.clone() else {
            return Ok(());
        };
        let cloud = catalog(self.peer, &b.remote())?;
        ensure!(
            cloud.pending == 0 && cloud.unavailable.is_empty() && cloud.members == b.members,
            "wait for a complete cloud folder"
        );
        let history = local::history(b)?;
        let tmp = tempfile::tempdir_in(&history)?;
        let path = tmp.path().join("restore");
        fs::create_dir(&path)?;
        let files = local::scan(&b.local, &Tree::new(), true, Mode::Mapping)?;
        ensure!(
            available(&path)? >= files.values().map(|e| e.bytes).sum::<u64>(),
            "not enough local space"
        );
        for (name, e) in &files {
            let dest = path.join(relative(name)?);
            if e.dir {
                fs::create_dir(&dest)?;
            } else {
                fs::copy(b.local.join(name), &dest)?;
                fs::OpenOptions::new().write(true).open(dest)?.sync_all()?;
            }
        }
        let copy = local::scan(&path, &Tree::new(), true, Mode::Mapping)?;
        ensure!(
            equivalent(&copy, &files)
                && files == local::scan(&b.local, &Tree::new(), true, Mode::Mapping)?,
            "mapped files changed during copy"
        );
        let current = catalog(self.peer, &b.remote())?;
        ensure!(
            cloud.items == current.items && current.pending == 0,
            "cloud folder changed during copy"
        );
        check(&b.local, &link.target)?;
        let old = history.join(uuid());
        let pending = history.join(uuid());
        local::move_new(&path, &pending)?;
        fs::write(
            pending.with_extension("previous"),
            serde_json::to_vec(&link)?,
        )?;
        b.identity = local::inspect(&pending, false)?.id;
        b.mapped = Some(Link {
            target: String::new(),
            backup: link.backup.clone(),
            before: Some(old.clone()),
            new: Some(pending.clone()),
        });
        self.save(b)?;
        swap(&b.local, &pending, &old)?;
        b.mapped = None;
        b.paused = true;
        b.set("restored", json!({"backup":link.backup}));
        self.save(b)?;
        fs::remove_dir(old)?;
        fs::remove_file(pending.with_extension("previous"))?;
        Ok(())
    }
}
