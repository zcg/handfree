//! The platform layer: every operating-system detail the runtime needs, with a Unix and a Windows implementation of
//! each. The rest of the crate calls these and never names an OS.
//! | capability          | Unix                                 | Windows                                              |
//! |---------------------|--------------------------------------|------------------------------------------------------|
//! | shell for a command | `bash -lc`, else `sh -lc`            | `pwsh -NoProfile -Command`, else `powershell`         |
//! | stop a command      | SIGKILL to the child's process group | `TerminateJobObject`, Toolhelp32 tree as fallback    |
//! | Ctrl-C              | SIGINT handler                       | `SetConsoleCtrlHandler`                               |
//! | exclusive file lock | `flock`                              | `LockFileEx`                                          |
//! | private file        | mode 0600                            | an ACL that grants the current user alone             |
//! | home directory      | `$HOME`                              | `%USERPROFILE%`                                       |
//! | local time          | `localtime_r`                        | `GetTimeZoneInformation` + the UTC offset             |
//! | OS name for the model | `uname`, `sw_vers` on macOS        | `RtlGetVersion` + `%PROCESSOR_ARCHITECTURE%`          |
//! | daemon transport    | a 0600 Unix domain socket            | a named pipe with the same ACL rule                   |
//! | MCP server daemon   | `setsid` in the child                | `DETACHED_PROCESS`                                    |
//! | open a file or URL  | `open` / `xdg-open`                  | `ShellExecuteW`                                       |
//!
//! The Win32 entry points are declared here and linked from `kernel32`, `advapi32` and `ntdll`, which the Rust
//! standard library already links: the crate keeps to one static binary and adds no dependency for this.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

mod clipboard;
#[cfg(windows)]
mod clipboard_win;
pub mod notify;
#[cfg(windows)]
mod win;
pub use clipboard::{Clipboard, read_clipboard, read_clipboard_image};
#[cfg(all(windows, test))]
mod win_tests;

// ---- the home directory ------------------------------------------------------------------------------------- //

/// The user's home directory: `$HOME` on Unix, `%USERPROFILE%` on Windows.
pub fn user_home() -> PathBuf {
    #[cfg(unix)]
    let candidates = ["HOME"];
    #[cfg(windows)]
    let candidates = ["USERPROFILE", "HOME"];
    for var in candidates {
        if let Ok(dir) = std::env::var(var)
            && !dir.is_empty()
        {
            return PathBuf::from(dir);
        }
    }
    #[cfg(unix)]
    return PathBuf::from("/root");
    #[cfg(windows)]
    return std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\"));
}

// ---- finding a program --------------------------------------------------------------------------------------- //

/// `name` on the PATH, as `shutil.which` finds it: an executable file, and on Windows with one of the extensions of
/// `%PATHEXT%` when `name` has none.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    // `mut` is for the Windows branch below, which adds the `%PATHEXT%` spellings; Unix has one name.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut names: Vec<String> = vec![name.to_string()];
    #[cfg(windows)]
    if Path::new(name).extension().is_none() {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        names.extend(
            exts.split(';')
                .filter(|e| !e.is_empty())
                .map(|e| format!("{name}{}", e.to_lowercase())),
        );
    }
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in &names {
            let full = dir.join(candidate);
            if full.is_file() && is_executable(&full) {
                return Some(full);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

// ---- the shell a command runs in ---------------------------------------------------------------------------- //

/// The program and the arguments before the command: how FreeHand's one shell tool is run on this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// What to tell the model the commands run in, e.g. `bash -lc`.
    pub label: String,
}

/// The shell named by `configured` (`shell` in config.json), else the platform's default.
///
/// Unix runs `bash -lc`, as the tool description promises. Windows has no bash to promise, so PowerShell takes its
/// place: `pwsh` (PowerShell 7) when it is installed, else the `powershell` that ships with Windows. A configured
/// name that is not on the PATH is an error rather than a silent fallback, so a typo is reported and not run in a
/// different shell than the one asked for.
pub fn shell(configured: Option<&str>) -> Result<Shell, String> {
    let wanted = configured.map(str::trim).filter(|s| !s.is_empty());
    if let Some(name) = wanted {
        let direct = Path::new(name);
        if direct.is_file() {
            return Ok(shell_for(name, direct.to_path_buf()));
        }
        return match which(name) {
            Some(program) => Ok(shell_for(name, program)),
            None => Err(format!(
                "the shell {name} is not on the PATH; the command was not run"
            )),
        };
    }
    for name in default_shells() {
        if let Some(program) = which(name) {
            return Ok(shell_for(name, program));
        }
    }
    // Nothing on the PATH: hand the first default to the OS, which resolves it the same way and reports why it
    // cannot start it (this is what the Unix code did before, and it keeps a bare `bash` working in a container).
    let name = default_shells()[0];
    Ok(shell_for(name, PathBuf::from(name)))
}

#[cfg(unix)]
fn default_shells() -> &'static [&'static str] {
    &["bash", "sh"]
}

#[cfg(windows)]
fn default_shells() -> &'static [&'static str] {
    &["pwsh", "powershell"]
}

/// The arguments that run one command in `name`, and the label the model sees.
fn shell_for(name: &str, program: PathBuf) -> Shell {
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| name.to_lowercase());
    let base = base.trim_end_matches(".exe").to_string();
    match base.as_str() {
        "bash" | "sh" | "zsh" | "dash" | "ksh" => Shell {
            program,
            args: vec!["-lc".into()],
            label: format!("{base} -lc"),
        },
        "pwsh" | "powershell" => Shell {
            program,
            // -NoProfile: a profile would change what a command does depending on who runs it. -NonInteractive: a
            // command must never stop to ask a question no one can answer.
            args: vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
            ],
            label: format!("{base} -NoProfile -Command"),
        },
        "cmd" => Shell {
            program,
            args: vec!["/d".into(), "/s".into(), "/c".into()],
            label: "cmd /c".into(),
        },
        other => Shell {
            program,
            args: vec!["-c".into()],
            label: format!("{other} -c"),
        },
    }
}

/// The label of the shell a session would use, for the first message's environment block.
pub fn shell_label(configured: Option<&str>) -> String {
    shell(configured)
        .map(|s| s.label)
        .unwrap_or_else(|_| "no shell on the PATH".to_string())
}

/// How a command that should keep running is started in this shell, for the tool description.
///
/// The advice has to be the idiom of the shell the command actually runs in: `nohup ... &` is bash, and in
/// PowerShell it fails. A POSIX shell keeps the wording FreeHand uses, so nothing changes there.
pub fn background_hint(configured: Option<&str>) -> &'static str {
    match shell_family(configured) {
        Family::PowerShell => {
            "Start-Process -NoNewWindow -RedirectStandardOutput LOG -RedirectStandardError ERR CMD"
        }
        Family::Cmd => "start /b CMD > LOG 2>&1",
        _ => "nohup CMD > LOG 2>&1 &",
    }
}

/// The family a shell belongs to, which decides how the model is told to write commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// bash, sh, zsh, dash, ksh and anything else that takes `-c` the POSIX way.
    Posix,
    /// `pwsh` and `powershell`.
    PowerShell,
    /// `cmd`.
    Cmd,
}

pub fn shell_family(configured: Option<&str>) -> Family {
    let name = shell(configured)
        .map(|s| s.program.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let base = Path::new(&name)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let base = base.trim_end_matches(".exe");
    match base {
        "pwsh" | "powershell" => Family::PowerShell,
        "cmd" => Family::Cmd,
        _ => Family::Posix,
    }
}

/// What the shell is called in the model's own words, e.g. `PowerShell` or `bash`.
pub fn shell_name(configured: Option<&str>) -> String {
    match shell_family(configured) {
        Family::PowerShell => "PowerShell".to_string(),
        Family::Cmd => "cmd".to_string(),
        Family::Posix => shell(configured)
            .map(|s| {
                let base = s
                    .program
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                base.trim_end_matches(".exe").to_string()
            })
            .unwrap_or_else(|_| "bash".to_string()),
    }
}

// ---- running a command -------------------------------------------------------------------------------------- //

/// Makes `path` private to the current user: on Unix the mode bits (0600, or 0700 for a directory), on Windows an
/// ACL that grants the current user alone and drops the inherited entries, which is what makes a file private
/// there rather than merely unreadable by some.
pub fn restrict_to_current_user(path: &Path, directory: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if directory { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        win::restrict_to_current_user(path, directory)
    }
}

/// The mode `stat` would report for `path`, which `doctor` reads to decide whether a credentials file is private.
///
/// Windows has no mode bits, so the platform layer answers the question the ACL actually answers: 0600 when the
/// DACL grants the current user alone (what `restrict_to_current_user` writes), 0666 otherwise.
pub fn file_mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0)
    }
    #[cfg(windows)]
    {
        win::file_mode(path)
    }
}

/// Creates `path` and its parents as a private directory.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        // Created with 0700 rather than chmod'ed afterwards, as FreeHand does (`DirBuilder.mode(0o700)`): a
        // directory born with the umask's mode is one another user can walk `~/.freehand/mcp` through until the
        // chmod lands. The chmod still runs, for a directory that already existed with a wider mode.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        restrict_to_current_user(path, true)
    }
    #[cfg(windows)]
    {
        fs::create_dir_all(path)?;
        restrict_to_current_user(path, true)
    }
}

/// Puts the child in a process group of its own on Unix, so a timeout can reach everything it started. On
/// Windows the child gets no console of its own: this program is a GUI-subsystem executable, so a console
/// program it starts (git, a shell, a checker) would otherwise open a visible console window for each run.
/// The spawn sites also call `contain`, which puts the child in a job object.
pub fn detach_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Stops `child` and everything it started, through the job object `contain` assigned when it was spawned, or a
/// tree walk when it had none.
pub fn kill_tree(child: &Child) {
    #[cfg(unix)]
    {
        // The child leads its own process group, so this reaches everything it started.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    }
    #[cfg(windows)]
    {
        // The job object reaches the child and every process below it, including one created after this call
        // started; the kernel, not an enumeration, decides who is in the tree. `win::kill_tree` walks the tree
        // with Toolhelp32 only when no job could be assigned.
        win::kill_tree(child);
    }
}

/// Records `child` as a tree `kill_tree` must reach: a job object on Windows, the process group the command
/// already leads on Unix. Call it immediately after `spawn`.
///
/// On Windows a false answer means the job could not be assigned (a policy, a parent job without nesting); the
/// child is still killable, because `kill_tree` falls back to walking the parent→child map with Toolhelp32.
pub fn contain(child: &Child) -> bool {
    #[cfg(windows)]
    {
        win::contain(child)
    }
    #[cfg(unix)]
    {
        let _ = child;
        true
    }
}

/// Drops the containment record of a child that ended on its own, so its handle is not kept for the life of the
/// process. On Windows this closes the job and lets a background process the command left behind keep running;
/// on Unix the process group disappears with its leader.
pub fn release_tree(child: &Child) {
    #[cfg(windows)]
    {
        win::release(child);
    }
    #[cfg(unix)]
    {
        let _ = child;
    }
}

/// The exit status as FreeHand records it: the code, or the negated signal number when a signal ended the process
/// (which is how a killed command shows as -9).
pub fn exit_code(status: ExitStatus) -> i32 {
    let (code, signal) = exit_code_parts(status);
    code.unwrap_or_else(|| -signal.unwrap_or(0))
}

/// A process's status as `(code, signal)`; the signal is always `None` on Windows, which has no signals.
pub fn exit_code_parts(status: ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(windows)]
    {
        (status.code(), None)
    }
}

/// The MCP daemon starts without a terminal of its own and outlives the one it was started from.
pub fn detach_session(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no console is inherited and Ctrl-C does not reach it.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Starts `command` as a process of its own that outlives this one, without handing it the handles this process
/// inherited from whoever started it. Those handles are the caller's pipes: a child that keeps them open means the
/// caller never sees the end of its own output.
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    #[cfg(unix)]
    {
        detach_session(command);
        command.spawn()
    }
    #[cfg(windows)]
    {
        let sealed = win::SealedStdHandles::new();
        detach_session(command);
        let spawned = command.spawn();
        if let Ok(child) = &spawned {
            // Contained so `kill_tree` can still find it, but not kill-on-close: this child outlives the harness.
            win::contain_detached(child);
        }
        drop(sealed);
        spawned
    }
}

/// Opens a file or URL with the system's default application (`os.startfile` on Windows, `open` / `xdg-open`
/// elsewhere). It starts the program and returns at once.
pub fn open_with_default(target: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = std::ffi::OsStr::new(target)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            win::ShellExecuteW(
                std::ptr::null_mut(),
                std::ptr::null(),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        // ShellExecuteW returns an instance handle on success and an error code (32 or less) on failure.
        if handle as isize > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "the system could not open {target} (code {})",
                handle as isize
            )))
        }
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open")
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
    }
}

/// The user name a command runs as, for the tool description.
pub fn user_name() -> String {
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(name) = std::env::var(var)
            && !name.is_empty()
        {
            return name;
        }
    }
    #[cfg(unix)]
    {
        let pw = unsafe { libc::getpwuid(libc::getuid()) };
        if pw.is_null() {
            return "the current user".into();
        }
        unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(windows)]
    {
        "the current user".into()
    }
}

/// Random bytes for ids and nonces. Falls back to the clock when no source can be read, which happens on neither
/// platform.
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut source) = fs::File::open("/dev/urandom")
            && source.read_exact(&mut buf).is_ok()
        {
            return buf;
        }
    }
    #[cfg(windows)]
    {
        if win::random_bytes(&mut buf) {
            return buf;
        }
    }
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u64, |d| d.as_nanos() as u64);
    for byte in buf.iter_mut() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *byte = (state >> 33) as u8;
    }
    buf
}

/// Turns the terminal's echo on or off, so a key can be read without showing it. Returns false when there is no
/// terminal to change (a pipe, or a console that does not support it), which is not an error: the line is still read.
#[cfg(windows)]
static SAVED_CODEPAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The console reads and writes UTF-8 from here on, so a paste of Chinese or an emoji is not mangled by the
/// console's input code page. Does nothing when stdin/stdout is not a console. Put back by `restore_console`.
pub fn console_utf8() {
    #[cfg(windows)]
    {
        use std::sync::atomic::Ordering;
        if SAVED_CODEPAGE.load(Ordering::SeqCst) != 0 {
            return;
        }
        if let Some((input, output)) = win::console_utf8() {
            SAVED_CODEPAGE.store(((input as u64) << 32) | output as u64, Ordering::SeqCst);
        }
    }
}

/// The code pages the console had before `console_utf8`; harmless if it was never called.
pub fn restore_console() {
    #[cfg(windows)]
    {
        use std::sync::atomic::Ordering;
        let packed = SAVED_CODEPAGE.swap(0, Ordering::SeqCst);
        if packed != 0 {
            win::restore_console((packed >> 32) as u32, packed as u32);
        }
    }
}

pub fn set_echo(on: bool) -> bool {
    #[cfg(unix)]
    {
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut term) } != 0 {
            return false;
        }
        let mut changed = term;
        if on {
            changed.c_lflag |= libc::ECHO;
        } else {
            changed.c_lflag &= !libc::ECHO;
        }
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &changed) == 0 }
    }
    #[cfg(windows)]
    {
        win::set_echo(on)
    }
}

// ---- Ctrl-C ------------------------------------------------------------------------------------------------- //

static CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_cancel() {
    CANCELLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn cancel_requested() -> bool {
    CANCELLED.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn clear_cancel() {
    CANCELLED.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Repairs the environment a network call needs, before anything can use it. On Unix there is nothing to repair;
/// on Windows a process started with a cleared environment gets `SystemRoot` back, without which Winsock cannot
/// load its providers and every socket call fails with `WSAEPROVIDERFAILEDINIT` (10106).
pub fn prepare_process() {
    #[cfg(windows)]
    win::ensure_winsock_environment();
    // A terminal process must not give itself an AppUserModelID: Windows can then show an extra unclickable
    // taskbar/tray entry for it. Notifications (GUI) register the identity when they are actually used.
}

/// What the environment holds for a socket call, for an error that has to explain itself.
pub fn socket_environment() -> String {
    #[cfg(windows)]
    {
        win::winsock_environment()
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

/// Installs the Ctrl-C handler. Every wait in the runtime checks the flag, so one Ctrl-C is enough.
pub fn install_sigint() {
    #[cfg(unix)]
    unsafe {
        extern "C" fn on_sigint(_: libc::c_int) {
            request_cancel();
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as *const () as usize;
        // No SA_RESTART: a blocked network read fails with EINTR instead of resuming, so a cancel is noticed at once.
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
    #[cfg(windows)]
    win::install_console_ctrl_handler();
}

// ---- an exclusive lock on a file ---------------------------------------------------------------------------- //

/// An exclusive lock on `path` for as long as the value lives: `flock` on Unix, `LockFileEx` on Windows. Both are
/// released by the OS when the process ends, so a crashed session never leaves a lock behind.
pub struct FileLock {
    file: fs::File,
}

impl FileLock {
    /// `None` when another process holds the lock and `wait` is false.
    pub fn acquire(path: &Path, wait: bool) -> io::Result<Option<FileLock>> {
        Self::acquire_kind(path, wait, false)
    }

    /// A shared lock: other shared holders may keep theirs, while an exclusive `acquire` waits or fails.
    pub fn acquire_shared(path: &Path, wait: bool) -> io::Result<Option<FileLock>> {
        Self::acquire_kind(path, wait, true)
    }

    fn acquire_kind(path: &Path, wait: bool, shared: bool) -> io::Result<Option<FileLock>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .read(true)
                .open(path)
        };
        let file = match open() {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // A lock file inside a directory that was made private without inheritable entries was born with
                // an empty DACL: nobody, not even its owner, may open it, and every command that takes this lock
                // fails with "access denied" for as long as it exists. Its owner can still replace the ACL, so
                // that is tried once before giving up; a file that belongs to somebody else is left alone and the
                // original error is what the caller sees.
                if restrict_to_current_user(path, false).is_err() {
                    return Err(e);
                }
                open()?
            }
            Err(e) => return Err(e),
        };
        let locked = if shared {
            lock_file_kind(&file, wait, true)?
        } else {
            lock_file(&file, wait)?
        };
        if locked {
            Ok(Some(FileLock { file }))
        } else {
            Ok(None)
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unlock_file(&self.file);
    }
}

#[cfg(unix)]
fn lock_file(file: &fs::File, wait: bool) -> io::Result<bool> {
    lock_file_kind(file, wait, false)
}

#[cfg(unix)]
fn lock_file_kind(file: &fs::File, wait: bool, shared: bool) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let base = if shared { libc::LOCK_SH } else { libc::LOCK_EX };
    let flags = if wait { base } else { base | libc::LOCK_NB };
    if unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(true)
}

#[cfg(unix)]
fn unlock_file(file: &fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

#[cfg(windows)]
fn lock_file(file: &fs::File, wait: bool) -> io::Result<bool> {
    win::lock_file(file, wait)
}

#[cfg(windows)]
fn lock_file_kind(file: &fs::File, wait: bool, shared: bool) -> io::Result<bool> {
    if shared {
        win::lock_file_shared(file, wait)
    } else {
        win::lock_file(file, wait)
    }
}

#[cfg(windows)]
fn unlock_file(file: &fs::File) {
    win::unlock_file(file);
}

// ---- time --------------------------------------------------------------------------------------------------- //

/// How many names point at this open file's data, where the platform can say.
pub fn link_count(file: &fs::File) -> io::Result<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink().min(u32::MAX as u64) as u32)
    }
    #[cfg(windows)]
    {
        win::link_count(file)
    }
}

/// `%Y-%m-%dT%H:%M:%SZ` of a Unix time.
pub fn iso_utc(seconds: f64) -> String {
    let whole = seconds.floor() as i64;
    match jiff::Timestamp::from_second(whole) {
        Ok(ts) => {
            let dt = ts.to_zoned_datetime(jiff::tz::TimeZone::UTC).datetime();
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                dt.year() as i32,
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            )
        }
        // A timestamp outside jiff's range: fall back to the plain arithmetic so a far-future or far-past file
        // time still prints something rather than failing the command it belongs to.
        Err(_) => {
            let (year, month, day, hour, minute, second) = civil_from_unix(whole);
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        }
    }
}

/// The broken-down local time, with the offset from UTC in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub gmtoff: i64,
}

pub fn local_time(seconds: f64) -> LocalTime {
    let whole = seconds.floor() as i64;
    match jiff::Timestamp::from_second(whole) {
        Ok(ts) => {
            // `TimeZone::system()` honours `TZ` (IANA name or POSIX string) and falls back to the machine's zone,
            // which is what FreeHand's `time.localtime` does on every platform.
            let zdt = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
            let dt = zdt.datetime();
            LocalTime {
                year: dt.year() as i32,
                month: dt.month() as u32,
                day: dt.day() as u32,
                hour: dt.hour() as u32,
                minute: dt.minute() as u32,
                second: dt.second() as u32,
                gmtoff: zdt.offset().seconds() as i64,
            }
        }
        Err(_) => {
            let (year, month, day, hour, minute, second) = civil_from_unix(whole);
            LocalTime {
                year,
                month,
                day,
                hour,
                minute,
                second,
                gmtoff: 0,
            }
        }
    }
}

impl LocalTime {
    /// `%Y%m%d-%H%M%S`
    pub fn compact(&self) -> String {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `%H:%M:%S`, as FreeHand stamps a harness log line; `iso` needs the seconds.
    pub fn clock(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }

    /// `%Y-%m-%d`
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `%H:%M`, the clock a session list shows.
    pub fn minutes(&self) -> String {
        format!("{} {:02}:{:02}", self.date(), self.hour, self.minute)
    }

    /// `%Y-%m-%dT%H:%M:%S%z`
    pub fn iso(&self) -> String {
        let sign = if self.gmtoff < 0 { '-' } else { '+' };
        let off = self.gmtoff.abs();
        format!(
            "{}T{}{sign}{:02}{:02}",
            self.date(),
            self.clock(),
            off / 3600,
            off % 3600 / 60
        )
    }
}

/// The calendar date and time of a Unix timestamp, for the out-of-range fallback only: `jiff` covers every
/// timestamp a real file or session carries. Howard Hinnant's `civil_from_days`.
fn civil_from_unix(seconds: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (if month <= 2 { y + 1 } else { y }) as i32;
    (
        year,
        month,
        day,
        (rest / 3_600) as u32,
        (rest % 3_600 / 60) as u32,
        (rest % 60) as u32,
    )
}

// ---- the OS as the model is told about it ------------------------------------------------------------------- //

/// `(system, release, machine)`, as `platform.system()`, `platform.release()` and `platform.machine()` report them.
pub fn os_info() -> (String, String, String) {
    #[cfg(unix)]
    {
        let mut info: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut info) } != 0 {
            return ("Linux".into(), String::new(), String::new());
        }
        let field = |chars: &[libc::c_char]| {
            unsafe { std::ffi::CStr::from_ptr(chars.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        (
            field(&info.sysname),
            field(&info.release),
            field(&info.machine),
        )
    }
    #[cfg(windows)]
    {
        win::os_info()
    }
}

/// The macOS product version, for the OS line of the first message.
pub fn macos_version() -> String {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        String::new()
    }
}

// ---- the transport of the MCP daemon ------------------------------------------------------------------------ //

/// The address a daemon listens on: a file path on Unix, a named pipe on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketAddr {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Pipe(String),
}

impl SocketAddr {
    /// A file name that belongs to this address and to no other, for the lock that decides which process starts
    /// the daemon behind it. On Windows the pipe itself lives in the pipe namespace and has no file, so the
    /// name is derived from it; on Unix it is the socket's own path.
    pub fn lock_file_name(&self) -> String {
        match self {
            #[cfg(unix)]
            SocketAddr::Unix(path) => {
                format!(
                    "{}.lock",
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            }
            #[cfg(windows)]
            SocketAddr::Pipe(name) => {
                let stem = name.rsplit('\\').next().unwrap_or(name);
                format!("{stem}.lock")
            }
        }
    }

    /// Removes the address so a new daemon can bind it.
    /// What the socket path currently is, so a dying daemon or a racing client never removes a fresh one.
    /// A named pipe has no file: its identity is nothing, and `remove_if` does nothing for it either.
    pub fn identity(&self) -> Option<(u64, u64)> {
        match self {
            #[cfg(unix)]
            SocketAddr::Unix(path) => {
                use std::os::unix::fs::MetadataExt;
                let meta = fs::metadata(path).ok()?;
                Some((meta.dev(), meta.ino()))
            }
            #[cfg(windows)]
            SocketAddr::Pipe(_) => None,
        }
    }

    /// Removes the address only when it is still the one `identity` saw.
    pub fn remove_if(&self, identity: Option<(u64, u64)>) {
        #[cfg(windows)]
        let _ = identity; // a named pipe has no file to remove
        match self {
            #[cfg(unix)]
            SocketAddr::Unix(_) if identity.is_some() && self.identity() == identity => {
                self.remove();
            }
            #[cfg(unix)]
            SocketAddr::Unix(_) => {}
            #[cfg(windows)]
            SocketAddr::Pipe(_) => {}
        }
    }

    pub fn remove(&self) {
        match self {
            #[cfg(unix)]
            SocketAddr::Unix(path) => {
                let _ = fs::remove_file(path);
            }
            // A named pipe has no file to remove: the last handle closes it, and a stale name is harmless because
            // binding creates a new instance.
            #[cfg(windows)]
            SocketAddr::Pipe(_) => {}
        }
    }
}

/// The address of the daemon that keeps the stdio MCP server `short` (with the spec hash `sig`) alive. Both
/// platforms make it private to the user who started it.
pub fn daemon_addr(short: &str, sig: &str) -> SocketAddr {
    #[cfg(unix)]
    {
        const SOCKET_PATH_LIMIT: usize = 96;
        let root = crate::home::home().join("mcp");
        let _ = create_private_dir(&root);
        let path = root.join(format!("{short}-{sig}.sock"));
        // A socket name that long cannot be bound, so a deep home sends the daemon to the temp directory; the
        // address is recorded beside the home either way, because nothing else can tell where to connect.
        let socket = if path.as_os_str().len() > SOCKET_PATH_LIMIT {
            std::env::temp_dir().join(format!("handfree-mcp-{}-{sig}.sock", user_id()))
        } else {
            path
        };
        let _ = std::fs::write(
            root.join(format!("{short}-{sig}.addr")),
            socket.to_string_lossy().as_bytes(),
        );
        SocketAddr::Unix(socket)
    }
    #[cfg(windows)]
    {
        // The pipe namespace is shared by every user of the machine, so the name carries the user's SID as well as
        // the spec hash: two users never reach each other's daemon, and the ACL keeps the other out of this one.
        let owner: String = win::current_user_sid()
            .unwrap_or_else(|| std::env::var("USERNAME").unwrap_or_default())
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        SocketAddr::Pipe(format!(r"\\.\pipe\handfree-mcp-{owner}-{sig}-{short}"))
    }
}

#[cfg(unix)]
fn user_id() -> u32 {
    unsafe { libc::getuid() }
}

/// The listening end of a daemon socket.
pub struct Listener(imp::Listener);

impl Listener {
    /// Binds `addr`, private to the current user. `None` when the address cannot be taken.
    pub fn bind(addr: &SocketAddr) -> Option<Listener> {
        imp::Listener::bind(addr).map(Listener)
    }

    /// Waits up to `poll` for a connection. `None` on timeout or when the listener is closed.
    pub fn accept(&mut self, poll: Duration) -> Option<Stream> {
        self.0.accept(poll)
    }
}

/// A connected end of a daemon socket. Both platforms frame one request as one line, as the Unix daemon always has.
pub struct Stream(imp::Stream);

impl Stream {
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.0.set_timeout(timeout);
    }

    /// Reads one request: everything up to the first newline.
    pub fn read_request(&mut self) -> Vec<u8> {
        self.0.read_request()
    }

    pub fn write_all(&mut self, data: &[u8]) {
        self.0.write_all(data);
    }
}

/// Connects to a daemon listening at `addr`.
pub fn connect(addr: &SocketAddr, timeout: Duration) -> io::Result<Stream> {
    imp::Stream::connect(addr, timeout).map(Stream)
}

#[cfg(unix)]
mod imp {
    use super::SocketAddr;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    pub struct Listener(UnixListener);

    impl Listener {
        pub fn bind(addr: &SocketAddr) -> Option<Listener> {
            let SocketAddr::Unix(path) = addr;
            // Private from the moment it exists: bind under a umask of 0177, then set 0600 for good measure.
            let old_umask = unsafe { libc::umask(0o177) };
            let bound = UnixListener::bind(path);
            unsafe { libc::umask(old_umask) };
            let listener = bound.ok()?;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            listener.set_nonblocking(true).ok()?;
            Some(Listener(listener))
        }

        pub fn accept(&mut self, poll: Duration) -> Option<super::Stream> {
            let accepted = self.0.accept();
            // The listener is non-blocking, so an empty poll is `WouldBlock` at once. Wait `poll` here, as the
            // Windows listener does: both callers `continue` on `None` without sleeping, so returning immediately
            // would spin a core for as long as the daemon or the ACP broker lives.
            if accepted
                .as_ref()
                .err()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
            {
                std::thread::sleep(poll);
            }
            let (conn, _) = accepted.ok()?;
            let _ = conn.set_nonblocking(false);
            Some(super::Stream(Stream(conn)))
        }
    }

    pub struct Stream(UnixStream);

    impl Stream {
        pub fn connect(addr: &SocketAddr, timeout: Duration) -> std::io::Result<Stream> {
            let SocketAddr::Unix(path) = addr;
            let stream = UnixStream::connect(path)?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
            Ok(Stream(stream))
        }

        pub fn set_timeout(&self, timeout: Duration) {
            let _ = self.0.set_read_timeout(Some(timeout));
            let _ = self.0.set_write_timeout(Some(timeout));
        }

        pub fn read_request(&mut self) -> Vec<u8> {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 65536];
            while !buf.ends_with(b"\n") {
                match self.0.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            buf
        }

        pub fn write_all(&mut self, data: &[u8]) {
            let _ = self.0.write_all(data);
        }
    }
}

#[cfg(windows)]
mod imp {
    //! On Windows the same two types are named pipes.
    use super::{SocketAddr, win};
    use std::time::Duration;

    pub struct Listener(win::PipeListener);

    impl Listener {
        pub fn bind(addr: &SocketAddr) -> Option<Listener> {
            let SocketAddr::Pipe(name) = addr;
            win::PipeListener::bind(name).map(Listener)
        }

        pub fn accept(&mut self, poll: Duration) -> Option<super::Stream> {
            self.0.accept(poll).map(|pipe| super::Stream(Stream(pipe)))
        }
    }

    pub struct Stream(win::PipeStream);

    impl Stream {
        pub fn connect(addr: &SocketAddr, timeout: Duration) -> std::io::Result<Stream> {
            let SocketAddr::Pipe(name) = addr;
            win::PipeStream::connect(name, timeout).map(Stream)
        }

        pub fn set_timeout(&self, timeout: Duration) {
            self.0.set_timeout(timeout);
        }

        pub fn read_request(&mut self) -> Vec<u8> {
            self.0.read_request()
        }

        pub fn write_all(&mut self, data: &[u8]) {
            let _ = self.0.write_all(data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the model is told about a shell has to be true of that shell: `nohup ... &` does not start a
    /// background job in PowerShell, and `Start-Process` does not exist in bash.
    #[test]
    fn each_shell_family_gets_its_own_wording() {
        for (configured, family, background) in [
            (Some("pwsh"), Family::PowerShell, "Start-Process"),
            (Some("powershell"), Family::PowerShell, "Start-Process"),
            (Some("cmd"), Family::Cmd, "start /b"),
            (Some("bash"), Family::Posix, "nohup"),
            (Some("sh"), Family::Posix, "nohup"),
        ]
        // `pwsh`, `powershell` and `cmd` are only found through the PATH, so those cases say nothing on a system
        // that has none of them: a missing shell is reported, not silently replaced. Windows-only.
        .into_iter()
        .filter(|(c, ..)| cfg!(windows) || matches!(c, Some("bash") | Some("sh")))
        {
            assert_eq!(shell_family(configured), family, "{configured:?}");
            assert!(
                background_hint(configured).contains(background),
                "{configured:?}"
            );
        }
        assert_eq!(shell_label(Some("bash")), "bash -lc");
        assert_eq!(shell_name(Some("bash")), "bash");
        if cfg!(windows) {
            assert_eq!(shell_label(Some("cmd")), "cmd /c");
            assert!(shell_label(Some("pwsh")).starts_with("pwsh -NoProfile"));
            assert_eq!(shell_name(Some("pwsh")), "PowerShell");
            assert_eq!(shell_name(Some("cmd")), "cmd");
        }
    }

    /// With no `shell` setting the platform default applies, and the wording follows it rather than assuming bash.
    #[test]
    fn the_default_shell_decides_the_default_wording() {
        let family = shell_family(None);
        let expected = match family {
            Family::Posix => "nohup",
            Family::PowerShell => "Start-Process",
            Family::Cmd => "start /b",
        };
        assert!(background_hint(None).contains(expected), "{family:?}");
        assert_eq!(shell_family(None), shell_family(Some(default_shells()[0])));
    }

    /// FreeHand's `time.strftime("%Y-%m-%dT%H:%M:%S%z")` for a session's `created` and `%H:%M:%S` for a harness log
    /// line: the seconds are part of both, and `iso` is built from `clock`. They were dropped once.
    #[test]
    fn a_timestamp_keeps_its_seconds() {
        let t = LocalTime {
            year: 2026,
            month: 12,
            day: 8,
            hour: 9,
            minute: 5,
            second: 7,
            gmtoff: 3600,
        };
        assert_eq!(t.clock(), "09:05:07");
        assert_eq!(t.iso(), "2026-12-08T09:05:07+0100");
        assert_eq!(t.minutes(), "2026-12-08 09:05");
    }

    /// A shell that is not on the PATH is reported, not silently replaced by another one.
    #[test]
    fn an_unknown_shell_is_an_error_rather_than_a_fallback() {
        assert!(shell(Some("no-such-shell-anywhere")).is_err());
        assert_eq!(
            shell_label(Some("no-such-shell-anywhere")),
            "no shell on the PATH"
        );
    }
}
