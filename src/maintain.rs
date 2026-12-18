//! `handfree doctor`, `handfree gc` and `handfree update`: what FreeHand's cli.py does under the same names, with
//! its words, so both tools can be compared line by line.
use crate::cliargs;
use crate::config::Config;
use crate::home;
use crate::platform;
use crate::pyjson;
use crate::settings;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The distribution name; the command and the package are called freehand.
const DIST: &str = "freehand-ai";
/// Where install.sh builds it from; not on PyPI yet.
const SOURCE: &str = "git+https://github.com/microsoft/FreeHand";
/// What FreeHand writes beside a session moved to the trash.
const TRASHED_AT: &str = ".trashed-at";

/// Every byte under `path` (the file itself, or everything below a directory), as FreeHand's `_dir_bytes` counts it.
pub fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if crate::safepath::is_link(&meta) {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if crate::safepath::is_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// FreeHand's `_fmt_bytes`: `123 B` under a kilobyte, else one decimal and a unit.
pub fn fmt_bytes(n: u64) -> String {
    let mut n = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{} B", n as u64)
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    format!("{} B", n as u64)
}

/// The directory entries of `path`, in the order Python's `sorted(iterdir())` gives them.
fn sorted_entries(path: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries
}

/// The names `home.glob("web.log.*")` matches.
fn rotated_logs(home: &Path) -> Vec<PathBuf> {
    sorted_entries(home)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("web.log.") && n.len() > "web.log.".len())
        })
        .collect()
}

/// What `handfree update` runs, judged by what installed it; `None` for a source checkout.
///
/// FreeHand asks the interpreter where its own package lives: one under `site-packages` was installed by uv, pipx or
/// pip, anything else is a checkout. A Rust binary has no `sys.prefix`, so the question is asked of the executable: a
/// build that sits in a `site-packages` directory belongs to the installed distribution (a wheel that ships both),
/// and the file that says which tool put it there is looked for beside it.
fn update_command(exe: &Path) -> Option<Vec<String>> {
    let resolved = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    if !resolved
        .components()
        .any(|c| c.as_os_str() == "site-packages")
    {
        return None;
    }
    let prefix = resolved.parent().unwrap_or(Path::new("."));
    if prefix.join("uv-receipt.toml").exists() {
        return Some(vec![
            "uv".into(),
            "tool".into(),
            "upgrade".into(),
            DIST.into(),
        ]);
    }
    if prefix.join("pipx_metadata.json").exists() {
        return Some(vec!["pipx".into(), "upgrade".into(), DIST.into()]);
    }
    // pip keeps an installation from a Git URL whose version has not changed, which is most new commits, so it is
    // told to reinstall. The interpreter to run pip with is the one that owns this installation.
    let python = python_beside(prefix);
    Some(vec![
        python,
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--upgrade".into(),
        "--force-reinstall".into(),
        SOURCE.into(),
    ])
}

/// FreeHand runs `sys.executable -m pip`: the interpreter of the environment the package is installed in, which on
/// Unix is the `bin` (or `Scripts`) directory above `site-packages`. Nothing is guessed on Windows, where the layout
/// differs: `$FREEHAND_PYTHON` names it, else `python` on the PATH.
fn python_beside(prefix: &Path) -> String {
    if let Ok(named) = std::env::var("FREEHAND_PYTHON")
        && !named.is_empty()
    {
        return named;
    }
    if cfg!(unix)
        && let Some(bin) = prefix
            .parent()
            .and_then(Path::parent)
            .and_then(|env| env.file_name())
            .map(|n| n.to_string_lossy().into_owned())
        && (bin == "bin" || bin == "Scripts")
        && let Some(env) = prefix
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
    {
        let candidate = env.join("bin").join("python3");
        if candidate.is_file() {
            return candidate.display().to_string();
        }
    }
    "python".to_string()
}

/// A doctor row: the mark, the label padded to 16 columns, the detail.
fn row(mark: &str, label: &str, detail: &str) -> String {
    let padded = if label.chars().count() >= 16 {
        label.to_string()
    } else {
        format!("{label:<16}")
    };
    format!("  {mark} {padded} {detail}")
}

/// `sys.platform`, which the doctor's first line names.
fn platform_name() -> String {
    if cfg!(target_os = "macos") {
        return "darwin".into();
    }
    if cfg!(windows) {
        return "win32".into();
    }
    let (system, _, _) = platform::os_info();
    system.to_lowercase()
}

/// How this platform reads clipboard images, for the doctor row.
fn clipboard_label() -> String {
    if cfg!(target_os = "macos") {
        "osascript".to_string()
    } else if cfg!(windows) {
        "native".to_string()
    } else {
        platform::which("wl-paste")
            .or_else(|| platform::which("xclip"))
            .map_or_else(|| "none".to_string(), |p| p.display().to_string())
    }
}

/// Remove user information from a proxy URL before it is shown in a support diagnostic.
fn proxy_display(value: &str) -> String {
    let scheme = value.find("://").filter(|at| {
        let name = &value[..*at];
        name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let start = scheme.map_or(0, |at| at + 3);
    // Up to the last "@", as urllib reads a proxy: a password may hold "#", "?", "/" or "@" unencoded.
    match value.rfind('@').filter(|at| *at >= start) {
        Some(at) => format!("{}***{}", &value[..start], &value[at..]),
        None => value.to_string(),
    }
}

/// Offline environment and security self-check: zero API calls, zero cost.
pub fn run_doctor(args: &[String]) -> i32 {
    if let Err(code) = cliargs::parse("doctor", args, &[], &[]) {
        return code;
    }
    let mut ok = true;
    let mut lines: Vec<String> = vec![];
    lines.push(format!(
        "handfree {} doctor ({})",
        crate::cli::VERSION,
        platform_name()
    ));
    // 1. Git (needed for /undo snapshots and @file indexing)
    match platform::which("git") {
        Some(git_bin) => {
            let ver = Command::new(&git_bin)
                .arg("--version")
                .stdin(Stdio::null())
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            lines.push(row("✓", "git", &ver));
        }
        None => lines.push(row("!", "git", "not found (/undo snapshots disabled)")),
    }
    // 2. Credentials & private file permissions
    let cwd = std::env::current_dir().unwrap_or_default();
    let cfg = match settings::new_config(&cwd, true, &serde_json::Map::new()) {
        Ok(cfg) => Config(cfg),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    // 3. Shell — the one the commands run in, which is the configured `shell` and not whatever the platform
    // would have picked. `platform::shell` resolves the setting the same way the bash tool does, so this row and
    // the commands agree; a configured shell that is not installed is an error rather than a fallback to another
    // shell, and `ok` is cleared so the exit code says the machine is not ready to run anything.
    let configured = cfg.text("shell");
    match platform::shell(configured) {
        Ok(shell) => {
            let source = if configured.is_some() {
                "configured"
            } else {
                "platform default"
            };
            lines.push(row(
                "✓",
                "shell",
                &format!("{} ({source}, {})", shell.program.display(), shell.label),
            ));
        }
        Err(problem) => {
            ok = false;
            lines.push(row("✗", "shell", &problem));
        }
    }
    let prob = settings::credentials_problem(&cfg);
    if prob.is_some() {
        ok = false;
    }
    lines.push(row(
        if prob.is_none() { "✓" } else { "✗" },
        "credentials",
        if prob.is_none() {
            "configured"
        } else {
            "not configured — run `handfree login` or set an API key"
        },
    ));
    let home = home::home();
    for fname in ["auth.json", "web.json"] {
        let fp = home.join(fname);
        if !fp.exists() {
            continue;
        }
        let mode = platform::file_mode(&fp);
        let safe = mode & 0o077 == 0;
        if !safe {
            ok = false;
        }
        // Python prints `oct(mode)`, which carries the `0o` prefix: `mode 0o600`, not `mode 600`.
        let shown = if safe {
            format!("mode 0o{mode:o}")
        } else {
            format!(
                "mode 0o{mode:o} (too open; run `chmod 600 {}`)",
                fp.display()
            )
        };
        lines.push(row(if safe { "✓" } else { "✗" }, fname, &shown));
    }
    // 4. Proxy & tools
    let proxies: Vec<String> = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"]
        .iter()
        .filter_map(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| format!("{k}={}", proxy_display(&v)))
        })
        .collect();
    let proxy = if proxies.is_empty() {
        "none".to_string()
    } else {
        proxies.join(", ")
    };
    lines.push(row("✓", "proxy", &proxy));
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "unset".into());
    let clip = clipboard_label();
    let node = if platform::which("node").is_some() {
        "yes"
    } else {
        "no"
    };
    lines.push(row(
        "✓",
        "tools",
        &format!("editor={editor}, clipboard={clip}, node={node}"),
    ));
    // 5. Disk usage under ~/.freehand
    let sizes: Vec<(&str, u64)> = ["sessions", "trace", "snapshots", "trash", "web.log"]
        .iter()
        .map(|name| (*name, dir_bytes(&home.join(name))))
        .collect();
    let total: u64 = sizes.iter().map(|(_, v)| *v).sum();
    let parts: Vec<String> = sizes
        .iter()
        .filter(|(_, v)| *v > 0)
        .map(|(k, v)| format!("{k} {}", fmt_bytes(*v)))
        .collect();
    let detail = if parts.is_empty() {
        "0 B (empty)".to_string()
    } else {
        format!("{} ({})", fmt_bytes(total), parts.join(", "))
    };
    let over = total as f64 > 1e9;
    lines.push(row(
        if over { "!" } else { "✓" },
        "disk",
        &format!("{detail}{}", if over { " — run `handfree gc`" } else { "" }),
    ));
    for line in &lines {
        println!("{line}");
    }
    i32::from(!ok)
}

/// Reclaim disk space under ~/.freehand (old trash, orphan traces, stale snapshots, rotated logs, old outputs).
pub fn run_gc(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("gc", args, &["--days"], &["--dry-run"]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let days = match parsed
        .value("--days")
        .map(|d| d.parse::<f64>().map_err(|_| d.to_string()))
    {
        Some(Err(text)) => {
            return cliargs::usage_error(
                "gc",
                &format!("argument --days: invalid float value: '{text}'"),
            );
        }
        Some(Ok(d)) => d,
        None => 30.0,
    };
    let dry = parsed.flag("--dry-run");
    let home = home::home();
    let cutoff = home::now() - days.max(0.0) * 86400.0;
    let mut freed: u64 = 0;
    let mut actions: Vec<String> = vec![];

    /// Removes *path*, which must be inside Freehand's home through real folders only: a link on the way (a
    /// session's log/ pointing elsewhere, say) is never followed, and a link itself is removed, not its target.
    fn remove(
        path: &Path,
        label: &str,
        dry: bool,
        freed: &mut u64,
        actions: &mut Vec<String>,
        home: &Path,
    ) {
        if crate::safepath::check_within(home, path, false).is_err() {
            actions.push(format!(
                "  skipped {label}: it is reached through a link or is not under {}",
                home.display()
            ));
            return;
        }
        let link = crate::safepath::is_link_path(path);
        let size = if link { 0 } else { dir_bytes(path) };
        *freed += size;
        actions.push(format!(
            "  {} {label} ({})",
            if dry { "would remove" } else { "removed" },
            fmt_bytes(size)
        ));
        if !dry && let Err(e) = crate::safepath::remove(home, path) {
            actions.push(format!("  could not remove {label}: {e}"));
        }
    }

    /// Whether another process holds this session's turn lock. If it does (or the lock cannot be taken), a
    /// cleanup must leave the folder and its outputs alone: deleting them under a running turn loses records.
    fn session_is_locked(dir: &Path) -> bool {
        let lock_path = dir.join(".state").join("session.lock");
        // Do not create a lock file just to ask: `gc --dry-run` must not change the tree, and a session that never
        // ran has no lock to contend with.
        if !lock_path.is_file() {
            return false;
        }
        match home::FileLock::acquire(&lock_path, false) {
            Ok(Some(lock)) => {
                drop(lock);
                false
            }
            Ok(None) => true,
            Err(_) => true,
        }
    }

    // 1. Trash entries older than --days
    let trash = home.join("trash");
    let mut trashed_ids: Vec<String> = vec![];
    if trash.is_dir() {
        for entry in sorted_entries(&trash) {
            let Some(name) = entry
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let trashed_at =
                match home::mtime(&entry.join(TRASHED_AT)).or_else(|| home::mtime(&entry)) {
                    Some(t) => t,
                    None => continue,
                };
            if trashed_at < cutoff {
                if session_is_locked(&entry) {
                    actions.push(format!("  skipped trash/{name}: the session is in use"));
                    continue;
                }
                remove(
                    &entry,
                    &format!("trash/{name}"),
                    dry,
                    &mut freed,
                    &mut actions,
                    &home,
                );
            } else {
                // A session in the trash can still be moved back, so its trace stays with it. A name clash in
                // the trash adds "-<unix time>" to the session's name.
                trashed_ids.push(name.clone());
                if let Some((head, tail)) = name.rsplit_once('-')
                    && !head.is_empty()
                    && tail.len() == 10
                    && tail.chars().all(|c| c.is_ascii_digit())
                {
                    trashed_ids.push(head.to_string());
                }
            }
        }
    }
    // 2. Orphaned traces (session deleted)
    let sess_dir = home::sessions_dir();
    let mut known_ids: Vec<String> = if sess_dir.is_dir() {
        sorted_entries(&sess_dir)
            .into_iter()
            .filter(|p| p.is_dir())
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect()
    } else {
        vec![]
    };
    known_ids.extend(trashed_ids);
    let trace_root = home.join("trace");
    if trace_root.is_dir() {
        for entry in sorted_entries(&trace_root) {
            let Some(name) = entry
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if entry.is_dir() && !known_ids.contains(&name) {
                remove(
                    &entry,
                    &format!("trace/{name} (orphaned)"),
                    dry,
                    &mut freed,
                    &mut actions,
                    &home,
                );
            }
        }
    }
    // 3. Large tool outputs in sessions older than --days
    if sess_dir.is_dir() {
        for entry in sorted_entries(&sess_dir) {
            let Some(name) = entry
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let out_dir = entry.join("log").join("outputs");
            if !out_dir.is_dir() {
                continue;
            }
            let meta_json = entry.join(".state").join("meta.json");
            let mtime = match home::mtime(&meta_json).or_else(|| home::mtime(&entry)) {
                Some(t) => t,
                None => continue,
            };
            let has_files = fs::read_dir(&out_dir)
                .map(|mut r| r.next().is_some())
                .unwrap_or(false);
            if mtime < cutoff && has_files {
                if session_is_locked(&entry) {
                    actions.push(format!(
                        "  skipped sessions/{name}/log/outputs: the session is in use"
                    ));
                    continue;
                }
                remove(
                    &out_dir,
                    &format!("sessions/{name}/log/outputs"),
                    dry,
                    &mut freed,
                    &mut actions,
                    &home,
                );
            }
        }
    }
    // 4. Stale snapshot repos (workdir gone) + git gc --auto on active ones
    let snaps = home.join("snapshots");
    if snaps.is_dir() && !crate::safepath::is_link_path(&snaps) {
        for repo in sorted_entries(&snaps) {
            if crate::safepath::is_link_path(&repo) || !repo.is_dir() {
                continue; // a snapshot repository is a real folder Freehand made
            }
            let Some(name) = repo
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let wf = repo.join("workdir");
            if wf.is_file() && !crate::safepath::is_link_path(&wf) {
                let target = fs::read_to_string(&wf)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                // An unmounted drive looks like a deleted project, so the repo also has to be old.
                if !target.is_empty()
                    && !Path::new(&target).exists()
                    && home::mtime(&repo).is_some_and(|t| t < cutoff)
                {
                    remove(
                        &repo,
                        &format!("snapshots/{name} (missing workdir)"),
                        dry,
                        &mut freed,
                        &mut actions,
                        &home,
                    );
                    continue;
                }
            }
            if !dry && platform::which("git").is_some() && repo.join("HEAD").exists() {
                let _ = Command::new("git")
                    .arg(format!("--git-dir={}", repo.display()))
                    .args(["gc", "--auto", "--quiet"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    // 5. Rotated web.log.*
    for old_log in rotated_logs(&home) {
        let name = old_log
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        remove(&old_log, &name, dry, &mut freed, &mut actions, &home);
    }

    if !actions.is_empty() {
        println!("{}", actions.join("\n"));
        println!(
            "{} {}.",
            if dry { "Would free" } else { "Freed" },
            fmt_bytes(freed)
        );
    } else {
        println!(
            "Nothing to clean (threshold: {} days).",
            pyjson::fmt_g(days)
        );
    }
    0
}

/// Upgrade Freehand with the tool that installed it (uv, pipx or pip).
pub fn run_update(args: &[String]) -> i32 {
    if let Err(code) = cliargs::parse("update", args, &[], &[]) {
        return code;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let Some(cmd) = update_command(&exe) else {
        // Where the checkout is: the directory that holds `target/<profile>/`.
        let root = exe
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_string());
        println!(
            "handfree {} runs from a source checkout at {root}; update it with git pull.",
            crate::cli::VERSION
        );
        return 0;
    };
    let program = &cmd[0];
    if platform::which(program).is_none() && !Path::new(program).is_absolute() {
        eprintln!(
            "handfree was installed with {program}, which is not on PATH. Run: {}",
            cmd.join(" ")
        );
        return 1;
    }
    println!("handfree {}: {}", crate::cli::VERSION, cmd.join(" "));
    match Command::new(program).args(&cmd[1..]).status() {
        Ok(status) => platform::exit_code(status),
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_clipboard_is_native() {
        assert_eq!(clipboard_label(), "native");
    }

    #[test]
    fn proxy_userinfo_is_redacted() {
        assert_eq!(
            proxy_display("http://user:password@proxy.example:8080"),
            "http://***@proxy.example:8080"
        );
        assert_eq!(
            proxy_display("user:password@plain-proxy.example:8080"),
            "***@plain-proxy.example:8080"
        );
        assert_eq!(
            proxy_display("socks5://proxy.example:1080"),
            "socks5://proxy.example:1080"
        );
    }

    #[test]
    fn a_password_with_shell_punctuation_is_redacted() {
        for secret in ["pa#ss", "pa?ss", "pa/ss", "p@ss", "pa://ss"] {
            let shown = proxy_display(&format!("http://user:{secret}@proxy.example:8080"));
            assert_eq!(shown, "http://***@proxy.example:8080", "{secret}");
            assert!(!shown.contains(secret) && !shown.contains("user:"));
        }
    }

    #[test]
    fn a_malformed_proxy_is_shown_rather_than_stopping_the_check() {
        assert_eq!(
            proxy_display("http://user:password@[::1:8080"),
            "http://***@[::1:8080"
        );
        assert_eq!(
            proxy_display("localhost,127.0.0.1,.corp.example"),
            "localhost,127.0.0.1,.corp.example"
        );
    }
}

#[cfg(test)]
mod gc_tests {
    #[cfg(unix)]
    #[test]
    fn dir_bytes_does_not_follow_a_link_out_of_the_tree() {
        use super::dir_bytes;
        use std::fs;
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "handfree-dirbytes-{}-{}",
            std::process::id(),
            crate::home::now() as u64
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("big"), vec![0u8; 4096]).unwrap();
        fs::write(root.join("a"), b"12345").unwrap();
        symlink(&outside, root.join("link")).unwrap();
        assert_eq!(dir_bytes(&root), 5);
        let _ = fs::remove_dir_all(&base);
    }
}
