//! `handfree check`: a live check of a provider or the ChatGPT sign-in, as FreeHand's `cmd_check` runs it. It lists
//! the models, then runs a tiny agent in a throwaway session that streams, calls bash, carries reasoning and harness
//! status messages across requests, and finishes.
use crate::agent::{Agent, Stop};
use crate::auth::{self, Store};
use crate::cliargs;
use crate::config::{Config, truthy};
use crate::providers::{self, Exchange, ProviderKind, Request, SendError};
use crate::pyjson;
use crate::session;
use crate::settings;
use crate::{connections, home, models};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

/// Live checks use this model by default, not the benchmark model.
const CHECK_MODEL: &str = "gpt-6.1-sol";
const CHECK_TASK: &str = "This is a connectivity check of the Freehand harness. Call the bash tool with command \
                          'echo freehand-check && cat check_token.txt' right now, then reply with its output.";
const EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// The services `check` takes as its positional argument, in the order `login --help` lists them.
fn service_choices() -> Vec<&'static str> {
    connections::services().map(|s| s.name).collect()
}

fn report(passed: bool, text: &str) {
    println!("  {} {text}", if passed { "✓" } else { "✗" });
}

/// The tool results in a transcript, whichever way the provider writes them (`_tool_outputs`).
fn tool_outputs(items: &[Value], provider: &str) -> Vec<String> {
    if provider == ProviderKind::Responses.name() {
        return items
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .map(|i| pyjson::py_str(&i["output"]))
            .collect();
    }
    if provider == ProviderKind::Anthropic.name() {
        return items
            .iter()
            .filter(|i| i["role"] == "user" && i["content"].is_array())
            .flat_map(|i| i["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_result")
            .map(|b| pyjson::py_str(&b["content"]))
            .collect();
    }
    items
        .iter()
        .filter(|i| i["role"] == "tool")
        .map(|i| pyjson::py_str(&i["content"]))
        .collect()
}

/// Two direct calls: one that needs some reasoning, then one that sends its encrypted reasoning back.
fn reasoning_round_trip(
    token: &str,
    model: &str,
    api_base: &str,
) -> Result<(bool, String), String> {
    struct Quiet;
    impl Exchange for Quiet {
        fn sending(&mut self, _body: &Value, _key: &str, _cache_points: Option<&[usize]>) {}
        fn on_stream(&mut self, _kind: &str, _data: &Value) -> Result<(), SendError> {
            Ok(())
        }
        fn cancelled(&self) -> bool {
            crate::cancel::requested()
        }
    }
    fn call(token: &str, model: &str, api_base: &str, items: Vec<Value>) -> Result<Value, String> {
        let mut cfg = Config::defaults();
        cfg.set("model", json!(model));
        cfg.set("api_base", json!(api_base));
        cfg.set("reasoning_effort", json!("high"));
        cfg.set("stream", json!(true));
        cfg.set("store", json!(false));
        cfg.set("prompt_cache_key", json!(false));
        let prompt = "You are a careful assistant.";
        let tools = json!([]);
        let session_id = home::uuid4_hex();
        let opencode_session = providers::opencode_session_id(&session_id, home::now());
        let mut request_ends: Vec<usize> = vec![];
        let mut no_stream_options = false;
        let req = Request {
            cfg: &cfg,
            prompt,
            items: &items,
            tools: &tools,
            session_id: &session_id,
            opencode_session: &opencode_session,
            request_ends: &mut request_ends,
            no_stream_options: &mut no_stream_options,
            token: Some(token),
            chatgpt: false,
            keepalive: false,
        };
        providers::send(ProviderKind::Responses, req, &mut Quiet).map_err(|e| format!("{e:?}"))
    }
    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
    }

    let first_items = vec![user(
        "A train leaves at 09:47 and arrives at 14:12; a second leg takes 2h55m after a 38-minute wait. \
         At what time does the trip end? Answer with the time only.",
    )];
    let first = call(token, model, api_base, first_items.clone())?;
    let kept: Vec<Value> = first["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|it| it["type"] == "reasoning" && truthy(&it["encrypted_content"]))
        .map(|it| {
            let mut kept = Map::new();
            for key in ["type", "id", "summary", "encrypted_content"] {
                if let Some(v) = it.get(key) {
                    kept.insert(key.to_string(), v.clone());
                }
            }
            Value::Object(kept)
        })
        .collect();
    if kept.is_empty() {
        return Ok((false, "no encrypted reasoning item was returned".into()));
    }
    let answer: Vec<Value> = first["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|it| it["type"] == "message")
        .map(|it| json!({"type": "message", "role": "assistant", "content": it["content"]}))
        .collect();
    let mut second_items = first_items;
    second_items.extend(kept.iter().cloned());
    second_items.extend(answer);
    second_items.push(user("Add 1 hour 5 minutes to that. Time only."));
    let second = call(token, model, api_base, second_items)?;
    let passed = second["status"] == "completed";
    Ok((
        passed,
        format!(
            "{} item(s) returned and accepted on the next request",
            kept.len()
        ),
    ))
}

/// The throwaway session `check` runs its agent in.
struct CheckSession {
    dir: PathBuf,
    work: PathBuf,
}

impl CheckSession {
    fn create(run_cfg: &Map<String, Value>) -> Result<CheckSession, String> {
        let base = std::env::temp_dir().join(format!("freehand-check-{}", home::uuid4_hex()));
        let dir = base.join("session");
        let work = base.join("work");
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        fs::create_dir_all(&work).map_err(|e| format!("cannot create {}: {e}", work.display()))?;
        fs::write(work.join("check_token.txt"), "ok\n").map_err(|e| e.to_string())?;
        fs::write(dir.join("prompt.md"), session::PROMPT).map_err(|e| e.to_string())?;
        let task =
            session::context_block(&work, false, run_cfg.get("shell").and_then(Value::as_str))
                + CHECK_TASK
                + "\n";
        fs::write(dir.join("task.md"), task).map_err(|e| e.to_string())?;
        let mut config = run_cfg.clone();
        config.insert("workdir".into(), json!(work.display().to_string()));
        fs::write(
            dir.join("config.json"),
            pyjson::default(&Value::Object(config)),
        )
        .map_err(|e| e.to_string())?;
        Ok(CheckSession { dir, work })
    }
}

impl Drop for CheckSession {
    fn drop(&mut self) {
        if let Some(base) = self.dir.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let parsed = match cliargs::parse(
        "check",
        args,
        &[
            "--provider",
            "--api-base",
            "--api-key-env",
            "--model",
            "--effort",
        ],
        &[],
    ) {
        Ok(p) => p,
        Err(code) => return code,
    };
    if parsed.positional.len() > 1 {
        return cliargs::usage_error(
            "check",
            &format!(
                "unrecognized arguments: {}",
                parsed.positional[1..].join(" ")
            ),
        );
    }
    let service = parsed.positional.first().map(String::as_str).unwrap_or("");
    if !service.is_empty()
        && let Err(code) = cliargs::choice("check", "service", service, &service_choices())
    {
        return code;
    }
    if let Some(p) = parsed.value("--provider")
        && let Err(code) = cliargs::choice("check", "--provider", p, &providers::NAMES)
    {
        return code;
    }
    let effort = parsed.value("--effort").unwrap_or("low");
    if let Err(code) = cliargs::choice("check", "--effort", effort, &EFFORTS) {
        return code;
    }
    crate::cancel::install_sigint();

    // What the service preset sets besides its provider: its address, the variable its key is saved under, its model.
    let preset = connections::service(service);
    let mut overrides = Map::new();
    for (key, given, from_preset) in [
        (
            "provider",
            parsed.value("--provider"),
            preset.as_ref().map(|s| s.provider),
        ),
        (
            "api_base",
            parsed.value("--api-base"),
            preset.as_ref().map(|s| s.api_base),
        ),
        (
            "api_key_env",
            parsed.value("--api-key-env"),
            preset.as_ref().map(|s| s.api_key_env),
        ),
        (
            "model",
            parsed.value("--model"),
            preset.as_ref().map(|s| s.model),
        ),
    ] {
        let value = given
            .filter(|v| !v.is_empty())
            .or_else(|| from_preset.filter(|v| !v.is_empty()));
        if let Some(value) = value {
            overrides.insert(key.to_string(), json!(value));
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let cfg = match settings::new_config(&cwd, false, &overrides) {
        Ok(cfg) => Config(cfg),
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let prov_name = cfg.text_or("provider", ProviderKind::Responses.name());
    let store = Store::new();
    let acct = store.active();
    let signed_in = acct
        .as_ref()
        .is_some_and(|a| a.get("refresh_token").is_some_and(truthy));
    let default_base = ProviderKind::Responses.api_base();
    let use_chatgpt = prov_name == ProviderKind::Responses.name()
        && cfg.text_or("api_base", "").trim_end_matches('/') == default_base.trim_end_matches('/')
        && signed_in
        && !overrides.contains_key("api_key_env");
    let model_arg = parsed.value("--model").filter(|m| !m.is_empty());

    let mut run_cfg: Map<String, Value>;
    let model: String;
    if use_chatgpt {
        let acct = acct.expect("signed in");
        let who = ["email", "subject"]
            .iter()
            .find_map(|k| {
                acct.get(*k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        println!(
            "handfree {} check: Sign in with ChatGPT as {who}",
            crate::cli::VERSION
        );
        println!("  Using ChatGPT plan · Manage usage: {}", auth::USAGE_URL);
        println!("  This sends a few small requests on your ChatGPT plan.");
        let token = match store.access_token(false) {
            Ok(token) => token,
            Err(e) => {
                report(false, &format!("listing models failed: {e}"));
                return 1;
            }
        };
        let listed = match auth::list_models(&token, default_base) {
            Ok(listed) => listed,
            Err(e) => {
                report(false, &format!("listing models failed: {e}"));
                return 1;
            }
        };
        let slugs: Vec<String> = listed.into_iter().map(|(slug, _)| slug).collect();
        report(
            !slugs.is_empty(),
            &format!(
                "{} models available: {}",
                slugs.len(),
                if slugs.is_empty() {
                    "none".to_string()
                } else {
                    slugs[..slugs.len().min(12)].join(", ")
                }
            ),
        );
        let chosen = model_arg
            .map(str::to_string)
            .or_else(|| slugs.iter().find(|s| *s == CHECK_MODEL).cloned())
            .or_else(|| slugs.first().cloned());
        let Some(chosen) = chosen else { return 1 };
        model = chosen;
        run_cfg = Map::new();
        run_cfg.insert("model".into(), json!(model));
        run_cfg.insert("reasoning_effort".into(), json!(effort));
        run_cfg.insert("auth".into(), json!("chatgpt"));
        run_cfg.insert("max_turns".into(), json!(6));
    } else {
        if let Some(problem) = settings::credentials_problem(&cfg) {
            eprintln!("{problem}");
            return 1;
        }
        let base = cfg.text_or("api_base", "");
        let env = cfg.text_or("api_key_env", "");
        let key = match auth::request_key(&env) {
            Ok(key) => key,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        println!(
            "handfree {} check: {prov_name} at {base}",
            crate::cli::VERSION
        );
        let mut slugs: Vec<String> = vec![];
        let listed = models::refresh_models(key.as_deref().unwrap_or(""), &base, &prov_name);
        match listed {
            Ok(listed) => {
                slugs = listed
                    .iter()
                    .filter_map(|m| {
                        m["slug"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect();
                report(
                    !slugs.is_empty(),
                    &format!(
                        "{} models listed (sample: {})",
                        slugs.len(),
                        if slugs.is_empty() {
                            "none".to_string()
                        } else {
                            slugs[..slugs.len().min(6)].join(", ")
                        }
                    ),
                );
            }
            Err(e) => println!("  · model list skipped ({e})"),
        }
        let chosen = cfg
            .text("model")
            .map(str::to_string)
            .or_else(|| slugs.first().cloned())
            .unwrap_or_default();
        if chosen.is_empty() {
            eprintln!("Pass --model MODEL (none configured and model list returned none).");
            return 1;
        }
        model = chosen;
        run_cfg = cfg.0.clone();
        run_cfg.insert("model".into(), json!(model));
        run_cfg.insert("reasoning_effort".into(), json!(effort));
        run_cfg.insert("max_turns".into(), json!(6));
    }
    println!("  model for the run: {model} (reasoning effort {effort})");

    // What the run streamed, counted as it happens: the observer is owned by the agent, so the counts are shared.
    let events: Rc<RefCell<BTreeMap<String, i64>>> = Rc::new(RefCell::new(BTreeMap::new()));
    let check = match CheckSession::create(&run_cfg) {
        Ok(check) => check,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut agent = match Agent::open(&check.dir) {
        Ok(agent) => agent,
        Err(e) => {
            eprintln!("cannot open the session {}: {e}", check.dir.display());
            return 1;
        }
    };
    agent.log_to_stderr = false;
    agent.hooks = Some(crate::hooks::SessionHooks::attach(&check.dir, &check.work));
    let counted = Rc::clone(&events);
    agent.set_observer(Box::new(move |kind, data| {
        if kind == "stream"
            && let Some(name) = data["event"].as_str()
        {
            *counted.borrow_mut().entry(name.to_string()).or_insert(0) += 1;
        }
    }));
    let rc = match agent.run() {
        Ok(rc) => rc,
        Err(Stop::Cancelled) => {
            agent.interrupted();
            agent.finish("interrupted", "interrupted by the user");
            130
        }
        Err(stop) => {
            let reason = match &stop {
                Stop::Model(e) => e.to_string(),
                Stop::Busy(m) => m.clone(),
                Stop::NeedLogin(m) => m.clone(),
                Stop::Cancelled => String::new(),
            };
            agent.crashed(&reason);
            eprintln!("{reason}");
            1
        }
    };
    // FreeHand reads both back from the session it ran, so that what is reported is what was written to disk.
    let meta: Map<String, Value> = home::read_json(&check.dir.join(".state").join("meta.json"))
        .and_then(|m| m.as_object().cloned())
        .unwrap_or_default();
    let items: Vec<Value> = home::read_json(&check.dir.join("transcript.json"))
        .and_then(|t| t["items"].as_array().cloned())
        .unwrap_or_default();
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let calls = meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0);
    let done = status == "done";
    let summary = meta
        .get("finish_summary")
        .map(pyjson::py_str)
        .unwrap_or_default();
    let shown: String = if done {
        String::new()
    } else {
        format!(" — {}", summary.chars().take(600).collect::<String>())
    };
    report(
        done,
        &format!("agent run: status {status} after {calls} model calls{shown}"),
    );
    let events = events.borrow();
    let completed = events.get("response.completed").copied().unwrap_or(0);
    let item_done = events
        .get("response.output_item.done")
        .copied()
        .unwrap_or(0);
    let total: i64 = events.values().sum();
    report(
        completed >= 1 && item_done >= 1,
        &format!("streaming: {completed} completed responses, {total} events"),
    );
    let outputs = tool_outputs(&items, &prov_name);
    let ran_bash = outputs.iter().any(|o| o.contains("freehand-check"));
    report(ran_bash, "function tool call (bash) accepted and executed");
    // Every report gates the outcome, as FreeHand's `ok = ok and passed` does.
    let mut ok = done && completed >= 1 && item_done >= 1 && ran_bash;
    if use_chatgpt {
        let (passed, detail) = match store.access_token(false) {
            Ok(token) => match reasoning_round_trip(&token, &model, default_base) {
                Ok(outcome) => outcome,
                Err(e) => (false, format!("failed: {e}")),
            },
            Err(e) => (false, format!("failed: {e}")),
        };
        report(passed, &format!("encrypted reasoning round trip: {detail}"));
        ok = ok && passed;
        let developer = items.iter().filter(|i| i["role"] == "developer").count();
        let passed = developer > 0 && done && calls >= 2;
        report(
            passed,
            &format!("developer-role status messages accepted ({developer} in the transcript)"),
        );
        ok = ok && passed;
    } else {
        let passed = done && calls >= 2;
        report(
            passed,
            &format!("multi-turn tool + status round trip accepted ({calls} model calls)"),
        );
        ok = ok && passed;
    }
    let count = |k: &str| meta.get(k).and_then(Value::as_i64).unwrap_or(0);
    println!(
        "  tokens: input {} (cached {}), output {}",
        pyjson::commas(count("input_tokens")),
        pyjson::commas(count("cached_tokens")),
        pyjson::commas(count("output_tokens"))
    );
    let all = ok && rc == 0;
    println!(
        "{}",
        if all {
            "All checks passed."
        } else {
            "Some checks failed."
        }
    );
    i32::from(!all)
}
