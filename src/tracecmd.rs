//! `handfree trace`: what each model call of a session was sent and got back, rebuilt from its call trace.
//!
//! The trace lives beside the session (`$FREEHAND_HOME/trace/<id>/`): `blobs.jsonl` holds every distinct JSON value
//! once, keyed by the sha256 of its JSON; `requests.jsonl` records, per model call, the frame (everything but the item
//! list), how many items it shares with the previous request's list, and the hashes it adds. A request is rebuilt
//! exactly as it was sent, and `sha` proves it.
use crate::calltrace::{Reader, trace_dir};
use crate::cliargs;
use crate::config::{int_of, truthy};
use crate::pyjson;
use crate::session;
use serde_json::Value;
use std::fs;

pub fn run(args: &[String]) -> i32 {
    let parsed = match cliargs::parse("trace", args, &["--request", "--output|-o"], &["--verify"]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let request = match parsed
        .value("--request")
        .map(|t| t.parse::<i64>().map_err(|_| t))
    {
        Some(Err(text)) => {
            return cliargs::usage_error(
                "trace",
                &format!("argument --request: invalid int value: '{text}'"),
            );
        }
        Some(Ok(n)) => Some(n),
        None => None,
    };
    let id = parsed.positional.first().filter(|s| !s.is_empty());
    let dir = match id {
        Some(id) => session::find(id),
        None => {
            let cwd = std::env::current_dir().unwrap_or_default();
            session::for_cwd(&cwd, false)
                .into_iter()
                .next()
                .map(|s| s.path)
        }
    };
    let Some(dir) = dir else {
        match id {
            Some(id) => eprintln!(
                "No single session matches {} (see `handfree sessions`).",
                pyjson::py_repr(id)
            ),
            None => eprintln!("No session here yet (pass a session ID)."),
        }
        return 1;
    };
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let trace = trace_dir(&dir);
    let reader = Reader::open(&trace);
    if reader.requests.is_empty() {
        eprintln!(
            "{name} has no call trace: sessions record one from this version of Freehand on."
        );
        return 1;
    }
    if let Some(n) = request {
        if reader.request(n).is_none() {
            let largest = reader.requests.iter().map(|r| r.n).max().unwrap_or(0);
            eprintln!("No request {n}; this session has 1 to {largest}.");
            return 1;
        }
        let body = match reader.body(n) {
            Ok(body) => pyjson::indented(&body) + "\n",
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        match parsed.value("--output") {
            Some(path) => {
                if let Err(e) = fs::write(path, &body) {
                    eprintln!("cannot write {path}: {e}");
                    return 1;
                }
                let note = if reader.check(n) {
                    ""
                } else {
                    " (it does NOT match the recorded hash)"
                };
                println!("Request {n} written to {path}{note}");
            }
            None => print!("{body}"),
        }
        return 0;
    }
    if parsed.flag("--verify") {
        let bad: Vec<String> = reader
            .requests
            .iter()
            .filter(|r| !reader.check(r.n))
            .map(|r| r.n.to_string())
            .collect();
        let tail = if bad.is_empty() {
            String::new()
        } else {
            format!("; these do not: {}", bad.join(", "))
        };
        println!(
            "{} of {} requests rebuild exactly as sent{tail}",
            reader.requests.len() - bad.len(),
            reader.requests.len()
        );
        return i32::from(!bad.is_empty());
    }
    let mut edits: Vec<(i64, Vec<&Value>)> = vec![];
    for ev in &reader.edits {
        let turn = int_of(&ev["turn"]);
        match edits.iter_mut().find(|(t, _)| *t == turn) {
            Some((_, list)) => list.push(ev),
            None => edits.push((turn, vec![ev])),
        }
    }
    let edit_count: usize = edits.iter().map(|(_, l)| l.len()).sum();
    let size: u64 = fs::read_dir(&trace)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum();
    let failed = reader
        .responses
        .values()
        .flatten()
        .filter(|x| !truthy(&x["ok"]))
        .count();
    println!(
        "{name} · {} requests ({failed} failed) · {edit_count} context edits · trace {:.1} MB",
        reader.requests.len(),
        size as f64 / 1e6
    );
    println!(
        "{:>4}  {:>4}  {:>5}  {:>4}  outcome",
        "#", "turn", "items", "new"
    );
    let count = |v: &Value| v.as_array().map_or(0, Vec::len);
    for rec in &reader.requests {
        if let Some(at) = edits.iter().position(|(t, _)| *t == rec.turn - 1) {
            for ev in edits.remove(at).1 {
                println!(
                    "      edit ({}): {} items removed, {} written, {} in the transcript after it",
                    ev["when"].as_str().unwrap_or(""),
                    count(&ev["removed"]),
                    count(&ev["added"]),
                    count(&ev["after"])
                );
            }
        }
        let outcome = reader.responses.get(&rec.n).and_then(|outs| outs.last());
        let what = match outcome {
            Some(o) if truthy(&o["ok"]) => {
                format!(
                    "ok · {} in, {} out",
                    thousands(int_of(&o["usage"]["input_tokens"])),
                    thousands(int_of(&o["usage"]["output_tokens"]))
                )
            }
            Some(o) => {
                let reason = [&o["status"], &o["error_type"]]
                    .into_iter()
                    .find(|v| truthy(v))
                    .map_or("no answer".to_string(), |v| {
                        v.as_str().map_or_else(|| v.to_string(), str::to_string)
                    });
                format!("failed: {reason}")
            }
            None => "no outcome (cut short)".to_string(),
        };
        println!(
            "{:>4}  {:>4}  {:>5}  {:>4}  {what}",
            rec.n, rec.turn, rec.items, rec.added
        );
    }
    println!(
        "handfree trace ID --request N prints a request exactly as sent; --verify checks them all."
    );
    0
}

pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}
