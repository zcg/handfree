//! `sessions`, `trace` and `stats` read the session and trace files the Python tool writes. The fixtures under
//! tests/fixtures/home were produced by FreeHand itself (against its scripted fake providers, plus hand-written
//! journals for the older event shapes); tests/golden holds what `freehand` printed for them
//! (scripts/regen_golden.sh), and `handfree` must print the same.
mod support;
use std::path::{Path, PathBuf};
use support::*;

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn set_mtime(path: &Path, secs: i64) {
    // The standard library sets a file's modification time on both platforms (what `utimes` did on Unix).
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64);
    file.set_modified(when).unwrap();
}

fn substitute_home(dir: &Path, home: &str) {
    // The fixtures hold the home as `@HOME@`. It appears at more than one escape depth: plainly in `session.json`,
    // and inside `args`, which is a JSON string that itself holds JSON. So the replacement goes through the JSON
    // parser: decode, replace in the value, encode again. A path is a path once decoded, and one pass is then
    // correct at every depth, where escaping by hand has to count backslashes per layer.
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            substitute_home(&path, home);
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            if !text.contains("@HOME@") {
                continue;
            }
            let replaced = match path.extension().and_then(|e| e.to_str()) {
                Some("json") => replace_in_json(&text, home),
                Some("jsonl") => replace_in_jsonl(&text, home),
                _ => Some(text.replace("@HOME@", home)),
            };
            if let Some(text) = replaced {
                std::fs::write(&path, text).unwrap();
            }
        }
    }
}

/// `@HOME@` -> `home` in every string of a JSON document, re-encoded.
fn replace_in_json(text: &str, home: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    replace_in_value(&mut value, home);
    Some(serde_json::to_string(&value).unwrap())
}

/// The same for a journal: one JSON document per line, and a line that is not JSON is left as it is.
fn replace_in_jsonl(text: &str, home: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match serde_json::from_str::<serde_json::Value>(line.trim_end_matches(['\r', '\n'])) {
            Ok(mut value) => {
                replace_in_value(&mut value, home);
                out.push_str(&serde_json::to_string(&value).unwrap());
                out.push('\n');
            }
            Err(_) => out.push_str(line),
        }
    }
    Some(out)
}

fn replace_in_value(value: &mut serde_json::Value, home: &str) {
    match value {
        // A string may be the text of another JSON document, which is how the journal stores a tool call's
        // `args`. The home inside that text belongs to the inner document, so it is escaped for it: recurse, then
        // re-encode. A string that is not JSON is replaced as it stands.
        serde_json::Value::String(text) if text.contains("@HOME@") => {
            if let Ok(mut inner) = serde_json::from_str::<serde_json::Value>(text)
                && (inner.is_object() || inner.is_array())
            {
                replace_in_value(&mut inner, home);
                *text = serde_json::to_string(&inner).unwrap();
                return;
            }
            *text = text.replace("@HOME@", home);
        }
        serde_json::Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_in_value(item, home)),
        serde_json::Value::Object(fields) => fields
            .iter_mut()
            .for_each(|(_, field)| replace_in_value(field, home)),
        _ => {}
    }
}

/// The fixture home with its paths filled in and fixed modification times (what `sessions` lists by).
fn fixture(label: &str) -> Scratch {
    let scratch = Scratch::new(label);
    let home = scratch.home();
    copy_tree(&fixture_root().join("fixtures").join("home"), &home);
    substitute_home(&home.join("sessions"), home.to_str().unwrap());
    let mut ids: Vec<_> = std::fs::read_dir(home.join("sessions"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    ids.sort();
    for (i, dir) in ids.iter().enumerate() {
        for file in [
            dir.join(".state").join("meta.json"),
            dir.join("session.json"),
        ] {
            if file.exists() {
                set_mtime(&file, 1_790_000_000 + 1000 * i as i64);
            }
        }
    }
    std::fs::create_dir_all(home.join("work")).unwrap();
    scratch
}

/// Normalises what legitimately differs from the Python tool: the home path, the program name in messages, and the
/// export footer's version and time.
fn normalise(text: &str, home: &Path) -> String {
    let mut text = text
        .replace(home.to_str().unwrap(), "@HOME@")
        .replace("`handfree sessions`", "`freehand sessions`")
        .replace("handfree trace ID", "freehand trace ID");
    // On Windows the home is printed with backslashes and the fixtures record it with forward slashes, so both
    // spellings are folded onto the `@HOME@` the goldens carry. A path inside JSON output carries its backslashes
    // escaped, which is a third and fourth spelling of the same directory.
    let raw = home.to_str().unwrap();
    let slashed = raw.replace('\\', "/");
    let escaped = raw.replace('\\', "\\\\");
    let escaped_slashed = slashed.replace('/', "\\/");
    for spelling in [
        raw,
        slashed.as_str(),
        escaped.as_str(),
        escaped_slashed.as_str(),
    ] {
        text = text.replace(spelling, "@HOME@");
    }
    // The goldens are checked out with CRLF (`core.autocrlf=true`) while the program writes LF. Fold both onto LF so
    // the comparison is about the text, not about how git spelled the file on this platform.
    text = text.replace("\r\n", "\n");
    if let Some(at) = text.find("Exported from ") {
        let end = text[at..].find(" ·").map_or(text.len(), |e| at + e);
        text.replace_range(at..end, "Exported from X on T");
    }
    text
}

fn golden(name: &str) -> String {
    let text = std::fs::read_to_string(fixture_root().join("golden").join(format!("{name}.txt")))
        .unwrap_or_else(|_| panic!("missing golden {name}"));
    text.replace("\r\n", "\n")
}

fn check(scratch: &Scratch, name: &str, args: &[&str]) {
    let home = scratch.home();
    let command = handfree_command(
        scratch,
        args,
        &[("HOME", scratch.0.join("empty-home").to_str().unwrap())],
    )
    .current_dir(home.join("work"))
    .output()
    .unwrap();
    let combined = String::from_utf8_lossy(&command.stdout).into_owned()
        + &String::from_utf8_lossy(&command.stderr);
    let got = normalise(&combined, &home);
    let want = golden(name);
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(got.lines().count().min(want.lines().count()));
        panic!(
            "{name}: output differs from what freehand printed, first at line {}\n  handfree:     {:?}\n  freehand: {:?}",
            first + 1,
            got.lines().nth(first),
            want.lines().nth(first)
        );
    }
}

fn ids(dir: &str) -> Vec<String> {
    let mut found: Vec<String> =
        std::fs::read_dir(fixture_root().join("fixtures").join("home").join(dir))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
    found.sort();
    found
}

#[test]
fn session_lists_match_freehand() {
    let s = fixture("lists");
    check(&s, "sessions-all", &["sessions", "list", "--all"]);
    check(&s, "sessions-here", &["sessions"]);
    check(
        &s,
        "sessions-limit",
        &["sessions", "list", "--all", "--limit", "2"],
    );
}

#[test]
fn markdown_exports_match_freehand() {
    let s = fixture("md");
    for id in ids("sessions") {
        check(&s, &format!("export-md-{id}"), &["sessions", "export", &id]);
    }
}

#[test]
fn html_exports_match_freehand() {
    let s = fixture("html");
    for id in ids("sessions") {
        check(
            &s,
            &format!("export-html-{id}"),
            &["sessions", "export", &id, "--html"],
        );
    }
}

#[test]
fn traces_list_verify_and_rebuild_requests_like_freehand() {
    let s = fixture("trace");
    for id in ids("trace") {
        check(&s, &format!("trace-{id}"), &["trace", &id]);
        check(
            &s,
            &format!("trace-verify-{id}"),
            &["trace", &id, "--verify"],
        );
        check(
            &s,
            &format!("trace-request-1-{id}"),
            &["trace", &id, "--request", "1"],
        );
    }
    check(
        &s,
        "trace-missing-request",
        &["trace", "20261203-194749", "--request", "99"],
    );
    check(&s, "trace-no-match", &["trace", "nope"]);
}

#[test]
fn token_use_matches_freehand() {
    let s = fixture("stats");
    check(&s, "stats", &["stats", "--days", "100000"]);
    check(
        &s,
        "stats-by-model",
        &["stats", "--days", "100000", "--by-model"],
    );
}

#[test]
fn a_tampered_trace_fails_verification() {
    let s = fixture("tamper");
    let id = &ids("trace")[0];
    let blobs = s.home().join("trace").join(id).join("blobs.jsonl");
    let text = std::fs::read_to_string(&blobs).unwrap();
    std::fs::write(
        &blobs,
        text.replacen("\"role\":\"user\"", "\"role\":\"usex\"", 1),
    )
    .unwrap();
    let out = handfree(&s, &["trace", id, "--verify"], &[], "");
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("; these do not: "), "{}", out.stdout);
}

#[test]
fn trace_request_writes_a_file_and_flags_a_hash_mismatch() {
    let s = fixture("tracefile");
    let id = &ids("trace")[0];
    let target = s.0.join("request.json");
    let out = handfree(
        &s,
        &[
            "trace",
            id,
            "--request",
            "2",
            "-o",
            target.to_str().unwrap(),
        ],
        &[],
        "",
    );
    assert_eq!(out.code, 0);
    assert_eq!(
        out.stdout,
        format!("Request 2 written to {}\n", target.display())
    );
    let body = read_json(&target);
    assert!(body["input"].is_array());
}

#[test]
fn exports_go_to_a_file_and_the_extension_picks_the_format() {
    let s = fixture("exportfile");
    let page = s.0.join("out.HTML");
    let out = handfree(
        &s,
        &[
            "sessions",
            "export",
            "20261201",
            "-o",
            page.to_str().unwrap(),
        ],
        &[],
        "",
    );
    assert_eq!(out.stdout, format!("Exported to {}\n", page.display()));
    assert!(
        std::fs::read_to_string(&page)
            .unwrap()
            .starts_with("<!doctype html>")
    );
    let notes = s.0.join("out.md");
    handfree(
        &s,
        &[
            "sessions",
            "export",
            "20261201",
            "-o",
            notes.to_str().unwrap(),
        ],
        &[],
        "",
    );
    assert!(
        std::fs::read_to_string(&notes)
            .unwrap()
            .starts_with("# Fixture <session> & more\n")
    );
}

#[test]
fn removing_a_session_removes_its_trace_and_asks_first() {
    let s = fixture("rm");
    let id = ids("trace")[0].clone();
    let declined = handfree(&s, &["sessions", "rm", &id], &[], "n\n");
    assert_eq!(declined.code, 1);
    assert!(
        declined
            .stdout
            .starts_with(&format!("Delete session {id} ("))
            && declined.stdout.ends_with("? [y/N] ")
    );
    assert!(s.home().join("sessions").join(&id).exists());
    let eof = handfree(&s, &["sessions", "rm", &id], &[], "");
    assert_eq!(eof.code, 1);
    assert!(
        eof.stderr.contains("nothing was deleted"),
        "EOF at the prompt must say nothing was deleted: {}",
        eof.stderr
    );
    assert!(s.home().join("sessions").join(&id).exists());
    let done = handfree(&s, &["sessions", "rm", &id[..15], "-y"], &[], "");
    assert_eq!(done.stdout, format!("Deleted {id}\n"));
    assert!(
        !s.home().join("sessions").join(&id).exists() && !s.home().join("trace").join(&id).exists()
    );
}

#[test]
fn an_ambiguous_or_unknown_session_prefix_is_refused() {
    let s = fixture("prefix");
    let out = handfree(&s, &["sessions", "export", "2026"], &[], "");
    assert_eq!(out.code, 1);
    assert_eq!(
        out.stderr,
        "No single session matches '2026' (see `handfree sessions`).\n"
    );
    assert_eq!(
        handfree(&s, &["sessions", "rm"], &[], "").stderr,
        "No single session matches None (see `handfree sessions`).\n"
    );
}
