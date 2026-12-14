//! Per-user filesystem operations. Never follow an unselected reparse point.
use super::*;
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetDriveTypeW, GetFileInformationByHandle,
    MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

pub(super) fn wide(p: &Path) -> Vec<u16> {
    let mut wide: Vec<_> = p.as_os_str().encode_wide().chain([0]).collect();
    // The direct Win32 move, replacement and attribute APIs do not receive
    // std::fs's automatic path conversion. Use the prefix only for absolute
    // drive paths. In particular, QueryDosDeviceW expects a bare drive name.
    if wide.len() >= 260
        && p.is_absolute()
        && matches!(p.components().next(), Some(std::path::Component::Prefix(c)) if matches!(c.kind(), std::path::Prefix::Disk(_)))
    {
        for unit in &mut wide {
            if *unit == u16::from(b'/') {
                *unit = u16::from(b'\\');
            }
        }
        wide.splice(..0, r"\\?\".encode_utf16());
    }
    wide
}
pub(super) fn move_new(from: &Path, to: &Path) -> Result<()> {
    let (a, b) = (wide(from), wide(to));
    // SAFETY: both paths are terminated for the duration of the call. Never
    // request replacement or a cross-volume copy.
    if unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub(super) fn overlaps(a: &Path, b: &Path) -> bool {
    // A path returned by canonicalize and a path chosen by the user may
    // identify the same local directory with different Windows prefixes.
    let normalized = |p: &Path| {
        PathBuf::from(
            p.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_lowercase(),
        )
    };
    let (a, b) = (normalized(a), normalized(b));
    a.starts_with(&b) || b.starts_with(&a)
}
pub(super) fn plain(p: &Path) -> Result<()> {
    for part in p.ancestors() {
        if part.try_exists()? {
            ensure!(
                fs::symlink_metadata(part)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "junctions and symlinks must be selected separately"
            );
        }
    }
    Ok(())
}
pub(super) fn root(p: &Path, cfg: &Config, excluded: &[&Path]) -> Result<PathBuf> {
    checked(p, cfg, excluded, false)
}
pub(super) fn checked(
    p: &Path,
    cfg: &Config,
    excluded: &[&Path],
    new_folder: bool,
) -> Result<PathBuf> {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = p.components().next() else {
        bail!("choose an absolute local folder");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        bail!("select a fixed local drive");
    };
    ensure!(
        p.is_absolute()
            && p.file_name().is_some()
            && !p.components().any(|c| matches!(c, Component::ParentDir))
            && char::from(letter).to_ascii_uppercase() != cfg.letter,
        "choose a local folder outside the pool"
    );
    let drive = wide(p.ancestors().last().context("missing volume")?);
    // SAFETY: a terminated drive root.
    ensure!(
        unsafe { GetDriveTypeW(drive.as_ptr()) } == 3,
        "a fixed local drive is required"
    );
    let mut format = [0u16; 32];
    // SAFETY: the drive is terminated and format has space for 32 code units.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW(
            drive.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            format.as_mut_ptr(),
            format.len() as u32,
        )
    };
    ensure!(
        ok != 0 && format.starts_with(&[78, 84, 70, 83, 0]),
        "choose a local NTFS folder"
    );
    plain(p)?;
    let existing = if new_folder {
        p.parent().context("choose a new subfolder")?
    } else {
        p
    };
    ensure!(existing.is_dir(), "local folder unavailable");
    let normal = fs::canonicalize(existing)?;
    let mut normalized = PathBuf::from(normal.to_string_lossy().trim_start_matches(r"\\?\"));
    if new_folder {
        normalized.push(p.file_name().unwrap());
    }
    for private in excluded.iter().copied().chain([cfg.cache.as_path()]) {
        ensure!(
            !overlaps(&normalized, private),
            "overlap with application state or another binding"
        );
    }
    Ok(normalized)
}
pub(super) fn inspect(path: &Path, hash: bool) -> Result<Entry> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    if hash {
        options.share_mode(FILE_SHARE_READ);
    } else {
        options.access_mode(windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES);
    }
    let file = options.open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: valid open file handle and writable output structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let meta = file.metadata()?;
    ensure!(
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && (meta.is_file() || meta.is_dir()),
        "unsupported link or special file"
    );
    let digest = if hash && meta.is_file() {
        hash_file(path)?
    } else {
        String::new()
    };
    Ok(Entry {
        id: format!(
            "{:08x}-{:08x}{:08x}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
        ),
        dir: meta.is_dir(),
        bytes: if meta.is_dir() { 0 } else { meta.len() },
        modified: meta.last_write_time() as i64,
        digest,
        attributes: meta.file_attributes(),
        ..Default::default()
    })
}
pub(super) fn verify_root(b: &Binding) -> Result<()> {
    let root = inspect(&b.local, false)?;
    ensure!(
        root.dir && root.id == b.identity,
        "local root unavailable or replaced"
    );
    Ok(())
}
pub(super) fn file(b: &Binding, name: &str) -> Result<PathBuf> {
    let dest = b.local.join(relative(name)?);
    plain(&dest)?;
    Ok(dest)
}
fn is_profile(name: &str) -> bool {
    name.eq_ignore_ascii_case(".hanako") || name.eq_ignore_ascii_case(".hanako-cn")
}

pub(super) fn scan(root: &Path, prior: &Tree, contents: bool, mode: Mode) -> Result<Tree> {
    ensure!(
        mode == Mode::Hana
            || !root
                .components()
                .any(|c| c.as_os_str().to_str().is_some_and(is_profile)),
        "use encrypted Hana-CN versions for this folder"
    );
    let mut stack = vec![(root.to_owned(), String::new())];
    let mut all = Tree::new();
    let mut keys = std::collections::HashSet::new();
    while let Some((base, prefix)) = stack.pop() {
        for file in fs::read_dir(&base)? {
            let file = file?;
            let name = file
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("non-Unicode Windows name"))?;
            ensure!(valid(&name), "unsupported Windows name");
            if mode == Mode::Sync && name.starts_with("~$") && !file.file_type()?.is_dir() {
                continue; // Office owner files never contain the document body.
            }
            ensure!(
                mode == Mode::Hana || !is_profile(&name),
                "choose the Hana-CN version profile separately"
            );
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            ensure!(keys.insert(lower(&path)), "case-colliding local paths");
            let mut e = inspect(&file.path(), false)?;
            if e.dir {
                stack.push((file.path(), path.clone()));
            } else if contents {
                if let Some(old) = prior.get(&path).filter(|v| {
                    v.id == e.id
                        && v.modified == e.modified
                        && v.bytes == e.bytes
                        && !v.digest.is_empty()
                }) {
                    e.digest.clone_from(&old.digest);
                } else {
                    e = inspect(&file.path(), true)?;
                }
            }
            all.insert(path, e);
        }
    }
    Ok(all)
}
pub(super) fn matches(path: &Path, expected: &Entry) -> Result<()> {
    let e = inspect(path, !expected.dir)?;
    ensure!(
        e.id == expected.id && e.same(expected),
        "local file changed before delivery"
    );
    Ok(())
}
pub(super) fn history(b: &Binding) -> Result<PathBuf> {
    let dir = b
        .local
        .parent()
        .context("missing parent")?
        .join(format!(".adp-history-{}", b.id));
    if !dir.try_exists()? {
        fs::create_dir(&dir)?;
        security::restrict(&dir, None)?;
    }
    plain(&dir)?;
    Ok(dir)
}
pub(super) fn retire(b: &Binding, name: &str, item: &Entry, op: &str) -> Result<PathBuf> {
    let from = file(b, name)?;
    matches(&from, item)?;
    if item.dir {
        ensure!(
            from.read_dir()?.next().is_none(),
            "local directory still contains files"
        );
    }
    let dest = history(b)?.join(op).join(name);
    fs::create_dir_all(dest.parent().context("missing history folder")?)?;
    plain(&dest)?;
    move_new(&from, &dest)?;
    Ok(dest)
}
pub(super) fn receive(
    peer: &dyn Peer,
    b: &Binding,
    name: &str,
    remote: &Entry,
    expected: Option<&Entry>,
    op: &str,
) -> Result<()> {
    let target = file(b, name)?;
    if remote.dir {
        fs::create_dir(target)?;
        return Ok(());
    }
    let dir = target.parent().context("missing local parent")?;
    ensure!(
        fs2::available_space(dir)? >= remote.bytes,
        "not enough local space"
    );
    let work = tempfile::tempdir_in(history(b)?)?;
    let staged = work.path().join("verified");
    tasks::fetch(peer, b, name, remote, &staged)?;
    verify_root(b)?;
    if let Some(previous) = expected {
        matches(&target, previous)?;
        let old = history(b)?.join(op).join(name);
        fs::create_dir_all(old.parent().context("missing backup directory")?)?;
        plain(&old)?;
        // ReplaceFile preserves the previous version in the same operation.
        use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
        let (dst, src, backup) = (wide(&target), wide(&staged), wide(&old));
        // SAFETY: all path strings remain terminated, unused arguments are null.
        if unsafe {
            ReplaceFileW(
                dst.as_ptr(),
                src.as_ptr(),
                backup.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    } else {
        move_new(&staged, &target)?;
    }
    Ok(())
}
