//! `tokencode` with no subcommand: the interactive session, as FreeHand starts one. The session is found or made
//! the way `-p` finds or makes one, and then read from the terminal on a full screen.

use super::RunArgs;
use crate::style;
use crate::tui::{self, Interactive};
use crate::{session, settings};
use serde_json::{json, Map};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

pub fn run(args: RunArgs) -> i32 {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("The interactive session needs a terminal; run the task headless with: tokencode -p \"<task>\" (see tokencode --help).");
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
    // `tokencode "task"`: sent at once, or waiting in the input while the person signs in first.
    let first = args.task.clone().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let mut d: Option<PathBuf> = None;
    match args.resume.as_deref() {
        Some(id) if !id.is_empty() => match session::find(id) {
            Some(found) => d = Some(found),
            None => {
                eprintln!("No single session matches '{id}' (see `tokencode sessions list --all`).");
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
    let interactive = match Interactive::open(&dir, &cwd, &overrides, first) {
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
    let title = lines.first().copied().unwrap_or("Do you trust the files in this folder?");
    // the folder it is about, and that either way commands run with their permissions
    let subtitle = lines.get(1..3).map(|l| l.join("
")).unwrap_or_default();
    let rows = vec![
        ("Yes, I trust this folder".to_string(), "its AGENTS.md and project skills are loaded".to_string()),
        ("No".to_string(), "its AGENTS.md and project skills are left out".to_string()),
    ];
    let answer = if crossterm::terminal::enable_raw_mode().is_ok() {
        let palette = style::palette(style::detect(settings::load_settings().get("theme").and_then(|t| t.as_str()), None));
        let pick = tui::select(&mut tui::ScreenLog::new(), palette, title.trim(), &rows, &subtitle, 0, false, None, &[], "");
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
