//! Files under FreeHand's home ($FREEHAND_HOME, default ~/.freehand) and the small helpers every module needs
//! to read and write them the way FreeHand does. Sharing the home is the compatibility: sessions, config and
//! the sign-in are the same files, so `freehand` and `handfree` continue each other's work.

use crate::platform;
use crate::pyjson;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::platform::{FileLock, LocalTime};

pub fn home() -> PathBuf {
    let path = resolved_home(|name| std::env::var(name).ok())
        .unwrap_or_else(|| user_home().join(".freehand"));
    ensure_private_home(&path);
    path
}

/// Everything under the home (sessions, transcripts, traces, logs) is written with the default umask, so the
/// directory itself is what keeps other local accounts out. A home created or left wider by an older version is
/// tightened the first time this process uses it, as FreeHand's private-home branch does.
fn ensure_private_home(path: &Path) {
    static ENSURED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut seen = ENSURED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if seen.contains(path) {
        return;
    }
    // On Windows setting a protected DACL propagates inheritance to every file under the folder, and the home
    // holds hundreds of session files; doing that on every process made every command wait seconds before it
    // began. A home that already grants this user alone is left alone.
    if path.is_dir() && platform::file_mode(path) & 0o777 == 0o700 {
        seen.insert(path.to_path_buf());
        return;
    }
    if create_private_dir(path).is_ok() {
        seen.insert(path.to_path_buf());
    }
}

/// `FREEHAND_HOME` is FreeHand's own variable and wins; `HANDFREE_HOME` is the same home under this program's
/// name, for a machine that wants them apart. This is the only place either is read.
fn resolved_home(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    ["FREEHAND_HOME", "HANDFREE_HOME"].iter().find_map(|name| {
        lookup(name)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    })
}

pub fn user_home() -> PathBuf {
    platform::user_home()
}

/// Creates a directory only the current user can read (0700, or a one-entry ACL on Windows).
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    platform::create_private_dir(path)
}

pub fn sessions_dir() -> PathBuf {
    home().join("sessions")
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    platform::random_bytes(n)
}

pub fn random_hex(bytes: usize) -> String {
    random_bytes(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn mtime(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64()),
    )
}

/// A random UUID4 as 32 hex digits (Python's `uuid.uuid4().hex`).
pub fn uuid4_hex() -> String {
    let mut hex = random_hex(16).into_bytes();
    hex[12] = b'4';
    hex[16] = b"89ab"[(hex[16] as usize) % 4];
    String::from_utf8(hex).unwrap_or_default()
}

/// `str(uuid.UUID(hex))`: the dashed form.
pub fn dashed_uuid(hex: &str) -> String {
    if hex.len() != 32 {
        return hex.to_string();
    }
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Written as FreeHand writes a session's files (`indent=1`, a final newline), through a temporary file so a reader
/// never sees half of it. Returns the bytes written.
///
/// The temporary file carries this process and a random suffix in its name. A fixed `<file>.tmp` is shared by
/// every writer of that file, and the TUI and the web server write the same session: with one name, whoever
/// renames first takes the other writer's temporary file with it, and the second rename fails with "the system
/// cannot find the file specified". Two writers of 300 files each lost five writes that way.
pub fn write_json(path: &Path, data: &Value) -> std::io::Result<Vec<u8>> {
    let raw = (pyjson::indented(data) + "\n").into_bytes();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        random_hex(3)
    ));
    fs::write(&tmp, &raw)?;
    if let Err(e) = replace(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(raw)
}

/// `fs::rename`, retried for a moment when Windows refuses it because another process has the file open.
///
/// Windows will not replace a file that somebody else holds open without delete-sharing, so a settings or
/// session file written while the other half of the program (the TUI while the web server runs, or the other
/// way round) has it open fails with "access denied" after a few milliseconds. The other process holds it only
/// for as long as its own read or write takes, so a short retry turns a spurious failure into a success. Eight
/// attempts with a growing pause come to about a second.
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // 5 is ERROR_ACCESS_DENIED, 32 ERROR_SHARING_VIOLATION and 145 ERROR_NOACCESS on Windows.
                let busy = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5) | Some(32) | Some(145));
                attempt += 1;
                if !busy || attempt >= 8 {
                    return Err(e);
                }
                let pause = 10u64 * u64::from(attempt) * u64::from(attempt);
                std::thread::sleep(std::time::Duration::from_millis(pause.min(150)));
            }
        }
    }
}

/// Settings files are replaced through a uniquely named temporary file: several processes write them.
pub fn atomic_write_json(path: &Path, data: &Value) -> std::io::Result<()> {
    atomic_write(path, &(pyjson::indented(data) + "\n"), None)
}

/// Replaces `path` through a uniquely named temporary file beside it. With `mode`, the file ends with exactly
/// those permissions whatever the umask (credentials are 0600).
pub fn atomic_write(path: &Path, text: &str, mode: Option<u32>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        random_hex(3)
    ));
    fs::write(&tmp, text.as_bytes())?;
    if mode.is_some() {
        // Credentials and other private files: readable by this user alone (mode 0600, or a one-entry ACL).
        platform::restrict_to_current_user(&tmp, false)?;
    }
    match replace(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            // A temporary file nobody will ever rename is litter in the home directory.
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// `%Y-%m-%dT%H:%M:%SZ` of a Unix time.
pub fn iso_utc(seconds: f64) -> String {
    platform::iso_utc(seconds)
}

pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")
}

pub fn local_time(seconds: f64) -> LocalTime {
    platform::local_time(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_hex_is_version_4() {
        let id = uuid4_hex();
        assert_eq!(id.len(), 32);
        assert_eq!(&id[12..13], "4");
        assert!("89ab".contains(&id[16..17]));
        assert_eq!(dashed_uuid(&id).len(), 36);
    }

    #[test]
    fn utc_dates_format() {
        assert_eq!(iso_utc(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_796_356_069.9), "2026-12-04T03:47:49Z");
    }

    fn picked(pairs: &[(&str, &str)]) -> Option<PathBuf> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect();
        resolved_home(|name| {
            pairs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn freehand_home_wins_and_handfree_home_is_the_fallback() {
        assert_eq!(
            picked(&[("FREEHAND_HOME", "/a"), ("HANDFREE_HOME", "/b")]),
            Some(PathBuf::from("/a"))
        );
        assert_eq!(
            picked(&[("HANDFREE_HOME", "/b")]),
            Some(PathBuf::from("/b"))
        );
        assert_eq!(
            picked(&[("FREEHAND_HOME", ""), ("HANDFREE_HOME", "/b")]),
            Some(PathBuf::from("/b"))
        );
        assert_eq!(picked(&[]), None);
    }

    #[test]
    fn sha256_of_empty_input() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}

#[cfg(test)]
mod private_home_tests {
    use super::*;

    #[test]
    fn a_home_left_open_is_tightened() {
        let root = std::env::temp_dir().join(format!("handfree-home-{}", random_hex(6)));
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        }
        ensure_private_home(&root);
        assert_eq!(platform::file_mode(&root), 0o700);
        let _ = fs::remove_dir_all(&root);
    }
}
