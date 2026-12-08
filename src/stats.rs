//! `handfree stats`: token use over a period, from FreeHand sessions and (for comparison) Codex and Claude Code logs.
use crate::config::{int_of, truthy};
use crate::pricing;
use crate::session;
use crate::{config, home};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default, Clone)]
pub struct Totals {
    pub sessions: BTreeSet<String>,
    pub calls: i64,
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
    pub cost: f64,
    pub unpriced: i64,
}

struct Usage<'a> {
    session: &'a str,
    model: &'a str,
    calls: i64,
    input: i64,
    cached: i64,
    written: i64,
    output: i64,
    /// A cost already known (FreeHand records its own); `None` means estimate it from the price table.
    cost: Option<f64>,
}

impl Totals {
    fn add(&mut self, u: Usage) {
        self.sessions.insert(u.session.to_string());
        self.calls += u.calls;
        self.input += u.input;
        self.cached += u.cached;
        self.written += u.written;
        self.output += u.output;
        match u
            .cost
            .or_else(|| pricing::estimate(u.model, u.input, u.cached, u.written, u.output))
        {
            Some(cost) => self.cost += cost,
            None => self.unpriced += u.input,
        }
    }
}

/// Totals by `"<tool>|<model>"` in the order first seen.
#[derive(Default)]
pub struct ByKey(Vec<(String, Totals)>);

impl ByKey {
    fn entry(&mut self, key: String) -> &mut Totals {
        let at = self
            .0
            .iter()
            .position(|(k, _)| *k == key)
            .unwrap_or_else(|| {
                self.0.push((key, Totals::default()));
                self.0.len() - 1
            });
        &mut self.0[at].1
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn json_lines(path: &Path) -> Vec<Value> {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn model_name(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn freehand(since: f64, by: &mut ByKey) {
    for s in session::all_sessions() {
        if s.updated < since {
            continue;
        }
        let meta = &s.meta;
        let model = home::read_json(&s.path.join("config.json"))
            .map(|c| c["model"].clone())
            .unwrap_or(Value::Null);
        let cost = if meta.get("cost_known").is_none_or(truthy) {
            Some(config::number(&meta["cost_usd"]).unwrap_or(0.0))
        } else {
            None
        };
        let name = model_name(&model);
        by.entry(format!("Freehand|{name}")).add(Usage {
            session: &s.id,
            model: if model.is_null() { "" } else { &name },
            calls: int_of(&meta["model_calls"]),
            input: int_of(&meta["input_tokens"]),
            cached: int_of(&meta["cached_tokens"]),
            written: int_of(&meta["cache_write_tokens"]),
            output: int_of(&meta["output_tokens"]),
            cost,
        });
    }
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>, matches: &dyn Fn(&str) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, found, matches);
        } else if matches(&entry.file_name().to_string_lossy()) {
            found.push(path);
        }
    }
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn codex(since: f64, by: &mut ByKey, root: &Path) {
    let mut paths = vec![];
    walk(root, &mut paths, &|name| {
        name.starts_with("rollout-") && name.ends_with(".jsonl")
    });
    for path in paths {
        if home::mtime(&path).unwrap_or(0.0) < since {
            continue;
        }
        let (mut model, mut total, mut calls) = (Value::Null, None, 0);
        for ev in json_lines(&path) {
            let payload = &ev["payload"];
            if ev["type"] == "turn_context" && truthy(&payload["model"]) {
                model = payload["model"].clone();
            } else if ev["type"] == "event_msg"
                && payload["type"] == "token_count"
                && truthy(&payload["info"])
            {
                calls += 1;
                if truthy(&payload["info"]["total_token_usage"]) {
                    total = Some(payload["info"]["total_token_usage"].clone());
                }
            }
        }
        if let Some(total) = total.filter(truthy) {
            let name = model_name(&model);
            by.entry(format!("Codex|{name}")).add(Usage {
                session: &stem(&path),
                model: &name,
                calls,
                input: int_of(&total["input_tokens"]),
                cached: int_of(&total["cached_input_tokens"]),
                written: int_of(&total["cache_write_input_tokens"]),
                output: int_of(&total["output_tokens"]),
                cost: None,
            });
        }
    }
}

fn claude_code(since: f64, by: &mut ByKey, root: &Path) {
    let Ok(projects) = fs::read_dir(root) else {
        return;
    };
    let mut paths = vec![];
    let mut dirs: Vec<_> = projects
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let mut files: Vec<_> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        files.sort();
        paths.extend(
            files
                .into_iter()
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl") && p.is_file()),
        );
    }
    for path in paths {
        if home::mtime(&path).unwrap_or(0.0) < since {
            continue;
        }
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for ev in json_lines(&path) {
            let (msg, usage) = (&ev["message"], &ev["message"]["usage"]);
            if ev["type"] != "assistant" || !truthy(usage) {
                continue;
            }
            if !seen.insert((msg["id"].to_string(), ev["requestId"].to_string())) {
                continue;
            }
            let (read, written) = (
                int_of(&usage["cache_read_input_tokens"]),
                int_of(&usage["cache_creation_input_tokens"]),
            );
            let name = model_name(&msg["model"]);
            by.entry(format!("Claude Code|{name}")).add(Usage {
                session: &stem(&path),
                model: &name,
                calls: 1,
                input: int_of(&usage["input_tokens"]) + read + written,
                cached: read,
                written,
                output: int_of(&usage["output_tokens"]),
                cost: None,
            });
        }
    }
}

pub fn collect(days: f64) -> ByKey {
    let since = home::now() - days * 86_400.0;
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".to_string()));
    let mut by = ByKey::default();
    freehand(since, &mut by);
    codex(since, &mut by, &home.join(".codex").join("sessions"));
    claude_code(since, &mut by, &home.join(".claude").join("projects"));
    by
}

/// `f"{x:,.2f}"`.
fn dollars(x: f64) -> String {
    let fixed = format!("{x:.2}");
    let (whole, frac) = fixed.split_once('.').unwrap_or((&fixed, "00"));
    let (sign, digits) = whole.strip_prefix('-').map_or(("", whole), |d| ("-", d));
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{sign}{grouped}.{frac}")
}

pub fn report(by: &ByKey, by_model: bool) -> Vec<String> {
    let mut groups: Vec<(String, Totals)> = vec![];
    for (key, t) in &by.0 {
        let (tool, model) = key.split_once('|').expect("keys hold a tool and a model");
        let name = if by_model {
            format!("{tool} · {model}")
        } else {
            tool.to_string()
        };
        let at = groups
            .iter()
            .position(|(n, _)| *n == name)
            .unwrap_or_else(|| {
                groups.push((name, Totals::default()));
                groups.len() - 1
            });
        let g = &mut groups[at].1;
        g.sessions.extend(t.sessions.iter().cloned());
        g.calls += t.calls;
        g.input += t.input;
        g.cached += t.cached;
        g.written += t.written;
        g.output += t.output;
        g.cost += t.cost;
        g.unpriced += t.unpriced;
    }
    let width = groups
        .iter()
        .map(|(n, _)| n.chars().count())
        .chain([8])
        .max()
        .unwrap_or(8);
    let mut rows = vec![format!(
        "{:width$}  sessions   calls     input  cached    output  est. cost at API prices",
        ""
    )];
    groups.sort_by_key(|(_, g)| std::cmp::Reverse(g.input));
    for (name, g) in &groups {
        let cached = if g.input != 0 {
            format!("{:.0}%", 100.0 * g.cached as f64 / g.input as f64)
        } else {
            "-".to_string()
        };
        let cost = format!(
            "${}{}",
            dollars(g.cost),
            if g.unpriced != 0 { " + unpriced" } else { "" }
        );
        let pad = width.saturating_sub(name.chars().count());
        rows.push(format!(
            "{name}{}  {:>8}  {:>6}  {:>7.2}M  {cached:>6}  {:>7.3}M  {cost}",
            " ".repeat(pad),
            g.sessions.len(),
            g.calls,
            g.input as f64 / 1e6,
            g.output as f64 / 1e6,
        ));
    }
    rows
}

/// `f"{x:g}"` for the period in days.
fn general(x: f64) -> String {
    if x == 0.0 {
        return "0".to_string();
    }
    let sci = format!("{x:.5e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: String| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    };
    if (-4..6).contains(&exp) {
        trim(format!("{:.*}", (5 - exp).max(0) as usize, x))
    } else {
        format!(
            "{}e{}{:02}",
            trim(mantissa.to_string()),
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    }
}

pub fn run(args: &[String]) -> i32 {
    let parsed = match crate::cliargs::parse("stats", args, &["--days"], &["--by-model"]) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let days = match parsed.value("--days") {
        Some(text) => match text.parse::<f64>() {
            Ok(days) => days,
            Err(_) => {
                return crate::cliargs::usage_error(
                    "stats",
                    &format!("argument --days: invalid float value: '{text}'"),
                );
            }
        },
        None => 7.0,
    };
    let by = collect(days);
    println!(
        "Token use in the last {} days (Freehand sessions; Codex and Claude Code from their local logs)",
        general(days)
    );
    for line in report(&by, parsed.flag("--by-model")) {
        println!("{line}");
    }
    if by.is_empty() {
        println!("Nothing recorded in this period.");
    }
    0
}
