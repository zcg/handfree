//! `handfree -p TASK`: one task headless, activity on stderr, the model's final reply on stdout. With -c or --resume
//! the task is the next message of an earlier session.

use super::RunArgs;
use crate::agent::{Agent, Stop};
use crate::config::{Config, truthy};
use crate::hooks::SessionHooks;
use crate::pyjson;
use crate::{calltrace, cancel, session, settings};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The schema of the events `-p --json` prints; raised when an event changes its meaning or loses a field.
const JSON_SCHEMA: i64 = 1;

/// `-p --json`: one JSON object per line on stdout for what the agent does.
fn json_event(kind: &str, data: &Value) -> Option<Value> {
    let with_type = |t: &str| {
        let mut obj = Map::new();
        obj.insert("type".into(), json!(t));
        if let Value::Object(fields) = data {
            obj.extend(fields.clone());
        }
        Value::Object(obj)
    };
    match kind {
        "stream" => {
            let name = match data["event"].as_str()? {
                "response.output_text.delta" => "text",
                "response.reasoning_summary_text.delta" => "reasoning",
                _ => return None,
            };
            let delta = data["data"]
                .get("delta")
                .cloned()
                .unwrap_or_else(|| json!(""));
            Some(json!({"type": name, "delta": delta}))
        }
        "model_call" => Some(json!({"type": "model_call", "turn": data["turn"]})),
        "tool_start" => {
            Some(json!({"type": "tool_start", "name": data["name"], "args": data["args"]}))
        }
        "tool_end" => {
            let result = data["result"]
                .as_str()
                .map_or_else(|| pyjson::default(&data["result"]), str::to_string);
            Some(json!({"type": "tool_end", "name": data["name"], "result": result}))
        }
        "transcript_edit" => Some(with_type("context_edit")),
        "retry" | "transport_fallback" | "compaction_start" | "compaction"
        | "compaction_failed" => Some(with_type(kind)),
        _ => None,
    }
}

fn emit(event: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", pyjson::unicode(event));
    let _ = out.flush();
}

/// What a person watching stderr sees: the reply as it streams, each command, retries. `at_line_start` is what
/// lets a command start at the left margin without a blank line when a reply did not end with one.
struct Progress {
    at_line_start: bool,
}

impl Progress {
    fn new() -> Self {
        Self {
            at_line_start: true,
        }
    }

    fn write(&mut self, out: &mut impl Write, text: &str) {
        let _ = out.write_all(text.as_bytes());
        self.at_line_start = text.ends_with('\n');
    }

    /// Ends a reply line that is still open, so the next item starts at the left margin.
    fn next_line(&mut self, out: &mut impl Write) {
        if !self.at_line_start {
            self.write(out, "\n");
        }
    }

    fn line(&mut self, out: &mut impl Write, text: &str) {
        let _ = writeln!(out, "{text}");
        self.at_line_start = true;
    }

    fn render(&mut self, out: &mut impl Write, kind: &str, data: &Value) {
        match kind {
            "stream" if data["event"] == "response.output_text.delta" => {
                self.write(out, data["data"]["delta"].as_str().unwrap_or_default());
            }
            "stream" if data["event"] == "response.output_item.done" => {
                self.next_line(out);
            }
            "tool_start" => {
                let args = &data["args"];
                let shown = args["description"]
                    .as_str()
                    .or_else(|| args["command"].as_str())
                    .unwrap_or_default();
                self.next_line(out);
                self.line(out, &format!("● {shown}"));
            }
            "tool_end" => {
                let result = data["result"].as_str().unwrap_or_default();
                for line in result_lines(result) {
                    self.line(out, &format!("  {line}"));
                }
            }
            "retry" => {
                let text = format!(
                    "  retrying: {} (in {}s)",
                    data["reason"].as_str().unwrap_or_default(),
                    pyjson::fmt_g(data["wait_s"].as_f64().unwrap_or(0.0))
                );
                self.next_line(out);
                self.line(out, &text);
            }
            "transcript_edit" => {
                let text = format!(
                    "  ↺ context edited ({} -> {} items)",
                    data["before"], data["after"]
                );
                self.next_line(out);
                self.line(out, &text);
            }
            "compaction" => {
                let text = format!(
                    "  context compacted ({} -> {} items)",
                    data["old_items"], data["new_items"]
                );
                self.next_line(out);
                self.line(out, &text);
            }
            "compaction_failed" => {
                let text = format!(
                    "  compaction failed: {}",
                    data["error"].as_str().unwrap_or_default()
                );
                self.next_line(out);
                self.line(out, &text);
            }
            _ => {}
        }
    }
}

/// Whether a result's last line is the `[exit N, Xs]` (or `[killed after ...]`) the bash tool appends.
fn is_status_line(line: &str) -> bool {
    line.starts_with("[exit ") || line.starts_with("[killed after ")
}

/// The few lines of a tool result worth watching: its first lines, with the exit code and duration joined to the
/// last one. A command then takes its command line and at most two more, never a blank line between.
fn result_lines(result: &str) -> Vec<String> {
    const BODY: usize = 2;
    let lines: Vec<&str> = result.trim_end().lines().collect();
    let (body, tail) = match lines.split_last() {
        Some((last, body)) if is_status_line(last) => (body, Some(*last)),
        Some(_) => (&lines[..], None),
        None => (&[][..], None),
    };
    let mut shown: Vec<String> = body
        .iter()
        .take(BODY)
        .map(|line| line.to_string())
        .collect();
    if body.len() > BODY
        && let Some(last) = shown.last_mut()
    {
        last.push_str(" …");
    }
    match (shown.is_empty(), tail) {
        (true, Some(tail)) => vec![tail.to_string()],
        (false, Some(tail)) => {
            shown.last_mut().unwrap().push_str(&format!("  {tail}"));
            shown
        }
        _ => shown,
    }
}

fn kfmt(n: i64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.0}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn status_text(agent: &Agent) -> String {
    let m = &agent.meta;
    let get = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
    let cost = if m.get("cost_known").is_none_or(truthy) {
        format!(
            " · ${:.2}",
            m.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
        )
    } else {
        String::new()
    };
    format!(
        "{} · {} · context {} · session in {} out {}{cost}",
        agent.cfg.model(),
        agent.cfg.text_or("reasoning_effort", "None"),
        kfmt(get("last_context_tokens")),
        kfmt(get("input_tokens")),
        kfmt(get("output_tokens"))
    )
}

fn result_event(status: &str, summary: &Value, d: &Path, agent: &Agent) -> Value {
    let usage: Map<String, Value> = [
        "model_calls",
        "tool_calls",
        "input_tokens",
        "cached_tokens",
        "cache_write_tokens",
        "output_tokens",
        "cost_usd",
    ]
    .iter()
    .map(|k| {
        (
            k.to_string(),
            agent.meta.get(*k).cloned().unwrap_or(Value::Null),
        )
    })
    .collect();
    json!({"type": "result", "status": status, "summary": summary, "session": d.display().to_string(),
           "model": agent.cfg.get("model"), "usage": usage})
}

/// Runs a session without the interface: a new one works on its task.md; with `message` an earlier one gets it as
/// its next message (`overrides`: the model and effort for this run) and ends when the model replies.
fn run_headless(
    d: &Path,
    as_json: bool,
    message: Option<&str>,
    overrides: &Map<String, Value>,
) -> (i32, String) {
    let mut agent = match Agent::open(d) {
        Ok(agent) => agent,
        Err(e) => {
            eprintln!("cannot open the session {}: {e}", d.display());
            return (1, String::new());
        }
    };
    agent.log_to_stderr = false;
    let configured = crate::home::read_json(&d.join("config.json")).unwrap_or(Value::Null);
    let workdir = configured["workdir"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    agent.hooks = Some(SessionHooks::attach(d, &workdir));
    if as_json {
        agent.set_observer(Box::new(|kind, data| {
            if let Some(event) = json_event(kind, data) {
                emit(&event);
            }
        }));
        let id = d
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        emit(
            &json!({"type": "session", "schema": JSON_SCHEMA, "id": id, "path": d.display().to_string(),
                     "version": super::VERSION, "resumed": message.is_some()}),
        );
    } else {
        let mut progress = Progress::new();
        agent.set_observer(Box::new(move |kind, data| {
            let mut err = std::io::stderr().lock();
            progress.render(&mut err, kind, data);
        }));
    }
    // A stop is tidied by `submit` while it still holds the session lock (the save cannot then replace a turn
    // another process started meanwhile); `run()` has no such callback, so its stop is tidied below.
    let mut tidied = false;
    let result: Result<(i32, String, Value), Stop> = match message {
        None => agent.run().map(|rc| {
            let status = agent
                .meta
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            (
                rc,
                status,
                agent
                    .meta
                    .get("finish_summary")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
        }),
        Some(message) => {
            if let Err(problem) = agent.start() {
                eprintln!("{problem}");
                return (2, String::new());
            }
            settings::apply_run_overrides(&mut agent.cfg, overrides);
            if let Some(problem) = settings::credentials_problem(&agent.cfg) {
                eprintln!("{problem}");
                if as_json {
                    emit(
                        &json!({"type": "result", "status": "error", "summary": problem, "session": d.display().to_string()}),
                    );
                }
                return (2, String::new());
            }
            // A slash command that is a message (or an inline skill) is sent as the text it stands for.
            let taken: Vec<&str> = crate::tui::host::COMMANDS.iter().map(|(n, _)| *n).collect();
            let trusted = agent.cfg.get("project_instructions") != &Value::Bool(false);
            let message = crate::usercommands::expand(&workdir, message, trusted, &taken)
                .unwrap_or_else(|| message.to_string());
            let outcome = {
                let mut stopped = |agent: &mut Agent| {
                    tidied = true;
                    agent.interrupted();
                    agent.finish("interrupted", "interrupted by the user");
                };
                agent.submit_with_images_after_stop(&message, &[], Some(&mut stopped))
            };
            outcome.map(|outcome| {
                let rc = i32::from(matches!(
                    outcome.status.as_str(),
                    "error" | "stopped_usage_limit"
                ));
                (rc, outcome.status, json!(outcome.summary))
            })
        }
    };
    let (rc, status, summary) = match result {
        Ok(done) => done,
        Err(Stop::Cancelled) => {
            if !tidied {
                eprintln!();
                agent.interrupted();
                agent.finish("interrupted", "interrupted by the user");
            }
            return (130, String::new());
        }
        Err(Stop::Busy(message)) => {
            eprintln!("not started: {message}");
            return (2, String::new());
        }
        Err(Stop::Model(err)) => {
            agent.crashed(&err.to_string());
            eprintln!("{err}");
            return (1, String::new());
        }
        Err(Stop::NeedLogin(message)) => {
            eprintln!("{message}");
            return (1, String::new());
        }
    };
    if as_json {
        emit(&result_event(&status, &summary, d, &agent));
        return (rc, String::new());
    }
    eprintln!(
        "\n{} · {status} · session {}",
        status_text(&agent),
        d.display()
    );
    (rc, summary.as_str().map(str::to_string).unwrap_or_default())
}

pub fn run(task: String, args: RunArgs) -> i32 {
    cancel::install_sigint();
    let mut task = task;
    if task.trim() == "-" {
        task.clear();
        let _ = std::io::stdin().read_to_string(&mut task);
    }
    if task.trim().is_empty() {
        eprintln!("No task: give it after -p, or use `-p -` and write it to standard input.");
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
                match session::for_cwd(&cwd, false).first() {
                    Some(found) => d = Some(found.path.clone()),
                    None => eprintln!("No earlier session in this directory; starting a new one."),
                }
            }
        }
    }
    let (rc, summary) = match d {
        Some(found) => {
            let found = if args.fork {
                match session::fork(&found) {
                    Ok(copy) => copy,
                    Err(e) => {
                        eprintln!("cannot fork {}: {e}", found.display());
                        return 1;
                    }
                }
            } else {
                found
            };
            let bound: Vec<&str> = ["provider", "api_base", "api_key_env"]
                .into_iter()
                .filter(|k| overrides.contains_key(*k))
                .collect();
            if !bound.is_empty() {
                // A session keeps the API it was started with.
                let flags: Vec<String> = bound
                    .iter()
                    .map(|k| format!("--{}", k.replace('_', "-")))
                    .collect();
                eprintln!("Ignored for a resumed session: {}.", flags.join(", "));
                for k in bound {
                    overrides.shift_remove(k);
                }
            }
            run_headless(&found, args.json, Some(task.trim()), &overrides)
        }
        None => {
            let trusted = settings::trust(&cwd) == Some(true);
            let listed = |project: bool| {
                crate::skills::skills(&cwd, project)
                    .into_iter()
                    .map(|s| (s.name, s.path))
                    .collect::<Vec<_>>()
            };
            let differs = || listed(true) != listed(false);
            if !trusted && (!session::project_files(&cwd).is_empty() || differs()) {
                // Nobody is asked here, so without this line the project's instructions would just be missing.
                eprintln!("{}", session::UNTRUSTED_HEADLESS);
            }
            let d = match session::create(&cwd, false, &overrides, true) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let configured = crate::home::read_json(&d.join("config.json"))
                .and_then(|c| c.as_object().cloned())
                .unwrap_or_default();
            let mut cfg = Config::defaults();
            cfg.update(&configured);
            if let Some(problem) = settings::credentials_problem(&cfg) {
                // Before any request: the service would only answer 401.
                let _ = std::fs::remove_dir_all(&d);
                let _ = std::fs::remove_dir_all(calltrace::trace_dir(&d));
                eprintln!("{problem}");
                if args.json {
                    emit(&json!({"type": "result", "status": "error", "summary": problem}));
                }
                return 2;
            }
            let taken: Vec<&str> = crate::tui::host::COMMANDS.iter().map(|(n, _)| *n).collect();
            let task = crate::usercommands::expand(&cwd, task.trim(), trusted, &taken)
                .unwrap_or_else(|| task.trim().to_string());
            let task_md = session::context_block(&cwd, trusted, cfg.text("shell"))
                + &task
                + &char::from(10).to_string();
            if let Err(e) = std::fs::write(d.join("task.md"), task_md) {
                eprintln!("cannot write the task: {e}");
                return 2;
            }
            run_headless(&d, args.json, None, &Map::new())
        }
    };
    if !summary.is_empty() {
        // The answer is what stdout is for: `x=$(handfree -p ...)` must not take an error for one.
        if rc == 0 {
            println!("{summary}");
        } else {
            eprintln!("{summary}");
        }
    }
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_events_name_streamed_text_and_edits() {
        let text = json_event(
            "stream",
            &json!({"event": "response.output_text.delta", "data": {"delta": "hi"}}),
        )
        .unwrap();
        assert_eq!(text, json!({"type": "text", "delta": "hi"}));
        let edit = json_event("transcript_edit", &json!({"before": 3, "after": 2})).unwrap();
        assert_eq!(
            edit,
            json!({"type": "context_edit", "before": 3, "after": 2})
        );
        assert!(json_event("log", &json!({"message": "x"})).is_none());
    }

    fn rendered(events: &[(&str, Value)]) -> String {
        let mut out = Vec::new();
        let mut progress = Progress::new();
        for (kind, data) in events {
            progress.render(&mut out, kind, data);
        }
        String::from_utf8(out).unwrap()
    }

    fn three_tools() -> Vec<(&'static str, Value)> {
        vec![
            (
                "stream",
                json!({"event": "response.output_text.delta", "data": {"delta": "I'll look at the files."}}),
            ),
            (
                "stream",
                json!({"event": "response.output_item.done", "data": {}}),
            ),
            (
                "tool_start",
                json!({"name": "bash", "args": {"command": "ls"}}),
            ),
            (
                "tool_end",
                json!({"name": "bash", "result": "Cargo.toml\nsrc\n[exit 0, 0.1s]"}),
            ),
            (
                "tool_start",
                json!({"name": "bash", "args": {"command": "cargo test --quiet"}}),
            ),
            (
                "tool_end",
                json!({"name": "bash", "result": "test result: ok. 12 passed; 0 failed\n[exit 0, 0.8s]"}),
            ),
            (
                "tool_start",
                json!({"name": "bash", "args": {"command": "git status --short"}}),
            ),
            (
                "tool_end",
                json!({"name": "bash", "result": " M src/cli/print.rs\n[exit 0, 0.2s]"}),
            ),
        ]
    }

    #[test]
    fn three_tool_calls_render_densely() {
        let text = rendered(&three_tools());
        println!("--- begin ---\n{text}--- end ---");
        let expected = "I'll look at the files.\n\
                        ● ls\n\
                        \x20 Cargo.toml\n\
                        \x20 src  [exit 0, 0.1s]\n\
                        ● cargo test --quiet\n\
                        \x20 test result: ok. 12 passed; 0 failed  [exit 0, 0.8s]\n\
                        ● git status --short\n\
                        \x20  M src/cli/print.rs  [exit 0, 0.2s]\n";
        assert_eq!(text, expected);
        assert!(
            !text.contains("\n\n"),
            "a tool call left a blank line: {text:?}"
        );
    }

    #[test]
    fn a_result_keeps_its_first_lines_and_joins_the_exit_line() {
        assert_eq!(
            result_lines("a\nb\nc\n[exit 1, 2.0s]"),
            vec!["a", "b …  [exit 1, 2.0s]"]
        );
        assert_eq!(result_lines("a\nb\nc"), vec!["a", "b …"]);
        assert_eq!(result_lines("[exit 0, 0.1s]"), vec!["[exit 0, 0.1s]"]);
        assert!(result_lines("").is_empty());
    }
}
