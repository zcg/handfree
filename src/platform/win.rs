//! The Windows side of the platform layer, on top of `windows-sys` (the Microsoft windows-rs bindings): the types,
//! constants and entry points the rest of the crate needs, and nothing else. Every function here has a Unix
//! counterpart in the parent module with the same contract.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Child;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, GetHandleInformation,
    GetLastError, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, TRUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetLengthSid, GetSidSubAuthority,
    GetSidSubAuthorityCount, GetTokenInformation, INHERIT_ONLY_ACE, InitializeAcl, IsValidSid,
    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSID, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ALL_ACCESS, FILE_FLAG_OVERLAPPED,
    GetFileInformationByHandle, GetFullPathNameW, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
    UnlockFileEx, WriteFile,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle,
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
};
use windows_sys::Win32::System::Console::{
    GetConsoleCP, GetConsoleOutputCP, SetConsoleCP, SetConsoleOutputCP,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Environment::SetEnvironmentVariableW;
use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetWindowsDirectoryW, OSVERSIONINFOW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// `PCWSTR`: a pointer to a NUL-terminated UTF-16 string, the way the Win32 calls spell it.
type Pcwstr = *const u16;

// -- small helpers --------------------------------------------------------------------------------------------- //

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The path as the Win32 calls want it, NUL-terminated.
///
/// A path of 260 characters or more is handed over in its verbatim (`\\?\`) form: the security calls below take
/// a name and not a handle, and a name that long is refused with `ERROR_INVALID_NAME` (123) unless it carries
/// that prefix. The standard library adds the prefix for its own file calls, which is why creating such a file
/// works and making it private does not.
fn wide_path(path: &Path) -> Vec<u16> {
    let plain: Vec<u16> = path.as_os_str().encode_wide().collect();
    // 240 leaves room for a `\\?\` prefix and a temporary suffix under MAX_PATH, so nothing shorter is touched.
    if plain.len() < 240 || starts_with(&plain, r"\\?\") {
        return plain.into_iter().chain(std::iter::once(0)).collect();
    }
    let Some(full) = full_path(&plain) else {
        return plain.into_iter().chain(std::iter::once(0)).collect();
    };
    let mut out: Vec<u16> = if starts_with(&full, r"\\") {
        // A UNC share: `\\server\share` becomes `\\?\UNC\server\share`.
        wide(r"\\?\UNC\")
            .into_iter()
            .chain(full.iter().skip(2).copied())
            .collect()
    } else {
        wide(r"\\?\")
            .into_iter()
            .chain(full.iter().copied())
            .collect()
    };
    out.push(0);
    out
}

fn starts_with(text: &[u16], prefix: &str) -> bool {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
    text.len() >= prefix.len() && text[..prefix.len()] == prefix[..]
}

/// `GetFullPathNameW`: the absolute path with `.`, `..` and `/` resolved, which the verbatim form requires.
fn full_path(path: &[u16]) -> Option<Vec<u16>> {
    let mut with_nul = path.to_vec();
    with_nul.push(0);
    let needed = unsafe {
        GetFullPathNameW(
            with_nul.as_ptr() as Pcwstr,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u16; needed as usize + 1];
    let written = unsafe {
        GetFullPathNameW(
            with_nul.as_ptr() as Pcwstr,
            buffer.len() as u32,
            buffer.as_mut_ptr(),
            ptr::null_mut(),
        )
    } as usize;
    if written == 0 || written >= buffer.len() {
        return None;
    }
    buffer.truncate(written);
    Some(buffer)
}

fn raw_error() -> WIN32_ERROR {
    unsafe { GetLastError() }
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(raw_error() as i32)
}

// -- random bytes --------------------------------------------------------------------------------------------- //

/// Fills `buf` from the system generator. False when the generator cannot be read, so the caller can fall back.
pub fn random_bytes(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    // RtlGenRandom is the documented system generator behind `BCryptGenRandom`; it takes a `ULONG` length.
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn SystemFunction036(buffer: *mut u8, length: u32) -> u8;
    }
    unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) != 0 }
}

// -- Ctrl-C --------------------------------------------------------------------------------------------------- //

/// Makes Ctrl-C and Ctrl-Break reach the harness as a normal shutdown instead of killing the process outright.
///
/// The handler does nothing itself: it only has to exist, so the console does not terminate the process before the
/// runtime's own cancellation path runs. Returning `TRUE` says the event was handled.
pub fn install_console_ctrl_handler() {
    /// When the last Ctrl-C arrived, in milliseconds since the epoch: a second one soon after the first is a
    /// person who means it, and one much later is a new request to wind down.
    static LAST_CTRL_C: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const FORCE_QUIT_MS: u64 = 5_000;

    unsafe extern "system" fn handler(event: u32) -> i32 {
        // Returning TRUE says the event was handled, which keeps the console from terminating the process before
        // the runtime's own cancellation runs. The handler cannot touch the runtime's state from here, but it can
        // set the flag every wait polls — without that the event is swallowed and the process never stops: a
        // Ctrl-C on `handfree web` did nothing at all and had to be killed from the task manager.
        //
        // A second Ctrl-C, or a close, is left to the console's default behaviour: one cancel asks the runtime to
        // wind down, and a second one is a person who means it.
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => {
                super::request_cancel();
                // The first press is handled here, so the runtime gets the chance to wind down. Returning TRUE
                // keeps the console from terminating the process, which is right once and wrong twice: with the
                // flag set and a wait that does not poll it, a second press did nothing at all and the process
                // could only be ended from the task manager. A second press within a few seconds of the first is
                // therefore left to the console's default handler, which ends the process.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let last = LAST_CTRL_C.swap(now, std::sync::atomic::Ordering::SeqCst);
                if last != 0 && now.saturating_sub(last) < FORCE_QUIT_MS {
                    FALSE
                } else {
                    TRUE
                }
            }
            _ => FALSE,
        }
    }
    unsafe {
        SetConsoleCtrlHandler(Some(handler), TRUE);
    }
}

/// Makes this console read and write UTF-8, returning the code pages to put back. `None` when there is no console.
/// A page that is already 65001 is left alone.
pub fn console_utf8() -> Option<(u32, u32)> {
    unsafe {
        let input = GetConsoleCP();
        let output = GetConsoleOutputCP();
        if input == 0 && output == 0 {
            return None;
        }
        if input != 0 && input != 65001 {
            SetConsoleCP(65001);
        }
        if output != 0 && output != 65001 {
            SetConsoleOutputCP(65001);
        }
        Some((input, output))
    }
}

pub fn restore_console(input: u32, output: u32) {
    unsafe {
        if input != 0 {
            SetConsoleCP(input);
        }
        if output != 0 {
            SetConsoleOutputCP(output);
        }
    }
}

/// Turns the console's echo on or off, so a key can be read without showing it. False when there is no console
/// (stdin is redirected), which is not an error: there is simply nothing to hide.
pub fn set_echo(on: bool) -> bool {
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return false;
        }
        let mut mode = 0u32;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        let wanted = if on {
            mode | ENABLE_ECHO_INPUT
        } else {
            mode & !ENABLE_ECHO_INPUT
        };
        if wanted == mode {
            return true;
        }
        SetConsoleMode(handle, wanted) != 0
    }
}

// -- the current user ----------------------------------------------------------------------------------------- //

// The process token and the buffer its `TOKEN_USER` is read into.
fn token_user() -> Option<(HANDLE, Vec<u8>)> {
    // SAFETY: each call either writes into a buffer sized by the size Windows reported first, or into a local the
    // call is documented to fill; every handle this opens is closed on every path that leaves the function.
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            0x0008, /* TOKEN_QUERY */
            &mut token,
        ) == 0
        {
            return None;
        }
        let mut needed = 0u32;
        // The first call reports the size; it is expected to fail with ERROR_INSUFFICIENT_BUFFER.
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        ) == 0
        {
            CloseHandle(token);
            return None;
        }
        Some((token, buffer))
    }
}

/// The current user's SID in its text form, e.g. `S-1-5-21-…-1001`.
pub fn current_user_sid() -> Option<String> {
    let (token, buffer) = token_user()?;
    // SAFETY: `token_user` filled `buffer` as a `TOKEN_USER` and keeps it alive here.
    let sid: PSID = unsafe { (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid };
    let text = unsafe {
        if IsValidSid(sid) == 0 {
            None
        } else {
            let count = *GetSidSubAuthorityCount(sid);
            // A SID is revision (1 byte), sub-authority count (1 byte), identifier authority (6 bytes,
            // big-endian), then the sub-authorities. The authority therefore starts at offset 2, not at the end
            // of an 8-byte header: reading it from offset 6 walks into the first sub-authority and prints a
            // nonsense authority, which is what once made every pipe name and lock owner wrong.
            // SAFETY: a valid SID is at least 8 bytes — revision, count, then the 6-byte authority — and
            // `IsValidSid` has just checked it, so the six bytes from offset 2 are inside it.
            let bytes = std::slice::from_raw_parts((sid as *const u8).add(2), 6);
            let authority = bytes
                .iter()
                .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
            let mut text = format!("S-1-{authority}");
            for index in 0..count {
                text.push_str(&format!("-{}", *GetSidSubAuthority(sid, index as u32)));
            }
            Some(text)
        }
    };
    unsafe { CloseHandle(token) };
    text
}

/// `ACCESS_ALLOWED_ACE_TYPE`, the `AceType` of an entry that grants rather than denies. `windows-sys` 0.101 does
/// not bind it; the Win32 value is 0.
const ACE_TYPE_ALLOW: u8 = 0;

// -- a file private to the current user ------------------------------------------------------------------------ //

/// Replaces the ACL of `path` with one entry: the current user, full control. Inherited entries are dropped
/// (`PROTECTED_DACL_SECURITY_INFORMATION`), which is what makes a file private on Windows.
///
/// A directory's entry is also inheritable. Without that, a file created inside the private directory inherits
/// nothing at all and is born with an empty DACL, which nobody can open: the next process to want `<home>/auth.lock`
/// is refused with `ERROR_ACCESS_DENIED`, and every command that writes credentials fails.
pub fn restrict_to_current_user(path: &Path, directory: bool) -> io::Result<()> {
    let (token, buffer) =
        token_user().ok_or_else(|| io::Error::other("cannot read the current user's token"))?;
    let sid: PSID = unsafe { (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid };
    let ace_flags = if directory {
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    } else {
        0
    };
    // SAFETY: `acl` is allocated for one `ACCESS_ALLOWED_ACE` plus the SID `GetLengthSid` reports, which is what
    // `InitializeAcl` and `AddAccessAllowedAceEx` write into it; `sid` outlives the call because `token` is closed
    // only after it.
    let result = unsafe {
        let sid_len = GetLengthSid(sid) as usize;
        // One ACCESS_ALLOWED_ACE whose variable-length SID starts at `SidStart`.
        let ace_size =
            std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>() + sid_len;
        let acl_size = std::mem::size_of::<ACL>() + ace_size;
        let mut acl = vec![0u8; acl_size];
        if InitializeAcl(acl.as_mut_ptr() as *mut ACL, acl_size as u32, ACL_REVISION) != 0
            && AddAccessAllowedAceEx(
                acl.as_mut_ptr() as *mut ACL,
                ACL_REVISION,
                ace_flags,
                FILE_ALL_ACCESS,
                sid,
            ) != 0
        {
            let name = wide_path(path);
            let status = SetNamedSecurityInfoW(
                name.as_ptr() as Pcwstr,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl.as_ptr() as *const ACL,
                ptr::null(),
            );
            if status == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        } else {
            Err(last_error())
        }
    };
    unsafe { CloseHandle(token) };
    result
}

/// The mode `stat` would report for `path`: 0600 when the ACL grants the current user alone, 0666 otherwise.
///
/// Windows has no mode bits, so this is the closest honest answer: what `restrict_to_current_user` writes reads
/// back as private, and anything that inherits entries does not.
pub fn file_mode(path: &Path) -> u32 {
    if !is_private_to_current_user(path) {
        return 0o666;
    }
    // What `stat` reports for a private directory rather than a private file.
    if path.is_dir() { 0o700 } else { 0o600 }
}

/// Whether the DACL of `path` grants access to the current user and to nobody else.
pub fn is_private_to_current_user(path: &Path) -> bool {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;

    let Some((token, buffer)) = token_user() else {
        return false;
    };
    let me: PSID = unsafe { (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid };
    let name = wide_path(path);
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut _ = ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr() as Pcwstr,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    let mut private = false;
    if status == 0 && !dacl.is_null() {
        // windows-sys 0.101 has no `GetAceCount` binding; `AceCount` is the header field the Win32 macro reads.
        // SAFETY: a DACL returned with status 0 lives in the security descriptor freed at the end of this
        // function, and `AceCount` is the header field of that structure.
        let count = unsafe { (*dacl).AceCount };
        private = count == 1
            && unsafe {
                // SAFETY: `GetAce` writes a pointer to ACE 0 inside that same DACL, and `count == 1` says there is one.
                let mut ace: *mut _ = ptr::null_mut();
                if GetAce(dacl, 0, &mut ace) == 0 {
                    false
                } else {
                    let allowed = &*(ace as *const ACCESS_ALLOWED_ACE);
                    // `SidStart` is a SID only in an allow ACE, and an inherit-only entry says nothing about this
                    // object. A deny entry, or one that only applies to what is created inside a folder, is not the
                    // owner's own access, so the DACL is not the private one this asks about.
                    let allow = allowed.Header.AceType == ACE_TYPE_ALLOW;
                    let inherited_only = allowed.Header.AceFlags & INHERIT_ONLY_ACE as u8 != 0;
                    allow
                        && !inherited_only
                        && EqualSid(std::ptr::addr_of!(allowed.SidStart) as PSID, me) != 0
                }
            };
    }
    unsafe {
        if !descriptor.is_null() {
            LocalFree(descriptor as _);
        }
        CloseHandle(token);
    }
    private
}

// -- an exclusive file lock ------------------------------------------------------------------------------------ //

/// `LockFileEx` over the first byte. Without `wait` the call fails at once when another process holds the lock.
pub fn lock_file(file: &fs::File, wait: bool) -> io::Result<bool> {
    lock_file_kind(file, wait, true)
}

/// A shared `LockFileEx` over the first byte: other shared holders keep theirs, an exclusive one conflicts.
pub fn lock_file_shared(file: &fs::File, wait: bool) -> io::Result<bool> {
    lock_file_kind(file, wait, false)
}

fn lock_file_kind(file: &fs::File, wait: bool, exclusive: bool) -> io::Result<bool> {
    let handle = file.as_raw_handle() as HANDLE;
    let mut overlapped = OVERLAPPED::default();
    let mut flags = if exclusive {
        LOCKFILE_EXCLUSIVE_LOCK
    } else {
        0
    };
    if !wait {
        flags |= LOCKFILE_FAIL_IMMEDIATELY;
    }
    if unsafe { LockFileEx(handle, flags, 0, 1, 0, &mut overlapped) } != 0 {
        return Ok(true);
    }
    let err = last_error();
    match err.raw_os_error() {
        Some(code) if code == ERROR_LOCK_VIOLATION as i32 => Ok(false),
        _ => Err(err),
    }
}

pub fn unlock_file(file: &fs::File) {
    let handle = file.as_raw_handle() as HANDLE;
    let mut overlapped = OVERLAPPED::default();
    unsafe {
        UnlockFileEx(handle, 0, 1, 0, &mut overlapped);
    }
}

// -- the OS version -------------------------------------------------------------------------------------------- //

/// How many directory entries name this file's data (hard links). `std`'s Windows metadata does not expose this
/// stably yet; `GetFileInformationByHandle` does, for a file already open without following a link in its place.
pub fn link_count(file: &fs::File) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file owns a valid handle for the duration of this call, and the structure is the one the API
    // initializes.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return Err(last_error());
    }
    Ok(info.nNumberOfLinks)
}

pub fn os_info() -> (String, String, String) {
    // `RtlGetVersion` rather than `GetVersionExW`: the latter answers 6.2.9200 (Windows 8) on Windows 10 and 11
    // unless the executable carries a compatibility manifest saying otherwise, and this binary has none, so
    // `doctor` and the environment block reported "Windows 6.2.9200" on a 10.0.26340 machine.
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    let status = unsafe { RtlGetVersion(&mut info) };
    if status < 0 {
        return ("Windows".into(), "unknown".into(), "x86_64".into());
    }
    let release = format!(
        "{}.{}.{}",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
    );
    let machine = match std::env::var("PROCESSOR_ARCHITECTURE").as_deref() {
        Ok("ARM64") => "arm64".to_string(),
        Ok("x86") => "x86".to_string(),
        _ => "x86_64".to_string(),
    };
    ("Windows".into(), release, machine)
}

// -- opening a file or URL with the default application -------------------------------------------------------- //

// `ShellExecuteW` with the default verb: starts the program associated with the target and returns at once.
// Returns the instance handle, or an error code of 32 or less when it could not start.
//
// Declared by hand rather than through windows-sys, because the shell API is not in the feature set the platform
// layer enables; it is the one entry point here that comes from outside it.
#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    pub fn ShellExecuteW(
        hwnd: *mut core::ffi::c_void,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> *mut core::ffi::c_void;
}

// -- what Winsock needs to start -------------------------------------------------------------------------------- //

/// Makes sure this process can initialise Winsock, and returns whether it had to repair the environment to do so.
///
/// A process started with a cleared environment (a test harness, a service, a CI runner that passes `env_clear`)
/// has no `SystemRoot`. Winsock resolves its providers through `%SystemRoot%\System32\mswsock.dll`, so without it
/// the very first `socket()` call fails with `WSAEPROVIDERFAILEDINIT` (10106) and nothing that needs the network
/// works: not the sign-in callback listener, not an HTTP request. `GetSystemDirectoryW` needs no environment, so
/// the value is put back from it when it is missing or empty; a process that already has one is left alone.
pub fn ensure_winsock_environment() -> bool {
    if std::env::var_os("SystemRoot").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let Some(root) = windows_directory() else {
        return false;
    };
    let value: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let mut repaired = false;
    // `SystemRoot` is what Winsock resolves its providers through; `SYSTEMROOT` and `WINDIR` are the spellings
    // other parts of the system use for the same directory, and a child that starts with an empty environment
    // needs them too.
    for name in ["SystemRoot", "SYSTEMROOT", "WINDIR"] {
        let name = wide(name);
        // SAFETY: both strings are NUL-terminated and outlive the call, and this runs as the first statement of
        // `main`, before any thread exists that could be reading the environment.
        if unsafe { SetEnvironmentVariableW(name.as_ptr() as Pcwstr, value.as_ptr()) } != 0 {
            repaired = true;
        }
    }
    repaired
}

/// The Windows directory (`C:\WINDOWS`), which is what `SystemRoot` has to be.
///
/// `GetSystemDirectoryW` answers `C:\WINDOWS\System32`, which is not the same thing: Winsock loads its providers
/// from `%SystemRoot%\System32\mswsock.dll`, so a `SystemRoot` that already ends in `System32` sends it looking in
/// `C:\WINDOWS\System32\System32` and every socket call fails with `WSAEPROVIDERFAILEDINIT` (10106).
fn windows_directory() -> Option<String> {
    let mut buffer = vec![0u16; 260];
    // The length is in characters and does not count the terminator the call writes.
    let len = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len > 0 && len < buffer.len() {
        return Some(String::from_utf16_lossy(&buffer[..len]));
    }
    // No answer from the API: take the system directory and drop its last component.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return None;
    }
    let system = String::from_utf16_lossy(&buffer[..len]);
    let trimmed = system.trim_end_matches(['\\', '/']);
    let (root, last) = trimmed.rsplit_once('\\')?;
    last.eq_ignore_ascii_case("System32")
        .then(|| root.to_string())
}

/// What the environment holds for Winsock, for an error message that has to explain a socket failure.
pub fn winsock_environment() -> String {
    format!(
        "SystemRoot={:?} SYSTEMROOT={:?} WINDIR={:?}",
        std::env::var("SystemRoot"),
        std::env::var("SYSTEMROOT"),
        std::env::var("WINDIR")
    )
}

// -- named pipes ----------------------------------------------------------------------------------------------- //

/// A named pipe the daemon listens on. The instance waiting for a client is created before it is needed and its
/// `ConnectNamedPipe` is already pending, so a client that arrives between two polls is not refused.
pub struct PipeListener {
    name: Vec<u16>,
    /// The instance waiting for a client, the event its `ConnectNamedPipe` signals, and that call's own
    /// `OVERLAPPED`. The kernel keeps a pointer to that structure until the connection completes, so it cannot
    /// live on the stack of the function that started the operation: a client that arrived after
    /// `new_instance` returned would then have the kernel write its completion into a stack frame that has been
    /// reused. It is boxed so that moving the listener does not move it either.
    pending: Option<(HANDLE, HANDLE, Box<OVERLAPPED>)>,
}

impl PipeListener {
    pub fn bind(name: &str) -> Option<PipeListener> {
        let mut listener = PipeListener {
            name: wide(name),
            pending: None,
        };
        if !listener.new_instance() {
            return None;
        }
        Some(listener)
    }

    /// Creates one instance and starts waiting on it. False when the pipe cannot be created.
    fn new_instance(&mut self) -> bool {
        let pipe = unsafe {
            CreateNamedPipeW(
                self.name.as_ptr() as Pcwstr,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                ptr::null(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return false;
        }
        let event = unsafe { CreateEventW(ptr::null(), TRUE, 0, ptr::null()) };
        if event.is_null() {
            unsafe { CloseHandle(pipe) };
            return false;
        }
        let mut overlapped = Box::new(OVERLAPPED::default());
        overlapped.hEvent = event;
        // `&mut *overlapped` is the `OVERLAPPED` itself; `&mut overlapped` would be the box, and handing that to
        // the kernel makes it write the completion into the box's own header.
        let operation: *mut OVERLAPPED = &mut *overlapped;
        if unsafe { ConnectNamedPipe(pipe, operation) } == 0 {
            let code = raw_error();
            // ERROR_PIPE_CONNECTED: a client was already there, which is a connection like any other.
            if code != ERROR_IO_PENDING && code != ERROR_PIPE_CONNECTED {
                unsafe {
                    CloseHandle(pipe);
                    CloseHandle(event);
                }
                return false;
            }
        }
        self.pending = Some((pipe, event, overlapped));
        true
    }

    /// Waits up to `poll` for a client. `None` on timeout; the listener stays bound either way.
    pub fn accept(&mut self, poll: Duration) -> Option<PipeStream> {
        let (pipe, event, overlapped) = self.pending.take()?;
        // The event belongs to the ConnectNamedPipe that is already pending on this instance, so it must not be
        // reset here: a client that arrived since the last poll has already signalled it, and resetting would
        // lose that client for good. The operation's own `OVERLAPPED` is the one that has to be handed to
        // `GetOverlappedResult`, since that is where the kernel wrote the result.
        let waited =
            unsafe { WaitForSingleObject(event, poll.as_millis().min(u32::MAX as u128) as u32) };
        if waited == WAIT_TIMEOUT {
            // Nobody came: keep this instance pending and say so, rather than dropping the client that may be
            // arriving right now.
            self.pending = Some((pipe, event, overlapped));
            return None;
        }
        if waited != WAIT_OBJECT_0 {
            unsafe {
                CancelIo(pipe);
                CloseHandle(pipe);
                CloseHandle(event);
            }
            // That instance is gone; without a new one no client could ever connect again, and every later
            // poll would answer `None` at once.
            self.new_instance();
            return None;
        }
        let mut transferred = 0u32;
        let completed =
            unsafe { GetOverlappedResult(pipe, &*overlapped, &mut transferred, FALSE) } != 0;
        unsafe { CloseHandle(event) };
        // A client that opened and closed at once is not a failure of the server: drop that instance and go on
        // waiting on the next one.
        if !completed {
            unsafe {
                DisconnectNamedPipe(pipe);
                CloseHandle(pipe);
            }
            if !self.new_instance() {
                return None;
            }
            return None;
        }
        // The next client needs an instance waiting for it before it connects.
        if !self.new_instance() {
            unsafe { CloseHandle(pipe) };
            return None;
        }
        Some(PipeStream {
            handle: pipe,
            timeout: std::cell::Cell::new(Duration::from_secs(30)),
        })
    }
}

impl Drop for PipeListener {
    fn drop(&mut self) {
        if let Some((pipe, event, overlapped)) = self.pending.take() {
            unsafe {
                // The pending connection is cancelled and waited for, so the kernel is done with the structure
                // before the box that holds it is freed.
                CancelIo(pipe);
                let mut transferred = 0u32;
                // This is expected to fail with ERROR_OPERATION_ABORTED: what matters is that it returns, which
                // means the kernel is finished with the structure.
                let _ = GetOverlappedResult(pipe, &*overlapped, &mut transferred, TRUE);
                CloseHandle(pipe);
                CloseHandle(event);
            }
            drop(overlapped);
        }
    }
}

/// One connection to a named pipe.
pub struct PipeStream {
    handle: HANDLE,
    /// Set through a `&self` on the platform wrapper, so it lives in a `Cell`.
    timeout: std::cell::Cell<Duration>,
}

const FALSE: i32 = 0;

impl PipeStream {
    pub fn connect(name: &str, timeout: Duration) -> io::Result<PipeStream> {
        let wide_name = wide(name);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let handle = unsafe {
                CreateFileW(
                    wide_name.as_ptr() as Pcwstr,
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    // Every read and write below is overlapped, so the handle has to be: on a synchronous handle
                    // ReadFile blocks until the peer writes, and a daemon that never answers would hang the caller
                    // for good instead of timing out.
                    FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(PipeStream {
                    handle,
                    timeout: std::cell::Cell::new(timeout),
                });
            }
            // Every instance is busy: the server is alive but has no free slot yet, so wait and try again. Any
            // other error is the answer.
            let code = raw_error();
            if code != ERROR_PIPE_BUSY && code != ERROR_FILE_NOT_FOUND && code != ERROR_SEM_TIMEOUT
            {
                return Err(last_error());
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no daemon answered on {name}"),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn set_timeout(&self, timeout: Duration) {
        self.timeout.set(timeout);
    }

    /// Reads until the first newline, which is how one request is framed. An empty result means the peer closed.
    pub fn read_request(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match self.handle_read(&mut chunk) {
                // A closed pipe and a timeout both end the request: what was read so far is the answer.
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let piece = &chunk[..n];
                    match piece.iter().position(|b| *b == b'\n') {
                        // The newline frames the request, so it is part of it: the Unix side returns it too.
                        Some(at) => {
                            out.extend_from_slice(&piece[..=at]);
                            break;
                        }
                        None => out.extend_from_slice(piece),
                    }
                }
            }
        }
        out
    }

    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let mut written = 0usize;
        while written < data.len() {
            let mut chunk = [0u8; 4096];
            let take = (data.len() - written).min(chunk.len());
            chunk[..take].copy_from_slice(&data[written..written + take]);
            let n = self.handle_write(&chunk[..take])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the pipe closed while writing",
                ));
            }
            written += n;
        }
        Ok(())
    }

    /// One overlapped read, waited on with the stream's timeout.
    fn handle_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let handle = self.handle;
        self.overlapped(move |overlapped| unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                ptr::null_mut(),
                overlapped,
            )
        })
    }

    fn handle_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let handle = self.handle;
        self.overlapped(move |overlapped| unsafe {
            WriteFile(
                handle,
                buf.as_ptr(),
                buf.len() as u32,
                ptr::null_mut(),
                overlapped,
            )
        })
    }

    /// Runs one overlapped operation and waits for it, so a peer that never answers cannot block the caller.
    fn overlapped(&mut self, op: impl FnOnce(&mut OVERLAPPED) -> i32) -> io::Result<usize> {
        let handle = self.handle;
        let timeout = self.timeout.get();
        let event = unsafe { CreateEventW(ptr::null(), TRUE, 0, ptr::null()) };
        if event.is_null() {
            return Err(last_error());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let started = op(&mut overlapped);
        let code = raw_error();
        if started == 0 && code != ERROR_IO_PENDING {
            unsafe { CloseHandle(event) };
            return Err(last_error());
        }
        if started != 0 {
            // It finished inside the call. Such a completion never goes through the queue, so the event is not
            // signalled: waiting on it would burn the whole timeout (120s for one MCP call) on every write that
            // fits in the pipe's buffer, which is what made a call look like a hang.
            let mut transferred = 0u32;
            let ok = unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, FALSE) };
            unsafe { CloseHandle(event) };
            return if ok == 0 {
                Err(last_error())
            } else {
                Ok(transferred as usize)
            };
        }
        let waited =
            unsafe { WaitForSingleObject(event, timeout.as_millis().min(u32::MAX as u128) as u32) };
        if waited != WAIT_OBJECT_0 {
            unsafe {
                // Cancelling only asks: the kernel still owns `overlapped` until the operation has actually
                // finished, and this structure is on the stack of the function that is about to return. Waiting
                // for the cancelled operation is what makes it safe to leave.
                CancelIo(handle);
                let mut cancelled = 0u32;
                GetOverlappedResult(handle, &overlapped, &mut cancelled, TRUE);
                CloseHandle(event);
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the pipe did not answer in time",
            ));
        }
        let mut transferred = 0u32;
        let ok = unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, FALSE) };
        unsafe { CloseHandle(event) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(transferred as usize)
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.handle_read(buf)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.handle_write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PipeStream {
    fn drop(&mut self) {
        // Only close. `DisconnectNamedPipe` discards whatever the peer has not read yet, and the last thing
        // written here is the reply that peer is waiting for; closing leaves it in the pipe's buffer, and the
        // peer's next read then reports the end of the stream.
        unsafe { CloseHandle(self.handle) };
    }
}

// -- keeping the caller's pipes out of a child that outlives it ---------------------------------------------------- //

/// Makes this process's own standard handles non-inheritable while the value lives, and puts them back when it
/// drops.
///
/// Rust starts a child with `bInheritHandles = TRUE`, which hands it *every* inheritable handle of this process and
/// not only the three it is given as stdin, stdout and stderr. When this process was itself started with a pipe, its
/// own stdout and stderr are such handles, so a daemon that outlives the call keeps the caller's pipe open and
/// whoever reads that pipe never sees the end of it: `handfree mcp call` answers, exits, and the caller waits
/// forever. This value closes that for the one spawn it wraps.
pub struct SealedStdHandles(Vec<(HANDLE, u32)>);

impl SealedStdHandles {
    pub fn new() -> SealedStdHandles {
        let mut sealed = Vec::new();
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle = unsafe { GetStdHandle(id) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut flags = 0u32;
            if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
                continue;
            }
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
                sealed.push((handle, flags));
            }
        }
        SealedStdHandles(sealed)
    }
}

impl Drop for SealedStdHandles {
    fn drop(&mut self) {
        for (handle, flags) in self.0.drain(..) {
            unsafe {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT)
            };
        }
    }
}

// -- job objects: a process tree the kernel keeps together ----------------------------------------------------- //

/// A job object handle. Closing the last handle of a job created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
/// terminates every process still in it, which is the backstop for a harness that dies before it can kill
/// anything itself.
struct JobHandle(HANDLE);

// SAFETY: a HANDLE is a reference to a kernel object and is not tied to the thread that obtained it; the job API
// may be called from any thread.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl Drop for JobHandle {
    fn drop(&mut self) {
        // SAFETY: this is the handle `CreateJobObjectW` returned and `JobHandle` owns it exclusively.
        unsafe { CloseHandle(self.0) };
    }
}

/// The job each contained child belongs to, by pid, so `kill_tree(&Child)` finds it again without carrying a
/// wrapper type through every caller.
///
/// A pid is reused once its process is gone, so every path that reaps a child must also remove its entry:
/// `kill_tree` does, and `release` does for a command that ended on its own.
fn jobs() -> &'static Mutex<HashMap<u32, JobHandle>> {
    static JOBS: OnceLock<Mutex<HashMap<u32, JobHandle>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Sets (or clears) the one limit this module uses: kill every process in the job when its last handle closes.
fn set_kill_on_close(job: &JobHandle, on: bool) -> bool {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    if on {
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    }
    let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
    // SAFETY: `limits` is exactly the structure the class names, and `size` is its size.
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size,
        ) != 0
    }
}

/// An empty job, optionally armed to kill its members when the last handle closes.
fn create_job(kill_on_close: bool) -> Option<JobHandle> {
    // SAFETY: a null security descriptor asks for the default (current user, no inheritance); a null name asks
    // for an anonymous job.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return None;
    }
    let job = JobHandle(raw);
    set_kill_on_close(&job, kill_on_close).then_some(job)
}

/// Puts `child` in a job of its own and records it, returning false when the kernel refused (a policy, a parent
/// job that does not allow nesting) so the caller can fall back to the snapshot walk.
fn contain_with(child: &Child, kill_on_close: bool) -> bool {
    let Some(job) = create_job(kill_on_close) else {
        return false;
    };
    // SAFETY: the job and the process handle are both open, and the handle is valid for the life of `child`.
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) } == 0 {
        // `job` drops here, closing the handle of a job that has no members.
        return false;
    }
    let mut table = jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(previous) = table.insert(child.id(), job) {
        // The pid was reused while a stale entry survived: that job can only hold dead processes now.
        drop(previous);
    }
    true
}

/// Puts `child` in a job object of its own, with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and records it under its
/// pid for `kill_tree`. Every process the child creates joins the job too, without the child having to do
/// anything, and a process created just as the tree is being torn down is caught by the kernel rather than by an
/// enumeration that has already run.
///
/// Returns false when the job could not be created or the assignment was refused; `kill_tree` then falls back to
/// the Toolhelp32 walk, so a false here is not a failure to kill.
pub fn contain(child: &Child) -> bool {
    contain_with(child, true)
}

/// The same containment for a child that is meant to outlive this process (the persistent MCP daemon): it stays
/// in a job, so `kill_tree` can still reach it, but without `KILL_ON_JOB_CLOSE`. That flag means "leave nothing
/// behind when the harness dies", and the one process that must serve the next invocation is the exception.
pub fn contain_detached(child: &Child) -> bool {
    contain_with(child, false)
}

/// Forgets the job of a child that has been reaped normally. The kill-on-close limit is cleared first: a command
/// that ended on its own may have left a background process behind on purpose, and `proc::output` returns without
/// waiting for one. Closing the job handle then leaves that process alone, exactly as the Unix process group
/// does; the job object itself lives until its last member exits.
pub fn release(child: &Child) {
    let job = jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&child.id());
    if let Some(job) = job {
        set_kill_on_close(&job, false);
    }
}

/// Stops `child` and every process in its tree. True when the job did it; false when there was no job and the
/// parent→child snapshot was used instead.
pub fn kill_tree(child: &Child) -> bool {
    let job = jobs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&child.id());
    if let Some(job) = job {
        // SAFETY: `job` owns a live job handle; terminating a job never affects a process outside it.
        let terminated = unsafe { TerminateJobObject(job.0, 1) } != 0;
        // `job` drops here. For a kill-on-close job that also ends the members; for the detached daemon's job it
        // does not, which is why a failed call still gets the walk below rather than no kill at all.
        drop(job);
        if terminated {
            return true;
        }
        terminate_tree(child.id());
        return false;
    }
    terminate_tree(child.id());
    false
}

/// The fallback: the parent→child map from one Toolhelp32 snapshot, terminated deepest first.
fn terminate_tree(root: u32) {
    // SAFETY: a snapshot handle is closed below on every path; the process id is only a filter.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        // Without a snapshot the root is still worth killing: never return having done nothing.
        terminate_process(root);
        return;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry.dwSize` is set, which is the contract of both calls; the snapshot stays open until below.
    unsafe {
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID != 0 {
                    children
                        .entry(entry.th32ParentProcessID)
                        .or_default()
                        .push(entry.th32ProcessID);
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    // A parent is pushed before its children, so reversing the list terminates the deepest processes first: a
    // parent that dies first would only orphan the children, not stop them.
    let mut order = Vec::new();
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        order.push(pid);
        if let Some(kids) = children.get(&pid) {
            pending.extend(kids);
        }
    }
    for pid in order.into_iter().rev() {
        terminate_process(pid);
    }
}

/// Opens one process with the two rights the fallback needs and ends it. A process that exited or cannot be
/// opened is left alone: the tree is walked best-effort.
fn terminate_process(pid: u32) {
    // SAFETY: no handle is inherited; the returned handle is checked and closed on every path.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return;
    }
    // SAFETY: `handle` is a live process handle with PROCESS_TERMINATE. Waiting (bounded) means the process is
    // gone when the caller returns, rather than a kill that is merely queued.
    unsafe {
        TerminateProcess(handle, 1);
        WaitForSingleObject(handle, 2_000);
        CloseHandle(handle);
    }
}

// Keep the two console events named: a handler that ignores them would stop Ctrl-Break from reaching the runtime.
const _: [u32; 2] = [CTRL_C_EVENT, CTRL_BREAK_EVENT];
