//! The command line. `handfree [options] -p TASK` runs the agent headless; the first word picks a subcommand.
//!
//! Subcommands are dispatched in `main` below.

mod interactive;
mod print;

use crate::account;
use crate::providers::NAMES as PROVIDERS;

pub const VERSION: &str = crate::agent::VERSION;
const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "persistent"];
const USAGE: &str = "usage: handfree [-p TASK] [--json] [-c | --resume [SESSION]] [--fork] [--model MODEL] [--effort LEVEL]
                 [--provider {openai-responses,anthropic,openai-chat}] [--api-base URL] [--api-key-env NAME]

A Rust port of the FreeHand agent harness. Sessions live in $FREEHAND_HOME (default ~/.freehand), shared with freehand.

  -p, --print TASK       run TASK headless; activity goes to stderr, the final reply to stdout (`-p -` reads stdin)
  --json                 with -p: one JSON event per line on stdout (text, tool_start, tool_end, context_edit, ...,
                         then result)
  -c, --continue         continue the most recent session in this directory (TASK is its next message)
  --resume [SESSION]     continue a session by ID (a unique prefix); without an ID, like --continue
  --fork                 with --resume or -c: go on in a copy of the session, leaving it as it was
  --model MODEL          model for this session
  --effort LEVEL         reasoning effort: low, medium, high, xhigh, max or persistent
                         (persistent: up to 24h, potentially higher cost, on supported models only)
  --provider NAME        the model API: openai-responses (default), anthropic or openai-chat (needs --api-base)
  --api-base URL         API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat
  --api-key-env NAME     environment variable that holds the API key
  -V, --version

commands (each takes --help):
  login [SERVICE]        sign in with ChatGPT, or save an API key for a service
  logout [SERVICE]       sign out of ChatGPT, or forget a saved API key
  status                 who is signed in and what new sessions use
  models                 the models the provider offers (--sync updates prices and context windows)
  sessions               list, export or remove sessions
  resume [SESSION]       continue a session by ID, or pick one from a list (--fork: go on in a copy)
  trace [SESSION]        rebuild and verify a session's call trace
  stats                  tokens used and their cost at API prices
  mcp                    list, add, remove and call MCP servers
  skills                 the skills a session started here is told about
  web                    the interface in a browser window, served to this machine only
  doctor                 offline environment and security self-check (no API calls)
  gc                     reclaim disk space under ~/.freehand (old trash, orphan traces, snapshots)
  update                 upgrade a FreeHand install (uv, pipx or pip); an installed handfree is upgraded by its installer
  check [SERVICE]        live check of a provider or sign-in with a tiny agent run
  web                    the interface in a browser window, served to this machine only
  runtime                run the session in $FREEHAND_SESSION, as FreeHand's task container does";

/// What `handfree` was asked to do without a subcommand.
#[derive(Default, Debug)]
pub struct RunArgs {
    pub task: Option<String>,
    pub json: bool,
    pub cont: bool,
    /// `--resume` alone is `Some("")`.
    pub resume: Option<String>,
    pub fork: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
}

/// Why `parse_run` stopped: a command line that is wrong (the usage helps), or a bare word that is not a task
/// (only the one line matters).
#[derive(Debug)]
struct Refusal {
    message: String,
    show_usage: bool,
}

impl Refusal {
    fn usage(message: String) -> Self {
        Self {
            message,
            show_usage: true,
        }
    }

    fn report(&self) {
        if self.show_usage {
            eprintln!("{USAGE}\nhandfree: error: {}", self.message);
        } else {
            eprintln!("{}", self.message);
        }
    }

    /// A word that reads as a command: the usage would bury the line that names the real thing.
    fn not_a_task(message: String) -> Self {
        Self {
            message,
            show_usage: false,
        }
    }
}

fn parse_run(argv: &[String]) -> Result<RunArgs, Refusal> {
    let mut args = RunArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (flag, None),
        };
        let value = |i: &mut usize| -> Result<String, Refusal> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| Refusal::usage(format!("argument {name}: expected one argument")))
        };
        match name {
            "-p" | "--print" => args.task = Some(value(&mut i)?),
            "--json" => args.json = true,
            "-c" | "--continue" => args.cont = true,
            "--fork" | "--fork-session" => args.fork = true,
            "--resume" => {
                args.resume = Some(match inline.clone() {
                    Some(v) => v,
                    None if argv.get(i + 1).is_some_and(|v| !v.starts_with('-')) => {
                        i += 1;
                        argv[i].clone()
                    }
                    None => String::new(),
                })
            }
            "--model" => args.model = Some(value(&mut i)?),
            "--effort" => {
                let v = value(&mut i)?;
                if !EFFORTS.contains(&v.as_str()) {
                    return Err(Refusal::usage(format!(
                        "argument --effort: invalid choice: '{v}' (choose from {})",
                        EFFORTS.join(", ")
                    )));
                }
                args.effort = Some(v);
            }
            "--provider" => {
                let v = value(&mut i)?;
                if !PROVIDERS.contains(&v.as_str()) {
                    return Err(Refusal::usage(format!(
                        "argument --provider: invalid choice: '{v}' (choose from {})",
                        PROVIDERS.join(", ")
                    )));
                }
                args.provider = Some(v);
            }
            "--api-base" => args.api_base = Some(value(&mut i)?),
            "--api-key-env" => args.api_key_env = Some(value(&mut i)?),
            other if other.starts_with('-') => {
                return Err(Refusal::usage(format!("unrecognized arguments: {other}")));
            }
            other => {
                if args.task.is_some() {
                    return Err(Refusal::usage(format!(
                        "give the task once: after -p, or as '{other}' without -p"
                    )));
                }
                if let Some(message) = crate::cliargs::command_word_refusal(other) {
                    return Err(Refusal::not_a_task(message));
                }
                // `handfree "task"`: the interactive session starts with the task as its first message
                args.task = Some(other.to_string());
            }
        }
        i += 1;
    }
    Ok(args)
}

pub fn main(argv: Vec<String>) -> i32 {
    match argv.first().map(String::as_str) {
        Some("-V" | "--version") => {
            println!("handfree {VERSION}");
            return 0;
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return 0;
        }
        Some("runtime") if argv[1..].iter().any(|a| a == "-h" || a == "--help") => {
            println!(
                "usage: handfree runtime   (runs the session in $FREEHAND_SESSION, default /freehand)"
            );
            return 0;
        }
        Some("runtime") => return runtime(),
        // The private worker behind an ACP session's MCP servers: this program started as itself.
        Some(crate::acp_mcp::WORKER) => return crate::acp_mcp::run_worker(&argv[1..]),
        _ => {}
    }
    if let Err(problem) = crate::settings::read_settings() {
        // Going on would mean the defaults, and writing over the file.
        eprintln!("{problem}");
        return 2;
    }
    // A model released after this build is understood through its provider's list and the catalog: refresh the
    // catalog in the background once a day, never blocking this command on the network.
    crate::models::refresh_catalog_in_background();
    if let Some((run, usage)) = argv.first().and_then(|name| subcommand(name)) {
        let rest = &argv[1..];
        if !usage.is_empty() && rest.iter().any(|a| a == "-h" || a == "--help") {
            println!("{usage}");
            return 0;
        }
        return run(rest);
    }
    let args = match parse_run(&argv) {
        Ok(args) => args,
        Err(refusal) => {
            refusal.report();
            return 2;
        }
    };
    if args.provider.as_deref() == Some("openai-chat")
        && !(args.api_base.is_some() && args.model.is_some())
    {
        eprintln!(
            "--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 --model <model id> --api-key-env OPENROUTER_API_KEY)."
        );
        return 2;
    }
    match args.task.clone() {
        Some(task) => print::run(task, args),
        None => interactive::run(args),
    }
}

/// A subcommand's entry point: the arguments after its name, and the exit code it gives back.
type Command = fn(&[String]) -> i32;

/// A subcommand and its usage; an empty usage means the command prints its own (`mcp`).
fn subcommand(name: &str) -> Option<(Command, String)> {
    let services = || {
        let names: Vec<&str> = std::iter::once("chatgpt")
            .chain(crate::connections::services().map(|s| s.name))
            .collect();
        format!("[{{{}}}]", names.join(","))
    };
    let found: (Command, String) = match name {
        "login" => (
            account::run_login,
            format!("usage: handfree login [--key-env NAME] [--default] [--new-account] [--port PORT] [--no-browser] {}", services()),
        ),
        "logout" => (account::run_logout, format!("usage: handfree logout [--key-env NAME] {}", services())),
        "status" => (account::run_status, "usage: handfree status".into()),
        "models" => (
            account::run_models,
            format!("usage: handfree models [--provider {{{}}}] [--sync] [--catalog-url CATALOG_URL]", PROVIDERS.join(",")),
        ),
        "sessions" => (
            crate::sessions::run,
            "usage: handfree sessions [--all] [--limit LIMIT] [-o OUTPUT] [--html] [-y] [{list,export,rm}] [id]".into(),
        ),
        "resume" => (interactive::resume, "usage: handfree resume [SESSION] [--all] [--fork]".into()),
        "trace" => (crate::tracecmd::run, "usage: handfree trace [--request REQUEST] [--verify] [-o OUTPUT] [id]".into()),
        "stats" => (crate::stats::run, "usage: handfree stats [--days DAYS] [--by-model]".into()),
        "mcp" => (crate::mcp::run, String::new()),
        "skills" => (
            crate::skills::run,
            "usage: handfree skills [--all] [--roots]".into(),
        ),
        "web" => (
            crate::server::run,
            "usage: handfree web [--port PORT] [--no-open] [--json]

Serves the interface on 127.0.0.1 only, behind the token in the address it prints.".into(),
        ),
        "acp" => (
            crate::acp::run,
            "usage: handfree acp [--model MODEL] [--effort LEVEL] [--provider NAME] [--api-base URL] [--api-key-env NAME]".into(),
        ),
        "doctor" => (crate::maintain::run_doctor, "usage: handfree doctor".into()),
        "gc" => (crate::maintain::run_gc, "usage: handfree gc [--days DAYS] [--dry-run]".into()),
        "update" => (crate::maintain::run_update, "usage: handfree update".into()),
        "check" => (
            crate::checkcmd::run,
            format!(
                "usage: handfree check [--provider {{{}}}] [--api-base API_BASE] [--api-key-env API_KEY_ENV] \
                 [--model MODEL] [--effort {{low,medium,high}}] [{}]",
                PROVIDERS.join(","),
                services()
            ),
        ),
        _ => return None,
    };
    Some(found)
}

/// Container mode, as FreeHand's runtime/agent.py runs in a task container: the session directory is
/// $FREEHAND_SESSION (default /freehand), laid out by whoever started it (prompt.md, config.json, task.md).
fn runtime() -> i32 {
    crate::cancel::install_sigint();
    let root = std::env::var("FREEHAND_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/freehand".into());
    let mut agent = match crate::agent::Agent::open(std::path::Path::new(&root)) {
        Ok(agent) => agent,
        Err(e) => {
            eprintln!("cannot open the session {root}: {e}");
            return 1;
        }
    };
    // As in FreeHand's container mode, anything that stops the run early, Ctrl-C included, is recorded as a crash.
    match agent.run() {
        Ok(rc) => rc,
        Err(crate::agent::Stop::Busy(message)) => {
            eprintln!("not started: {message}");
            2
        }
        Err(crate::agent::Stop::Cancelled) => {
            agent.crashed("KeyboardInterrupt");
            1
        }
        Err(stop) => {
            agent.crashed(&format!("{stop:?}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunArgs, Refusal> {
        parse_run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn resume_takes_an_optional_id() {
        assert_eq!(
            parse(&["--resume", "-p", "x"]).unwrap().resume.as_deref(),
            Some("")
        );
        assert_eq!(
            parse(&["--resume", "2026", "-p", "x"])
                .unwrap()
                .resume
                .as_deref(),
            Some("2026")
        );
        assert_eq!(
            parse(&["--resume=ab", "-p", "x"])
                .unwrap()
                .resume
                .as_deref(),
            Some("ab")
        );
    }

    #[test]
    fn choices_are_checked() {
        assert!(parse(&["--effort", "huge"]).is_err());
        assert!(parse(&["--provider", "x"]).is_err());
        assert_eq!(
            parse(&["--provider", "anthropic", "-p", "t"])
                .unwrap()
                .provider
                .as_deref(),
            Some("anthropic")
        );
    }

    #[test]
    fn a_reserved_word_is_not_a_task() {
        for word in [
            "fork", "export", "undo", "copy", "context", "diff", "new", "list", "help",
        ] {
            let refused = parse(&[word]).unwrap_err();
            assert!(!refused.show_usage, "{word}");
            assert!(
                refused
                    .message
                    .starts_with(&format!("`{word}` is not a command.")),
                "{word}: {}",
                refused.message
            );
            assert!(
                refused.message.contains("handfree -p "),
                "{word}: {}",
                refused.message
            );
        }
        assert!(crate::cliargs::command_word_refusal("resume").is_none());
    }

    #[test]
    fn print_takes_a_reserved_word_as_the_task() {
        assert_eq!(
            parse(&["-p", "resume"]).unwrap().task.as_deref(),
            Some("resume")
        );
        assert_eq!(
            parse(&["--print", "fork"]).unwrap().task.as_deref(),
            Some("fork")
        );
        assert_eq!(
            parse(&["--print=diff"]).unwrap().task.as_deref(),
            Some("diff")
        );
    }

    #[test]
    fn a_sentence_that_starts_with_a_reserved_word_is_a_task() {
        assert_eq!(
            parse(&["fork the download"]).unwrap().task.as_deref(),
            Some("fork the download")
        );
        assert_eq!(
            parse(&["fix the login bug"]).unwrap().task.as_deref(),
            Some("fix the login bug")
        );
    }
}
