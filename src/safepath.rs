//! Removing what handfree manages, and only that: a path is taken apart from a trusted root one name at a time,
//! and no symbolic link (or Windows reparse point) on the way is followed. FreeHand's `safepath.py`.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// The path is not, without following links, a real entry under its root.
#[derive(Debug)]
pub struct OutsideRoot(pub String);

impl std::fmt::Display for OutsideRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutsideRoot {}

pub type Result<T> = std::result::Result<T, OutsideRoot>;

fn outside(message: impl Into<String>) -> OutsideRoot {
    OutsideRoot(message.into())
}

/// Whether this entry is a link (a symlink, or on Windows a junction/reparse point) rather than a real entry.
pub(crate) fn is_link(info: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        info.file_type().is_symlink() || info.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        info.file_type().is_symlink()
    }
}

/// Whether `path` itself is a symbolic link (or on Windows a junction / reparse point), without following it.
pub(crate) fn is_link_path(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|info| is_link(&info))
}

/// An absolute, lexically cleaned path: `.` and `..` are resolved as text, without touching the filesystem.
fn absolute(path: &Path) -> PathBuf {
    let raw = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for part in raw.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` when it lies under `root` through real directories only (neither `root` nor any folder between them is
/// a link). The last name itself may be anything; it is not followed. Fails with `OutsideRoot` otherwise.
pub fn check_within(root: &Path, path: &Path, allow_root: bool) -> Result<PathBuf> {
    let given = absolute(root);
    let target = absolute(path);
    let root_real = fs::canonicalize(&given)
        .map_err(|_| outside(format!("{} is not a directory", given.display())))?;
    if !fs::metadata(&root_real).is_ok_and(|m| m.is_dir()) {
        return Err(outside(format!(
            "{} is not a directory",
            root_real.display()
        )));
    }
    let relative = target
        .strip_prefix(&given)
        .or_else(|_| target.strip_prefix(&root_real))
        .map_err(|_| outside(format!("{} is outside {}", path.display(), root.display())))?
        .to_path_buf();
    if relative.as_os_str().is_empty() && !allow_root {
        return Err(outside(format!("{} is the root itself", path.display())));
    }
    for part in relative.components() {
        if !matches!(part, Component::Normal(_)) {
            return Err(outside(format!(
                "{} is not a plain path under {}",
                path.display(),
                root.display()
            )));
        }
    }
    let parts: Vec<_> = relative.components().collect();
    let mut current = root_real.clone();
    if parts.len() > 1 {
        for part in &parts[..parts.len() - 1] {
            current.push(part.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(info) => {
                    if is_link(&info) || !info.is_dir() {
                        return Err(outside(format!(
                            "{} is a link or not a directory",
                            current.display()
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(outside(format!("{}: {e}", current.display()))),
            }
        }
    }
    Ok(root_real.join(relative))
}

/// Creates the missing folders above `path`, below `root`, refusing any link on the way.
pub fn make_parents(root: &Path, path: &Path) -> Result<()> {
    let path = check_within(root, path, false)?;
    let real = fs::canonicalize(root).map_err(|e| outside(format!("{}: {e}", root.display())))?;
    let relative = path.strip_prefix(&real).unwrap_or(&path);
    let parts: Vec<_> = relative.components().collect();
    let mut current = real.clone();
    if parts.len() > 1 {
        for part in &parts[..parts.len() - 1] {
            current.push(part.as_os_str());
            match fs::create_dir(&current) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let info = fs::symlink_metadata(&current)
                        .map_err(|e| outside(format!("{}: {e}", current.display())))?;
                    if is_link(&info) || !info.is_dir() {
                        return Err(outside(format!(
                            "{} is a link or not a directory",
                            current.display()
                        )));
                    }
                }
                Err(e) => {
                    return Err(outside(format!("cannot create {}: {e}", current.display())));
                }
            }
        }
    }
    Ok(())
}

/// Writes `path` under `root` as a new regular file. A link is replaced, not written through. An ordinary file
/// is written in place, keeping its ACL and extended metadata; a file with more than one hard link is replaced
/// through a temporary file, so a hard link outside the root cannot be changed through the in-root name.
pub fn write_bytes(root: &Path, path: &Path, data: &[u8]) -> Result<()> {
    make_parents(root, path)?;
    let path = check_within(root, path, false)?;
    let existing = match fs::symlink_metadata(&path) {
        Ok(info) if is_link(&info) || !info.is_file() => {
            remove(root, &path)?;
            None
        }
        Ok(info) => Some(info),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(outside(format!("cannot inspect {}: {e}", path.display()))),
    };
    if existing
        .as_ref()
        .is_none_or(|info| !multiple_links(&path, info))
    {
        return write_direct(&path, data)
            .map_err(|e| outside(format!("cannot write {}: {e}", path.display())));
    }
    replace_multiply_linked(&path, data)
        .map_err(|e| outside(format!("cannot write {}: {e}", path.display())))
}

#[cfg(unix)]
fn multiple_links(_path: &Path, info: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    info.nlink() > 1
}

#[cfg(not(unix))]
fn multiple_links(path: &Path, _info: &fs::Metadata) -> bool {
    // If the count cannot be read, replace through a temporary file: the safe direction for a hard-link question.
    fs::File::open(path)
        .ok()
        .and_then(|file| crate::platform::link_count(&file).ok())
        .is_none_or(|links| links > 1)
}

/// Opens a path without following a link on its last name, writes `data`, and checks the opened file again: a
/// hard link created between the metadata check and the open is refused rather than written through.
fn write_direct(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    // Do not truncate on open: a hard link added between the metadata check and here must be refused before a
    // single byte of the existing file is lost. Truncate only after the opened file passes every check.
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let opened = file.metadata()?;
    if is_link(&opened) || !opened.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the path changed into a link or a non-file while it was being written",
        ));
    }
    if crate::platform::link_count(&file)? > 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the file gained another hard link while it was being written",
        ));
    }
    // Every check passed; now it is safe to discard the old contents.
    file.set_len(0)?;
    file.write_all(data)
}

/// The replacement path for a file with more than one hard link: the new inode gets the old permissions, and the
/// other names of the old inode keep their old bytes.
fn replace_multiply_linked(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent folder"))?;
    let mut made: Option<(PathBuf, fs::File)> = None;
    for _ in 0..16 {
        let tmp = parent.join(format!(
            ".handfree-write-{}-{}",
            std::process::id(),
            crate::home::random_hex(8)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => {
                made = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let Some((tmp, mut file)) = made else {
        return Err(std::io::Error::other("could not create a temporary file"));
    };
    let finish = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.flush()?;
        if let Ok(info) = fs::metadata(path) {
            fs::set_permissions(&tmp, info.permissions())?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = finish {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn remove_entry(path: &Path, info: &fs::Metadata) -> Result<()> {
    if is_link(info) {
        // On Windows a directory symlink or junction is removed with remove_dir; a file link with remove_file.
        if fs::remove_file(path).is_ok() {
            return Ok(());
        }
        fs::remove_dir(path)
            .map_err(|e| outside(format!("cannot remove {}: {e}", path.display())))?;
    } else if info.is_dir() {
        fs::remove_dir(path)
            .map_err(|e| outside(format!("cannot remove {}: {e}", path.display())))?;
    } else {
        fs::remove_file(path)
            .map_err(|e| outside(format!("cannot remove {}: {e}", path.display())))?;
    }
    Ok(())
}

fn remove_tree(dir: &Path) -> Result<()> {
    let entries =
        fs::read_dir(dir).map_err(|e| outside(format!("cannot read {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| outside(format!("cannot read {}: {e}", dir.display())))?;
        let path = entry.path();
        let info = fs::symlink_metadata(&path)
            .map_err(|e| outside(format!("cannot inspect {}: {e}", path.display())))?;
        if info.is_dir() && !is_link(&info) {
            remove_tree(&path)?;
        } else {
            remove_entry(&path, &info)?;
        }
    }
    fs::remove_dir(dir).map_err(|e| outside(format!("cannot remove {}: {e}", dir.display())))?;
    Ok(())
}

/// Removes `path` (a file, a link, or a whole directory tree) when `check_within(root, path)` allows it. A link is
/// removed itself, never what it points to; inside a tree nothing is followed.
pub fn remove(root: &Path, path: &Path) -> Result<()> {
    let path = check_within(root, path, false)?;
    let info = match fs::symlink_metadata(&path) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(outside(format!("{}: {e}", path.display()))),
    };
    if info.is_dir() && !is_link(&info) {
        remove_tree(&path)
    } else {
        remove_entry(&path, &info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "handfree-safepath-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn check_within_accepts_a_plain_path_and_refuses_escapes() {
        let root = scratch();
        let inside = root.join("a/b.txt");
        assert!(check_within(&root, &inside, false).is_ok());
        assert!(check_within(&root, &root.join("../outside"), false).is_err());
        assert!(check_within(&root, &root, false).is_err());
        assert!(check_within(&root, &root, true).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_on_the_way_is_refused_and_remove_takes_only_the_link() {
        use std::os::unix::fs::symlink;
        let root = scratch();
        let outside = scratch();
        let target = outside.join("kept.txt");
        fs::write(&target, b"keep").unwrap();
        symlink(&outside, root.join("link")).unwrap();
        assert!(check_within(&root, &root.join("link/kept.txt"), false).is_err());
        remove(&root, &root.join("link")).unwrap();
        assert!(target.is_file(), "the target of the link must stay");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn writing_in_place_of_a_link_replaces_the_link_not_its_target() {
        use std::os::unix::fs::symlink;
        let root = scratch();
        let outside = scratch();
        let target = outside.join("kept.txt");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, root.join("f.txt")).unwrap();
        write_bytes(&root, &root.join("f.txt"), b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("f.txt")).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn rewriting_an_ordinary_file_keeps_it_in_place() {
        let root = scratch();
        let path = root.join("f.txt");
        fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            let before = fs::metadata(&path).unwrap();
            write_bytes(&root, &path, b"new").unwrap();
            let after = fs::metadata(&path).unwrap();
            assert_eq!(
                before.ino(),
                after.ino(),
                "an ordinary file must not be replaced"
            );
            assert_eq!(after.permissions().mode() & 0o777, 0o640);
        }
        #[cfg(not(unix))]
        write_bytes(&root, &path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_over_a_hard_link_replaces_it_not_the_outside_file() {
        let root = scratch();
        let outside = scratch();
        let target = outside.join("outside.txt");
        fs::write(&target, b"keep").unwrap();
        fs::hard_link(&target, root.join("f.txt")).unwrap();
        write_bytes(&root, &root.join("f.txt"), b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("f.txt")).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn write_bytes_creates_missing_folders_under_root() {
        let root = scratch();
        write_bytes(&root, &root.join("a/b/c.txt"), b"hi").unwrap();
        assert_eq!(fs::read(root.join("a/b/c.txt")).unwrap(), b"hi");
        let _ = fs::remove_dir_all(&root);
    }
}
