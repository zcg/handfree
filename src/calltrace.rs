//! A lossless record of what the model was sent and what came back, in FreeHand's on-disk format, so either agent
//! can read the other's. It lives beside the session, never inside it: it holds the context the model removed.
//!
//!   blobs.jsonl      every distinct JSON value once, keyed by the sha256 of its JSON: {"h": ..., "v": ...}
//!   requests.jsonl   per attempt to call the model a request line and then its outcome; per context edit what it
//!                    removed and added; notes such as streamed reasoning summaries.
//!
//! A request is its frame (everything but the item list) with the item list put back under `key`; the list is the
//! first `keep` items of the previous request's list followed by `add`. `sha` is the sha256 of the request as
//! Python's json.dumps writes it, which is what FreeHand sends, so a rebuilt request can be checked.

use crate::home::{append_line, now, sha256_hex};
use crate::pyjson;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const HOLE: &str = "<items>";

/// Where the trace of a run rooted at `root` goes: a FreeHand session ($FREEHAND_HOME/sessions/<id>) uses
/// $FREEHAND_HOME/trace/<id>; anything else a hidden sibling, .<name>.trace.
pub fn trace_dir(root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = root.parent().unwrap_or(Path::new("/"));
    if parent.file_name().is_some_and(|n| n == "sessions") {
        return parent
            .parent()
            .unwrap_or(Path::new("/"))
            .join("trace")
            .join(name);
    }
    parent.join(format!(".{name}.trace"))
}

/// `items` with a prompt-cache breakpoint on the last content block of each item in `points`.
pub fn mark_cache_points(items: &[Value], points: &[usize]) -> Vec<Value> {
    let mut out = items.to_vec();
    for &i in points {
        if let Some(last) = out
            .get_mut(i)
            .and_then(|it| it["content"].as_array_mut())
            .and_then(|c| c.last_mut())
        {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    out
}

/// Lines of a JSONL file; a line cut by a crash mid-write is skipped.
fn lines(path: &Path) -> Vec<Value> {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn hashes(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub struct Trace {
    blobs: PathBuf,
    requests: PathBuf,
    seen: HashSet<String>,
    n: i64,
    last: Vec<String>,
}

impl Trace {
    pub fn open(dir: &Path) -> Trace {
        let _ = fs::create_dir_all(dir);
        let blobs = dir.join("blobs.jsonl");
        let requests = dir.join("requests.jsonl");
        let mut seen = HashSet::new();
        if let Ok(f) = fs::File::open(&blobs) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                // The hash is 64 hex characters at a fixed byte offset, but a hand-edited or truncated line can put
                // a multi-byte character across byte 70, and slicing there panics while the trace is opened.
                if line.starts_with("{\"h\":\"")
                    && let Some(h) = line.get(6..70)
                {
                    seen.insert(h.to_string());
                }
            }
        }
        let (mut n, mut last) = (0, Vec::new());
        for rec in lines(&requests) {
            if rec["kind"] == "request" {
                n = rec["n"].as_i64().unwrap_or(n);
                let keep = (rec["keep"].as_u64().unwrap_or(0) as usize).min(last.len());
                last.truncate(keep);
                last.extend(hashes(&rec["add"]));
            }
        }
        Trace {
            blobs,
            requests,
            seen,
            n,
            last,
        }
    }

    pub fn put(&mut self, value: &Value) -> String {
        let text = pyjson::compact(value);
        let h = sha256_hex(text.as_bytes());
        if self.seen.insert(h.clone()) {
            let _ = append_line(&self.blobs, &format!("{{\"h\":\"{h}\",\"v\":{text}}}"));
        }
        h
    }

    /// Records a request about to be sent (its items unmarked, `cache_points` beside them); returns its number.
    pub fn request(
        &mut self,
        body: &Value,
        key: &str,
        turn: i64,
        cache_points: Option<&[usize]>,
    ) -> i64 {
        let items = body[key].as_array().cloned().unwrap_or_default();
        let hs: Vec<String> = items.iter().map(|it| self.put(it)).collect();
        let keep = hs
            .iter()
            .zip(&self.last)
            .take_while(|(a, b)| a == b)
            .count();
        let raw = match cache_points.filter(|p| !p.is_empty()) {
            Some(points) => {
                let mut sent = body.clone();
                sent[key] = Value::Array(mark_cache_points(&items, points));
                pyjson::default(&sent)
            }
            None => pyjson::default(body),
        };
        let mut frame = body.as_object().cloned().unwrap_or_default();
        if let Some(slot) = frame.get_mut(key) {
            *slot = json!(HOLE);
        }
        self.n += 1;
        let mut rec = json!({
            "n": self.n, "kind": "request", "ts": pyjson::round(now(), 3), "turn": turn,
            "frame": self.put(&Value::Object(frame)), "key": key, "keep": keep, "add": hs[keep..],
            "items": hs.len(), "sha": sha256_hex(raw.as_bytes()), "bytes": raw.len(),
        });
        if let Some(points) = cache_points.filter(|p| !p.is_empty()) {
            rec["cache_points"] = json!(points);
        }
        self.write(&rec);
        self.last = hs;
        self.n
    }

    pub fn response(&mut self, n: i64, ok: bool, mut fields: Map<String, Value>) {
        if let Some(Value::Array(output)) = fields.get("output").cloned() {
            let hs: Vec<Value> = output.iter().map(|it| json!(self.put(it))).collect();
            fields.insert("output".into(), Value::Array(hs));
        }
        let mut rec = Map::new();
        rec.insert("n".into(), json!(n));
        rec.insert("kind".into(), json!("response"));
        rec.insert("ts".into(), json!(pyjson::round(now(), 3)));
        rec.insert("ok".into(), json!(ok));
        rec.extend(fields);
        self.write(&Value::Object(rec));
    }

    /// Something else about request n, such as a streamed reasoning summary.
    pub fn note(&mut self, n: Option<i64>, kind: &str, fields: Map<String, Value>) {
        let mut rec = Map::new();
        rec.insert("n".into(), json!(n));
        rec.insert("kind".into(), json!(kind));
        rec.insert("ts".into(), json!(pyjson::round(now(), 3)));
        rec.extend(fields);
        self.write(&Value::Object(rec));
    }

    /// A context edit: the items before it (without this turn's tail) and after it.
    pub fn edit(&mut self, turn: i64, when: &str, old: &[Value], new: &[Value]) {
        let before: Vec<String> = old.iter().map(|it| self.put(it)).collect();
        let after: Vec<String> = new.iter().map(|it| self.put(it)).collect();
        let (in_before, in_after): (HashSet<&String>, HashSet<&String>) =
            (before.iter().collect(), after.iter().collect());
        let removed: Vec<&String> = before.iter().filter(|h| !in_after.contains(h)).collect();
        let added: Vec<&String> = after.iter().filter(|h| !in_before.contains(h)).collect();
        self.write(&json!({
            "kind": "edit", "ts": pyjson::round(now(), 3), "turn": turn, "when": when,
            "removed": removed, "added": added, "after": after,
        }));
    }

    fn write(&self, rec: &Value) {
        let _ = append_line(&self.requests, &pyjson::compact(rec));
    }
}

pub struct Request {
    pub n: i64,
    pub turn: i64,
    pub items: i64,
    pub added: usize,
    frame: String,
    key: String,
    list: Vec<String>,
    cache_points: Vec<usize>,
    sha: String,
}

/// Rebuilds what a run's model calls sent and received, and what its context edits did.
pub struct Reader {
    blobs: HashMap<String, Value>,
    /// In the order the trace file records them.
    pub requests: Vec<Request>,
    pub responses: HashMap<i64, Vec<Value>>,
    pub edits: Vec<Value>,
}

impl Reader {
    pub fn open(dir: &Path) -> Reader {
        let blobs = lines(&dir.join("blobs.jsonl"))
            .into_iter()
            .filter_map(|rec| Some((rec["h"].as_str()?.to_string(), rec["v"].clone())))
            .collect();
        let mut reader = Reader {
            blobs,
            requests: vec![],
            responses: HashMap::new(),
            edits: vec![],
        };
        let mut last: Vec<String> = vec![];
        for rec in lines(&dir.join("requests.jsonl")) {
            match rec["kind"].as_str() {
                Some("request") => {
                    let strings = |v: &Value| {
                        v.as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|h| h.as_str().map(str::to_string))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    };
                    let keep =
                        (crate::config::int_of(&rec["keep"]).max(0) as usize).min(last.len());
                    last.truncate(keep);
                    let add = strings(&rec["add"]);
                    last.extend(add.iter().cloned());
                    let request = Request {
                        n: crate::config::int_of(&rec["n"]),
                        turn: crate::config::int_of(&rec["turn"]),
                        items: crate::config::int_of(&rec["items"]),
                        added: add.len(),
                        frame: rec["frame"].as_str().unwrap_or("").to_string(),
                        key: rec["key"].as_str().unwrap_or("").to_string(),
                        list: last.clone(),
                        cache_points: rec["cache_points"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .map(|i| crate::config::int_of(i) as usize)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        sha: rec["sha"].as_str().unwrap_or("").to_string(),
                    };
                    match reader.requests.iter().position(|r| r.n == request.n) {
                        Some(at) => reader.requests[at] = request,
                        None => reader.requests.push(request),
                    }
                }
                Some("edit") => reader.edits.push(rec),
                Some("response") => reader
                    .responses
                    .entry(crate::config::int_of(&rec["n"]))
                    .or_default()
                    .push(rec),
                _ => {}
            }
        }
        reader
    }

    pub fn request(&self, n: i64) -> Option<&Request> {
        self.requests.iter().find(|r| r.n == n)
    }

    /// Request `n` exactly as it was sent.
    pub fn body(&self, n: i64) -> Result<Value, String> {
        let rec = self.request(n).ok_or_else(|| format!("no request {n}"))?;
        let blob = |h: &str| {
            self.blobs
                .get(h)
                .cloned()
                .ok_or_else(|| format!("request {n} needs blob {h}, which the trace does not hold"))
        };
        let mut frame: Map<String, Value> = blob(&rec.frame)?
            .as_object()
            .cloned()
            .ok_or("a request frame is not an object")?;
        let items = rec
            .list
            .iter()
            .map(|h| blob(h))
            .collect::<Result<Vec<_>, _>>()?;
        frame.insert(
            rec.key.clone(),
            Value::Array(mark_cache_points(&items, &rec.cache_points)),
        );
        Ok(Value::Object(frame))
    }

    pub fn check(&self, n: i64) -> bool {
        match (self.body(n), self.request(n)) {
            (Ok(body), Some(rec)) => sha256_hex(pyjson::default(&body).as_bytes()) == rec.sha,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("handfree-trace-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn requests_rebuild_exactly_and_share_their_items() {
        let dir = scratch("rebuild");
        let mut t = Trace::open(&dir);
        let a = json!({"model": "m", "input": [{"role": "user", "content": "é"}], "stream": true});
        let mut b = a.clone();
        b["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": "ok"}));
        assert_eq!(t.request(&a, "input", 1, None), 1);
        assert_eq!(t.request(&b, "input", 2, None), 2);
        let reopened = Trace::open(&dir);
        assert_eq!(reopened.n, 2);
        let r = Reader::open(&dir);
        assert_eq!(r.body(2).unwrap(), b);
        assert!(r.check(1) && r.check(2));
        assert_eq!(
            (r.requests[0].added, r.requests[1].added),
            (1, 1),
            "the second request shares the first item"
        );
    }

    #[test]
    fn trace_dir_sits_beside_the_session() {
        assert_eq!(
            trace_dir(Path::new("/h/sessions/abc")),
            PathBuf::from("/h/trace/abc")
        );
        assert_eq!(
            trace_dir(Path::new("/x/run")),
            PathBuf::from("/x/.run.trace")
        );
    }
}
