//! Questions belong to the interactive host. A late answer is a user message, not a second tool result.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex};

const MAX_TEXT_CHARS: usize = 500;

pub type Changed = Arc<dyn Fn() + Send + Sync>;
pub type SendText = Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>;

fn printable(text: &Value) -> bool {
    text.as_str().is_some_and(|s| {
        !s.trim().is_empty()
            && s.chars().count() <= MAX_TEXT_CHARS
            && !s.chars().any(|c| c.is_control())
    })
}

/// The tool declaration the model sees, appended to `bash` only for interactive hosts.
pub fn spec() -> Value {
    json!({
        "type": "function",
        "name": "request_user_input",
        "strict": false,
        "description": "Ask the user only when missing information, preferences, or genuine ambiguity cannot be resolved by exploration and would materially affect the outcome. Prefer reasonable assumptions over routine confirmation. Send one to three short, self-contained questions together; each accepts one option or free text. Set wait=true to wait for the reply now, or leave wait=false (default) to get a request_id and keep working on independent steps while replies arrive as user messages. If you later need an answer from a pending request, pass only request_id and wait=true instead of asking again. Unanswered requests without a draft expire when you finish the turn. While questions are pending, use append=true only for new, independent questions.",
        "parameters": {
            "type": "object",
            "properties": {
                "wait": {"type": "boolean", "description": "Wait for the answers instead of continuing. Default false."},
                "request_id": {
                    "type": "string",
                    "description": "Pending request ID from an earlier wait=false call. Pass with wait=true and omit questions and append."
                },
                "append": {"type": "boolean", "description": "Ask a separate group without replacing pending questions."},
                "questions": {
                    "type": "array", "minItems": 1, "maxItems": 3,
                    "description": "Present independent questions together in display order. Do not combine separate facts or decisions to ask fewer questions.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {
                                "type": "string",
                                "description": "One clear, concise question about a single fact or decision. Include the context needed to answer it."
                            },
                            "options": {
                                "type": "array", "items": {"type": "string"}, "maxItems": 6,
                                "description": "Suggested single-select answers. Each must directly answer the question. Keep choices concise, meaningful, and mutually exclusive. Do not combine independent decisions or add assumptions. Offer common answers when useful; omit options when free text alone is more appropriate. Do not include Other or a free-text placeholder. The UI provides free-text input automatically."
                            }
                        },
                        "required": ["title"], "additionalProperties": false
                    }
                }
            },
            "additionalProperties": false
        }
    })
}

#[derive(Clone, Debug)]
pub struct QuestionItem {
    pub title: String,
    pub options: Vec<String>,
}

#[derive(Clone, Debug)]
struct Request {
    id: String,
    wait: bool,
    questions: Vec<QuestionItem>,
}

impl Request {
    fn to_value(&self) -> Value {
        let questions: Vec<Value> = self
            .questions
            .iter()
            .map(|q| {
                let mut item = json!({"title": q.title});
                if !q.options.is_empty() {
                    item["options"] = json!(q.options);
                }
                item
            })
            .collect();
        json!({"request_id": self.id, "wait": self.wait, "questions": questions})
    }
}

#[derive(Default)]
struct State {
    pending: BTreeMap<String, Request>,
    waiting: Option<Value>,
    ready: bool,
    replied: HashMap<String, Request>,
}

#[derive(Clone, Debug)]
pub enum Call {
    New {
        wait: bool,
        questions: Vec<QuestionItem>,
    },
    Resume {
        request_id: String,
    },
}

pub fn validate(args: &Value) -> Result<Call, String> {
    let Some(map) = args.as_object() else {
        return Err("arguments must be a JSON object".into());
    };
    if let Some(key) = map.get("request_id") {
        if map.len() != 2
            || !map.contains_key("wait")
            || map.get("wait") != Some(&Value::Bool(true))
            || !printable(key)
        {
            return Err(
                "to wait for an existing request, provide only request_id and wait=true".into(),
            );
        }
        return Ok(Call::Resume {
            request_id: key.as_str().unwrap_or_default().to_string(),
        });
    }
    if map
        .keys()
        .any(|k| !matches!(k.as_str(), "questions" | "wait" | "append"))
    {
        return Err("expected questions and an optional boolean wait".into());
    }
    let wait = match map.get("wait") {
        None => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("expected questions and an optional boolean wait".into()),
    };
    match map.get("append") {
        None | Some(Value::Bool(_)) => {}
        _ => return Err("append must be a boolean".into()),
    }
    let Some(list) = map.get("questions").and_then(Value::as_array) else {
        return Err("provide one to three questions".into());
    };
    if !(1..=3).contains(&list.len()) {
        return Err("provide one to three questions".into());
    }
    let mut questions = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            return Err("each question needs a title and optional options".into());
        };
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "title" | "options"))
        {
            return Err("each question needs a title and optional options".into());
        }
        let Some(title) = obj
            .get("title")
            .filter(|t| printable(t))
            .and_then(Value::as_str)
        else {
            return Err(
                "use non-empty, single-line questions and options up to 500 characters each".into(),
            );
        };
        let mut options = Vec::new();
        if let Some(values) = obj.get("options").filter(|v| !v.is_null()) {
            let Some(values) = values.as_array() else {
                return Err("provide at most six options per question".into());
            };
            if values.len() > 6 {
                return Err("provide at most six options per question".into());
            }
            for v in values {
                if !printable(v) {
                    return Err("use non-empty, single-line questions and options up to 500 characters each".into());
                }
                options.push(v.as_str().unwrap_or_default().to_string());
            }
        }
        questions.push(QuestionItem {
            title: title.to_string(),
            options,
        });
    }
    Ok(Call::New { wait, questions })
}

pub struct Questions {
    state: Mutex<State>,
    cv: Condvar,
    changed: Option<Changed>,
    send: Option<SendText>,
}

impl Questions {
    pub fn new(changed: Option<Changed>, send: Option<SendText>) -> Arc<Questions> {
        Arc::new(Questions {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            changed,
            send,
        })
    }

    fn changed(&self) {
        if let Some(cb) = &self.changed {
            cb();
        }
    }

    pub fn snapshot(&self) -> Vec<Value> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<&Request> = state.pending.values().collect();
        list.sort_by_key(|r| !r.wait);
        list.into_iter().map(Request::to_value).collect()
    }

    fn already_pending_in(state: &State, args: &Value) -> Option<String> {
        if state.pending.is_empty() {
            return None;
        }
        let titles: Vec<String> = state
            .pending
            .values()
            .flat_map(|r| r.questions.iter().map(|q| q.title.clone()))
            .collect();
        let append = args.get("append") == Some(&Value::Bool(true));
        let new_titles: Vec<String> = args["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| q["title"].as_str().map(str::to_string))
            .collect();
        if append
            && new_titles
                .iter()
                .all(|title| !titles.iter().any(|t| t == title))
        {
            return None;
        }
        let pending: Vec<Value> = state
            .pending
            .values()
            .map(|r| {
                json!({
                    "request_id": r.id,
                    "questions": r.questions.iter().map(|q| q.title.clone()).collect::<Vec<_>>(),
                })
            })
            .collect();
        Some(json!({
            "status": "already_pending", "pending": pending,
            "message": "Nothing added. Wait with request_id and wait=true, or use append=true with only new questions and distinct titles."
        }).to_string())
    }

    /// Ask the person (or queue the request). `cancelled` is polled while waiting for an answer.
    pub fn ask(&self, args: &Value, cancelled: &dyn Fn() -> bool) -> Result<String, String> {
        let call = validate(args)?;
        if cancelled() {
            return Err("cancelled".into());
        }
        let wait;
        let key;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match call {
                Call::Resume { request_id } => {
                    let Some(req) = state.pending.get_mut(&request_id) else {
                        return Ok(json!({"status": "not_pending", "request_id": request_id,
                            "message": "Check for a reply with this ID. Do not infer an answer."})
                        .to_string());
                    };
                    req.wait = true;
                    wait = true;
                    key = request_id;
                }
                Call::New { wait: w, questions } => {
                    if let Some(existing) = Self::already_pending_in(&state, args) {
                        return Ok(existing);
                    }
                    key = crate::home::uuid4_hex()
                        .chars()
                        .take(12)
                        .collect::<String>();
                    wait = w;
                    state.pending.insert(
                        key.clone(),
                        Request {
                            id: key.clone(),
                            wait,
                            questions,
                        },
                    );
                }
            }
            if wait {
                state.waiting = None;
                state.ready = false;
            }
            drop(state);
            self.changed();
        }
        if !wait {
            return Ok(json!({"status": "pending", "request_id": key}).to_string());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.ready {
            let (guard, _) = self
                .cv
                .wait_timeout(state, std::time::Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if cancelled() {
                return Err("cancelled".into());
            }
        }
        if cancelled() {
            return Err("cancelled".into());
        }
        let result = state
            .waiting
            .take()
            .unwrap_or_else(|| json!({"status": "skipped", "request_id": key}));
        Ok(result.to_string())
    }

    /// Answer one pending request: `answers` None skips it; otherwise one non-empty answer per question.
    pub fn answer(&self, key: &str, answers: Option<Vec<String>>) -> Result<Value, String> {
        let result = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(request) = state.pending.get(key).cloned() else {
                return Err("This question is no longer pending.".into());
            };
            let mut result = Map::new();
            result.insert(
                "status".into(),
                json!(if answers.is_none() {
                    "skipped"
                } else {
                    "answered"
                }),
            );
            result.insert("request_id".into(), json!(key));
            if let Some(answers) = &answers {
                if answers.len() != request.questions.len()
                    || answers.iter().any(|a| a.trim().is_empty())
                {
                    return Err("Answer each question before submitting.".into());
                }
                let list: Vec<Value> = request
                    .questions
                    .iter()
                    .zip(answers)
                    .map(|(q, a)| json!({"question": q.title, "answer": a.trim()}))
                    .collect();
                result.insert("answers".into(), Value::Array(list));
            }
            Value::Object(result)
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(req) = state.pending.get(key).cloned() else {
            return Err("This question is no longer pending.".into());
        };
        if req.wait {
            state.pending.remove(key);
            state.waiting = Some(result.clone());
            state.ready = true;
            self.cv.notify_all();
        } else {
            let mut lines = vec![format!("Reply to {key}:")];
            if answers.is_none() {
                lines.push("Skipped.".into());
            }
            for item in result["answers"].as_array().into_iter().flatten() {
                lines.push(item["question"].as_str().unwrap_or_default().to_string());
                lines.push(item["answer"].as_str().unwrap_or_default().to_string());
            }
            if let Some(send) = &self.send {
                send(lines.join("\n"))?;
            }
            state.pending.remove(key);
            state.replied.insert(key.to_string(), req);
        }
        drop(state);
        self.changed();
        Ok(result)
    }

    /// A reply taken back before the model read it is not a message to edit: its questions are open again.
    #[allow(dead_code)]
    pub fn reopen(&self, text: &str) -> bool {
        let head = text.split('\n').next().unwrap_or_default();
        let key = head
            .strip_prefix("Reply to ")
            .and_then(|s| s.strip_suffix(':'))
            .unwrap_or_default();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(request) = state.replied.remove(key) else {
            return false;
        };
        state.pending.insert(request.id.clone(), request);
        drop(state);
        self.changed();
        true
    }

    /// At the end of a turn: unanswered asynchronous requests expire.
    pub fn finish_turn(&self, success: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = state.pending.len();
        if success {
            state.pending.retain(|_, r| r.wait);
        } else {
            state.pending.clear();
        }
        let changed = state.pending.len() != before;
        drop(state);
        if changed {
            self.changed();
        }
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let had = !state.pending.is_empty();
        state.pending.clear();
        state.replied.clear();
        state.waiting = None;
        state.ready = false;
        drop(state);
        if had {
            self.changed();
        }
    }
}

/// How a tool result reads in a receipt: (label, detail).
pub fn receipt(result: &str) -> (String, String) {
    let Ok(data) = serde_json::from_str::<Value>(result) else {
        return (String::new(), result.to_string());
    };
    match data["status"].as_str().unwrap_or_default() {
        "pending" => ("Asked".into(), "Sent to the conversation".into()),
        "already_pending" => ("Pending".into(), "Questions already pending".into()),
        "not_pending" => (
            "Not pending".into(),
            "No longer waiting for this request".into(),
        ),
        "skipped" => ("Skipped".into(), "Skipped".into()),
        _ => {
            let answers: Vec<String> = data["answers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| {
                    format!(
                        "{} → {}",
                        a["question"].as_str().unwrap_or_default(),
                        a["answer"].as_str().unwrap_or_default()
                    )
                })
                .collect();
            ("Answered".into(), answers.join("\n"))
        }
    }
}

pub fn pending_id(result: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(result) else {
        return String::new();
    };
    if data["status"] == "pending" {
        data["request_id"].as_str().unwrap_or_default().to_string()
    } else {
        String::new()
    }
}

pub fn answered(result: &str) -> Vec<(String, String)> {
    let Ok(data) = serde_json::from_str::<Value>(result) else {
        return Vec::new();
    };
    data["answers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            (
                a["question"].as_str().unwrap_or_default().to_string(),
                a["answer"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_accepts_one_to_three_questions_and_rejects_bad_shapes() {
        let ok = json!({"wait": true, "questions": [
            {"title": "Which folder?", "options": ["src", "tests"]},
            {"title": "A note?"}
        ]});
        let call = validate(&ok).expect("valid");
        match call {
            Call::New { wait, questions } => {
                assert!(wait);
                assert_eq!(questions.len(), 2);
                assert_eq!(questions[0].options, ["src", "tests"]);
            }
            _ => panic!("expected new"),
        }
        assert!(validate(&json!({"questions": []})).is_err());
        assert!(
            validate(&json!({"request_id": "x"})).is_err(),
            "wait=true required"
        );
        assert!(
            validate(&json!({"request_id": "x", "wait": true, "questions": [{"title": "a"}]}))
                .is_err()
        );
        assert!(validate(&json!({"questions": [{"title": "a\nb"}]})).is_err());
    }

    #[test]
    fn waiting_question_returns_the_persons_answer() {
        let questions = Questions::new(None, None);
        let asker = Arc::clone(&questions);
        let handle = std::thread::spawn(move || {
            let args =
                json!({"wait": true, "questions": [{"title": "Which?", "options": ["a", "b"]}]});
            asker.ask(&args, &|| false).expect("asked")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let request = loop {
            if let Some(first) = questions.snapshot().into_iter().next() {
                break first;
            }
            assert!(std::time::Instant::now() < deadline, "request appears");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let key = request["request_id"].as_str().expect("id").to_string();
        questions
            .answer(&key, Some(vec!["b".into()]))
            .expect("answered");
        let text = handle.join().expect("thread");
        let result: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(result["status"], "answered");
        assert_eq!(result["answers"][0]["question"], "Which?");
        assert_eq!(result["answers"][0]["answer"], "b");
        assert_eq!(receipt(&text).0, "Answered");
    }

    #[test]
    fn a_question_sent_without_waiting_replies_as_a_user_message() {
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sent);
        let questions = Questions::new(
            None,
            Some(Arc::new(move |text| {
                sink.lock().unwrap_or_else(|e| e.into_inner()).push(text);
                Ok(())
            })),
        );
        let args = json!({"questions": [{"title": "Colour?"}]});
        let text = questions.ask(&args, &|| false).expect("asked");
        let result: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(result["status"], "pending");
        let key = result["request_id"].as_str().expect("id").to_string();
        assert_eq!(pending_id(&text), key);
        questions
            .answer(&key, Some(vec!["teal".into()]))
            .expect("answered");
        assert_eq!(
            sent.lock().unwrap()[0],
            format!("Reply to {key}:\nColour?\nteal")
        );
        assert!(questions.reopen(&format!("Reply to {key}:")));
        assert_eq!(questions.snapshot().len(), 1);
        questions.finish_turn(true);
        assert!(
            questions.snapshot().is_empty(),
            "unanswered async request expires"
        );
    }
}
