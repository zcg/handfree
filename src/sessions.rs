//! `handfree sessions list|export|rm`.
use crate::cliargs;
use crate::export;
use crate::session;
use crate::{config, home, pyjson};
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;

/// Reads one answer from stdin: `None` means there was no input at all (EOF), not a "no".
fn confirm(prompt: &str) -> Option<bool> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => Some(line.trim().eq_ignore_ascii_case("y")),
        _ => None,
    }
}

pub fn run(args: &[String]) -> i32 {
    let parsed = match cliargs::parse(
        "sessions",
        args,
        &["--limit", "--output|-o"],
        &["--all", "--html", "--yes|-y"],
    ) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let action = parsed.positional.first().map_or("list", String::as_str);
    if let Err(code) = cliargs::choice("sessions", "action", action, &["list", "export", "rm"]) {
        return code;
    }
    let limit = match parsed
        .value("--limit")
        .map(|l| l.parse::<i64>().map_err(|_| l))
    {
        Some(Err(l)) => {
            return cliargs::usage_error(
                "sessions",
                &format!("argument --limit: invalid int value: '{l}'"),
            );
        }
        Some(Ok(l)) => l,
        None => 30,
    };
    if parsed.positional.len() > 2 {
        return cliargs::usage_error(
            "sessions",
            &format!(
                "unrecognized arguments: {}",
                parsed.positional[2..].join(" ")
            ),
        );
    }
    if action == "rm" || action == "export" {
        let id = parsed.positional.get(1).filter(|s| !s.is_empty());
        let Some(dir) = id.and_then(|id| session::find(id)) else {
            eprintln!(
                "No single session matches {} (see `handfree sessions`).",
                id.map_or("None".to_string(), |i| pyjson::py_repr(i))
            );
            return 1;
        };
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if action == "export" {
            let output = parsed.value("--output");
            let page = parsed.flag("--html")
                || output.is_some_and(|o| {
                    o.to_lowercase().ends_with(".html") || o.to_lowercase().ends_with(".htm")
                });
            let text = if page {
                export::export_html(&dir)
            } else {
                export::export_markdown(&dir)
            };
            match output {
                Some(path) => {
                    if let Err(e) = fs::write(path, &text) {
                        eprintln!("cannot write {path}: {e}");
                        return 1;
                    }
                    println!("Exported to {path}");
                }
                None => println!("{text}"),
            }
            return 0;
        }
        let title = session::info(&dir)
            .map(|s| s.title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "untitled".to_string());
        if !parsed.flag("--yes") {
            match confirm(&format!("Delete session {name} ({title})? [y/N] ")) {
                Some(true) => {}
                Some(false) => return 1,
                None => {
                    eprintln!("No answer; nothing was deleted (use -y).");
                    return 1;
                }
            }
        }
        if let Err(e) = remove_session(&crate::home::sessions_dir(), &dir) {
            eprintln!("cannot delete {}: {e}", dir.display());
            return 1;
        }
        let trace = crate::calltrace::trace_dir(&dir);
        if let Some(parent) = trace.parent() {
            let _ = crate::safepath::remove(parent, &trace);
        }
        println!("Deleted {name}");
        return 0;
    }
    let all = parsed.flag("--all");
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let rows: Vec<_> = if all {
        session::all_sessions()
    } else {
        // Only this folder's sessions: the folder is read from each small session.json first, so another
        // folder's transcript or metadata is never opened.
        session::for_cwd(Path::new(&cwd), false)
    };
    let shown = if limit < 0 {
        rows.len().saturating_sub(limit.unsigned_abs() as usize)
    } else {
        (limit as usize).min(rows.len())
    };
    for r in &rows[..shown] {
        let when = home::local_time(r.updated).minutes();
        let place = if all {
            format!(
                "  {}",
                r.data.get("cwd").map_or("None".to_string(), export::pystr)
            )
        } else {
            String::new()
        };
        let title = if r.title.is_empty() {
            "(untitled)".to_string()
        } else {
            r.title.chars().take(60).collect()
        };
        let calls = if r.meta["model_calls"].is_null() {
            "0".to_string()
        } else {
            export::pystr(&r.meta["model_calls"])
        };
        println!(
            "{}  {when}  {calls:>4} calls  {:>6.2}M in  {title}{place}",
            r.id,
            config::number(&r.meta["input_tokens"]).unwrap_or(0.0) / 1e6
        );
    }
    if rows.is_empty() {
        println!(
            "{}",
            if all {
                "No sessions yet."
            } else {
                "No sessions here yet."
            }
        );
    }
    0
}

/// Deletes a session only when no other process holds its turn lock, so `sessions rm` cannot pull a running
/// session out from under the agent writing it.
fn remove_session(root: &Path, dir: &Path) -> Result<(), String> {
    let lock_path = dir.join(".state").join("session.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let lock = crate::home::FileLock::acquire(&lock_path, false)
        .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
    let Some(_lock) = lock else {
        return Err(
            "the model is working in that session in another Freehand; stop it there first"
                .to_string(),
        );
    };
    let _checkpoint = crate::session::lock_checkpoint(dir)?;
    crate::safepath::remove(root, dir).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "handfree-rm-lock-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn rm_refuses_a_locked_running_session() {
        let root = scratch();
        let dir = root.join("20261218-203541-7a06f2");
        fs::create_dir_all(dir.join(".state")).unwrap();
        fs::write(dir.join("session.json"), "{}").unwrap();
        fs::write(dir.join("config.json"), "{}").unwrap();
        let lock = crate::home::FileLock::acquire(&dir.join(".state").join("session.lock"), false)
            .unwrap()
            .expect("the test takes the lock");
        let err = remove_session(&root, &dir).unwrap_err();
        assert!(err.contains("working in that session"), "{err}");
        assert!(dir.join("session.json").exists() && dir.join("config.json").exists());
        drop(lock);
        remove_session(&root, &dir).unwrap();
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
