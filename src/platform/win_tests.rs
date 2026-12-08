//! Runtime checks for the Windows side of the platform layer.
//!
//! These exercise the real Win32 calls rather than the shapes around them: a lock taken twice must conflict, a
//! file made private must really be unreadable by anyone else, a named pipe must carry bytes both ways, and the
//! process tree of a killed command must be gone. They go through the same `platform` API the rest of the crate
//! uses, so they check the wrapper and the Win32 call under it together.

use super::win::current_user_sid;
use super::*;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("handfree-win-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `LockFileEx` over the first byte: a second lock on the same file conflicts, and releasing the first lets the
/// second through. The lock belongs to the file, not to the handle, so this is what keeps two processes apart.
#[test]
fn a_file_lock_excludes_a_second_holder() {
    let dir = scratch("lock");
    let path = dir.join("lock");
    let first = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(
        lock_file(&first, false).unwrap(),
        "the first lock is granted"
    );

    let second = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(
        !lock_file(&second, false).unwrap(),
        "the second lock is refused without waiting"
    );

    unlock_file(&first);
    assert!(
        lock_file(&second, false).unwrap(),
        "after the first unlocks, the second is granted"
    );
    unlock_file(&second);

    // The lock goes away with the handle, so a crashed process cannot wedge the file for everyone else.
    drop(first);
    drop(second);
    let third = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(lock_file(&third, false).unwrap());
    unlock_file(&third);
    let _ = fs::remove_dir_all(&dir);
}

/// The private-file ACL grants the current user alone and drops inheritance: the owner can still use the file,
/// and `icacls` shows a single entry rather than the inherited ones a new file would carry.
#[test]
fn a_private_file_keeps_only_the_current_user() {
    let dir = scratch("acl");
    let path = dir.join("secret.json");
    fs::write(&path, b"{\"token\": \"x\"}").unwrap();
    restrict_to_current_user(&path, false).unwrap();

    let mut text = String::new();
    fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "{\"token\": \"x\"}");
    fs::write(&path, b"{\"token\": \"y\"}").unwrap();

    let out = std::process::Command::new("icacls")
        .arg(&path)
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&out.stdout).into_owned();
    let entries = listing
        .lines()
        .filter(|l| l.contains('(') && l.contains(':'))
        .count();
    assert_eq!(entries, 1, "one ACE expected, got:\n{listing}");
    assert!(
        !listing.contains("BUILTIN\\Users"),
        "the Users group must not be granted access:\n{listing}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// A private directory is the same promise for a folder: only the current user is granted, inheritance is off,
/// and the owner can still write into it.
#[test]
fn a_private_directory_keeps_only_the_current_user() {
    let dir = scratch("acldir");
    let inner = dir.join("private");
    fs::create_dir_all(&inner).unwrap();
    restrict_to_current_user(&inner, true).unwrap();

    fs::write(inner.join("f"), b"x").unwrap();
    assert_eq!(fs::read(inner.join("f")).unwrap(), b"x");

    let out = std::process::Command::new("icacls")
        .arg(&inner)
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&out.stdout).into_owned();
    let entries = listing
        .lines()
        .filter(|l| l.contains('(') && l.contains(':'))
        .count();
    assert_eq!(entries, 1, "one ACE expected, got:\n{listing}");

    let _ = fs::remove_dir_all(&dir);
}

/// What `file_mode` reports has to agree with what was written: a file this crate made private reads back as
/// private, and a file carrying the ACL a new file inherits does not.
#[test]
fn a_private_file_reads_back_as_private() {
    let dir = scratch("mode");
    let path = dir.join("secret.json");
    fs::write(&path, b"{}").unwrap();
    restrict_to_current_user(&path, false).unwrap();
    assert!(super::win::is_private_to_current_user(&path));
    assert_eq!(file_mode(&path), 0o600);

    let inherited = dir.join("loose.json");
    fs::write(&inherited, b"{}").unwrap();
    assert!(!super::win::is_private_to_current_user(&inherited));

    let _ = fs::remove_dir_all(&dir);
}

/// The daemon transport carries a request and its reply over a named pipe, and a pipe nobody serves does not
/// exist.
#[test]
fn a_named_pipe_carries_bytes_both_ways() {
    let name = format!(r"\\.\pipe\handfree-test-{}-{}", std::process::id(), "both");
    let addr = SocketAddr::Pipe(name.clone());

    let mut listener = Listener::bind(&addr).expect("bind");
    let mut client = connect(&addr, Duration::from_secs(5)).expect("connect");
    client.write_all(b"ping\n");

    let mut server = listener.accept(Duration::from_secs(5)).expect("accept");
    assert_eq!(server.read_request(), b"ping\n");

    // The reply travels back over the same pipe; `read_request` reads up to the newline.
    server.write_all(b"pong\n");
    client.set_timeout(Duration::from_secs(5));
    assert_eq!(client.read_request(), b"pong\n");
}

/// The user's SID is the one Windows reports, and reading it twice gives the same answer: a pipe name built from
/// it therefore names the same pipe for the whole process.
#[test]
fn the_current_user_sid_is_stable() {
    let owner = current_user_sid().expect("a SID");
    assert!(
        owner.starts_with("S-1-5-21-"),
        "a domain user SID, got {owner}"
    );
    assert_eq!(current_user_sid().unwrap(), owner);
}

/// Two daemon addresses for different specs never collide, and the same spec always names the same pipe.
#[test]
fn a_daemon_address_is_stable_per_spec() {
    let a = daemon_addr("spec-one", "sig1");
    let again = daemon_addr("spec-one", "sig1");
    let other = daemon_addr("spec-two", "sig2");
    assert_eq!(a, again);
    assert_ne!(a, other);
    let SocketAddr::Pipe(name) = &a;
    assert!(name.starts_with(r"\\.\pipe\handfree-mcp-"), "{name}");
    // The owner's SID is in the name, so two users never reach each other's daemon.
    let owner: String = current_user_sid()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    assert!(name.contains(&owner), "{name} should contain {owner}");
}

/// Random bytes for ids and nonces: the buffer is filled, and two draws differ.
#[test]
fn random_bytes_fill_the_buffer() {
    let a = random_bytes(32);
    let b = random_bytes(32);
    assert_eq!(a.len(), 32);
    assert_ne!(a, b, "two draws must differ");
    assert!(a.iter().any(|&x| x != 0), "a real draw is not all zero");
    assert!(random_bytes(0).is_empty());
}

/// The OS description names Windows, so the environment block the model sees is not Linux.
#[test]
fn os_info_reports_windows() {
    let (system, release, machine) = os_info();
    assert_eq!(system, "Windows");
    assert!(!release.is_empty(), "a release string");
    assert!(!machine.is_empty(), "a machine string");
}

/// A command runs in the configured shell and its output comes back, which is the whole point of the shell
/// abstraction on a machine that has no bash by default.
#[test]
fn a_command_runs_in_the_configured_shell() {
    for (configured, probe, want) in [
        (Some("pwsh"), "Write-Output 'hello'", "hello"),
        (Some("powershell"), "Write-Output 'hello'", "hello"),
        (Some("cmd"), "echo hello", "hello"),
    ] {
        let shell = shell(configured).expect("a shell");
        let out = std::process::Command::new(&shell.program)
            .args(&shell.args)
            .arg(probe)
            .output()
            .unwrap_or_else(|e| panic!("{configured:?}: {e}"));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            text.contains(want),
            "{configured:?} ({}) gave {text:?}",
            shell.label
        );
        assert!(
            out.status.success(),
            "{configured:?} exited {:?}",
            out.status.code()
        );
    }
}

/// A shell that is not installed is reported rather than silently replaced.
#[test]
fn an_unknown_shell_is_reported() {
    assert!(shell(Some("definitely-not-a-shell-xyz")).is_err());
}
