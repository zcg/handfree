//! `handfree` with no subcommand: the interactive session, as FreeHand starts one. The session is found or made
//! the way `-p` finds or makes one, and then read from the terminal on a full screen.

use super::RunArgs;
use crate::cliargs;
use crate::style;
use crate::tui::{self, Interactive};
use crate::{session, settings};
use serde_json::{Map, json};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

pub fn run(args: RunArgs) -> i32 {
    // A bare word that reads as a command is not a first message: refuse it before a terminal or a session is
    // touched, exactly as the run parser does (`-p fork` stays the way to send it as the task).
    if let Some(message) = args.task.as_deref().and_then(cliargs::command_word_refusal) {
        eprintln!("{message}");
        return 2;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "The interactive session needs a terminal; run the task headless with: handfree -p \"<task>\" (see handfree --help)."
        );
        return 2;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut overrides = Map::new();
    for (key, value) in [
        ("model", &args.model),
        ("reasoning_effort", &args.effort),
        ("provider", &args.provider),
        ("api_base", &args.api_base),
        ("api_key_env", &args.api_key_env),
    ] {
        if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
            overrides.insert(key.into(), json!(v));
        }
    }
    // `handfree "task"`: sent at once, or waiting in the input while the person signs in first.
    let first = args
        .task
        .clone()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let mut d: Option<PathBuf> = None;
    match args.resume.as_deref() {
        Some(id) if !id.is_empty() => match session::find(id) {
            Some(found) => d = Some(found),
            None => {
                eprintln!("No single session matches '{id}' (see `handfree sessions list --all`).");
                return 2;
            }
        },
        resume => {
            if args.cont || resume.is_some() {
                match session::for_cwd(&cwd, true).first() {
                    Some(found) => d = Some(found.path.clone()),
                    None => eprintln!("No earlier session in this directory; starting a new one."),
                }
            }
        }
    }
    // The first time in a folder: whether the person trusts what is in it. Nothing is started until they say.
    if d.is_none() && settings::trust(&cwd).is_none() && ask_trust(&cwd).is_none() {
        return 0;
    }
    let dir = match d {
        Some(found) => {
            if args.fork {
                match session::fork(&found) {
                    Ok(copy) => copy,
                    Err(e) => {
                        eprintln!("cannot fork {}: {e}", found.display());
                        return 1;
                    }
                }
            } else {
                found
            }
        }
        None => {
            let trusted = settings::trust(&cwd) == Some(true);
            match session::create(&cwd, true, &overrides, trusted) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            }
        }
    };
    let mut interactive = match Interactive::open(&dir, &cwd, &overrides, first) {
        Ok(interactive) => interactive,
        Err(problem) => {
            eprintln!("{problem}");
            return 2;
        }
    };
    let (files, history, log) = interactive.parts();
    let commands = interactive.menu_commands();
    // The area borrows the session for as long as it is read; the session's own loop is the one that runs it.
    let mut host = Box::new(interactive);
    let host_ptr: *mut Interactive = &mut *host;
    // SAFETY: `host` outlives `area` (it is dropped after `run` returns), and nothing else touches it meanwhile.
    let borrowed: &mut Interactive = unsafe { &mut *host_ptr };
    let area = tui::InputArea::new(borrowed, commands, files, history, log);
    Interactive::run_with(&mut host, area)
}

/// The first time in a folder: whether the person trusts what is in it. `None` when they backed out. FreeHand asks
/// with the arrow-key picker; where the terminal cannot be put into raw mode, the plain line prompt is used.
fn ask_trust(cwd: &Path) -> Option<bool> {
    let question = session::trust_question(cwd);
    let lines: Vec<&str> = question.split('\n').collect();
    let title = lines
        .first()
        .copied()
        .unwrap_or("Do you trust the files in this folder?");
    // the folder it is about, and that either way commands run with their permissions
    let subtitle = lines
        .get(1..3)
        .map(|l| {
            l.join(
                "
",
            )
        })
        .unwrap_or_default();
    let rows = vec![
        (
            "Yes, I trust this folder".to_string(),
            "its AGENTS.md and project skills are loaded".to_string(),
        ),
        (
            "No".to_string(),
            "its AGENTS.md and project skills are left out".to_string(),
        ),
    ];
    let answer = if crossterm::terminal::enable_raw_mode().is_ok() {
        let palette = style::palette(style::detect(
            settings::load_settings()
                .get("theme")
                .and_then(|t| t.as_str()),
            None,
        ));
        let pick = tui::select(
            &mut tui::ScreenLog::new(),
            palette,
            &tui::Question {
                title: title.trim(),
                subtitle: &subtitle,
                rows: &rows,
                typed: None,
                keys: "",
            },
            0,
            false,
        );
        let _ = crossterm::terminal::disable_raw_mode();
        match pick {
            tui::Pick::Row(0) => session::TrustAnswer::Yes,
            tui::Pick::Row(_) => session::TrustAnswer::No,
            _ => session::TrustAnswer::None,
        }
    } else {
        session::read_trust_answer(&question)
    };
    match session::ask_trust(cwd, answer) {
        Ok(answer) => answer,
        Err(problem) => {
            eprintln!("{problem}");
            None
        }
    }
}

/// `handfree resume [SESSION] [--all] [--fork]`: the same session `--resume` opens, with a list to choose from when
/// no ID is given. The list is this folder's — a session begun here is the one a person means — and `--all` shows
/// every folder's, this one's first. With nothing in this folder the list falls back to every folder rather than
/// telling someone who just arrived that there is nothing to resume.
pub fn resume(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("resume", args, &[], &["--all", "--fork"]) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    if parsed.positional.len() > 1 {
        return cliargs::usage_error(
            "resume",
            &format!(
                "unrecognized arguments: {}",
                parsed.positional[1..].join(" ")
            ),
        );
    }
    let fork = parsed.flag("--fork");
    let all = parsed.flag("--all");
    let id = match parsed.positional.first() {
        Some(id) => match resolve(id) {
            Ok(id) => id,
            Err(code) => return code,
        },
        None => {
            let cwd = std::env::current_dir().unwrap_or_default();
            let rows = listed(&cwd, all);
            if rows.is_empty() {
                eprintln!("No sessions yet; `handfree` starts one.");
                return 1;
            }
            let elsewhere = if all {
                rows.iter()
                    .filter(|s| {
                        !s.cwd()
                            .is_some_and(|c| session::same_path(Path::new(c), &cwd))
                    })
                    .count()
            } else {
                session::count_elsewhere(&cwd)
            };
            // As `handfree` itself does: no terminal, no interface. The ids are the way in from a script.
            if !std::io::stdin().is_terminal()
                || !std::io::stdout().is_terminal()
                || crossterm::terminal::enable_raw_mode().is_err()
            {
                print_rows(&rows, &cwd);
                if !all && elsewhere > 0 {
                    eprintln!("({elsewhere} more in other folders: `handfree resume --all`)");
                }
                eprintln!("handfree resume <ID>");
                return 2;
            }
            let pick = {
                let palette = style::palette(style::detect(
                    settings::load_settings()
                        .get("theme")
                        .and_then(|t| t.as_str()),
                    None,
                ));
                let choices: Vec<(String, String)> = rows
                    .iter()
                    .map(|s| (s.id.clone(), detail_here(s, &cwd)))
                    .collect();
                let subtitle = if all || elsewhere == 0 {
                    format!("{} session(s), most recently used first.", rows.len())
                } else {
                    format!(
                        "This folder · {} more in other folders: `handfree resume --all`",
                        elsewhere
                    )
                };
                tui::select(
                    &mut tui::ScreenLog::new(),
                    palette,
                    &tui::Question {
                        title: "Resume a session",
                        subtitle: &subtitle,
                        rows: &choices,
                        typed: None,
                        keys: "",
                    },
                    0,
                    true,
                )
            };
            let _ = crossterm::terminal::disable_raw_mode();
            match pick {
                tui::Pick::Row(i) => rows[i].id.clone(),
                _ => return 0,
            }
        }
    };
    run(RunArgs {
        resume: Some(id),
        fork,
        ..RunArgs::default()
    })
}

/// The session `--resume` would open for `prefix`; when the prefix names none or several, the candidates are
/// named and the exit code says the command line did not settle it.
fn resolve(prefix: &str) -> Result<String, i32> {
    if let Some(found) = session::find(prefix) {
        return Ok(found
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| prefix.to_string()));
    }
    let mut matches: Vec<session::SessionInfo> = session::all_sessions()
        .into_iter()
        .filter(|s| s.id.starts_with(prefix))
        .collect();
    match matches.len() {
        0 => {
            eprintln!("No session starts with '{prefix}' (see `handfree sessions list --all`).");
            Err(2)
        }
        1 => Ok(matches.remove(0).id),
        _ => {
            eprintln!("'{prefix}' matches {} sessions:", matches.len());
            for s in &matches {
                eprintln!("  {}  {}", s.id, detail(s));
            }
            eprintln!("Give more of the id: handfree resume <ID>");
            Err(2)
        }
    }
}

/// What the picker and the non-terminal listing show for a session: the same id, relative time and title that
/// `handfree sessions list` prints, in the order it prints them.
fn listed(cwd: &Path, all: bool) -> Vec<session::SessionInfo> {
    let here = session::for_cwd(cwd, true);
    if all {
        // Every folder's, this one's first: they are the ones the person was in.
        let here_ids: Vec<&Path> = here.iter().map(|s| s.path.as_path()).collect();
        let elsewhere: Vec<session::SessionInfo> = session::all_sessions()
            .into_iter()
            .filter(|s| !here_ids.contains(&s.path.as_path()))
            .collect();
        return here.into_iter().chain(elsewhere).collect();
    }
    if here.is_empty() {
        // Nothing here: every folder's, rather than "nothing to resume" for someone who just walked in.
        return session::all_sessions();
    }
    here
}

/// `detail`, with the folder named when it is not the one the command was run in: `--all` lists every folder's, and
/// two of them can share a title.
fn detail_here(s: &session::SessionInfo, cwd: &Path) -> String {
    let base = detail(s);
    match s.cwd() {
        Some(c) if !session::same_path(Path::new(&c), cwd) => {
            let path = Path::new(&c);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| c.to_string());
            format!("{base} · {name}")
        }
        _ => base,
    }
}

/// What one row says: when it was last used, how many turns it ran, and what it was about — the three things that
/// tell two sessions in the same folder apart.
fn detail(s: &session::SessionInfo) -> String {
    let when = crate::home::local_time(s.updated).minutes();
    let title: String = if s.title.is_empty() {
        "(untitled)".to_string()
    } else {
        s.title.chars().take(60).collect()
    };
    let turns = match s.turns {
        0 => "no turns yet".to_string(),
        1 => "1 turn".to_string(),
        n => format!("{n} turns"),
    };
    format!("{when} · {turns} · {title}")
}

fn print_rows(rows: &[session::SessionInfo], cwd: &Path) {
    for s in rows {
        eprintln!("{}  {}", s.id, detail_here(s, cwd));
    }
}
