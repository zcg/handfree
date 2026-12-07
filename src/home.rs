//! Files under FreeHand's home ($FREEHAND_HOME, default ~/.freehand) and the small helpers every module needs to
//! read and write them the way FreeHand does.

use crate::platform;
use crate::pyjson;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::platform::{FileLock, LocalTime};

pub fn home() -> PathBuf {
    match std::env::var("FREEHAND_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => user_home().join(".freehand"),
    }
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
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    platform::random_bytes(n)
}

pub fn random_hex(bytes: usize) -> String {
    random_bytes(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn mtime(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()))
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
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Written as FreeHand writes a session's files (`indent=1`, a final newline), through a temporary file so a reader
/// never sees half of it. Returns the bytes written.
pub fn write_json(path: &Path, data: &Value) -> std::io::Result<Vec<u8>> {
    let raw = (pyjson::indented(data) + "\n").into_bytes();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    fs::write(&tmp, &raw)?;
    fs::rename(&tmp, path)?;
    Ok(raw)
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
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), random_hex(3)));
    fs::write(&tmp, text.as_bytes())?;
    if mode.is_some() {
        // Credentials and other private files: readable by this user alone (mode 0600, or a one-entry ACL).
        platform::restrict_to_current_user(&tmp, false)?;
    }
    fs::rename(&tmp, path)
}

/// `%Y-%m-%dT%H:%M:%SZ` of a Unix time.
pub fn iso_utc(seconds: f64) -> String {
    platform::iso_utc(seconds)
}

pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")
}

/// An exclusive lock on `path` for as long as the value lives (`flock` on Unix, `LockFileEx` on Windows).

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

    #[test]
    fn sha256_of_empty_input() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }
}
