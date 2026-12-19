//! Shared helpers for the integration tests: scratch homes, running `handfree`, and a fake OpenAI auth server.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(label: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "handfree-test-{label}-{}-{}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    pub fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    pub fn work(&self) -> PathBuf {
        let dir = self.0.join("work");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn handfree_command(scratch: &Scratch, args: &[&str], envs: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_handfree"));
    command
        .args(args)
        .current_dir(scratch.work())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("FREEHAND_HOME", scratch.home())
        .env("HOME", scratch.0.join("empty-home"))
        .env("TZ", "UTC");
    for (k, v) in envs {
        command.env(k, v);
    }
    command
}

pub fn handfree(scratch: &Scratch, args: &[&str], envs: &[(&str, &str)], stdin: &str) -> Output {
    let mut child = handfree_command(scratch, args, envs)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

// ---- a minimal HTTP server -------------------------------------------------------------------------------------- //
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl Request {
    pub fn form(&self) -> HashMap<String, String> {
        self.body
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(k), decode(v))
            })
            .collect()
    }
}

pub fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub type Handler = dyn Fn(&Request) -> (u16, Value) + Send + Sync;

pub struct Server {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.insert(k.to_lowercase(), v.trim().to_string());
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

impl Server {
    pub fn start(handler: Arc<Handler>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let requests = Arc::new(Mutex::new(vec![]));
        let log = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (handler, log) = (handler.clone(), log.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let Some(request) = read_request(&mut stream) else {
                        return;
                    };
                    let (status, body) = handler(&request);
                    log.lock().unwrap().push(request);
                    let body = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                });
            }
        });
        Server { url, requests }
    }

    pub fn seen(&self) -> Vec<(String, String, String)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.method.clone(), r.path.clone(), r.body.clone()))
            .collect()
    }
}

// ---- fake OpenAI auth ------------------------------------------------------------------------------------------- //
pub struct FakeAuth {
    pub server: Server,
    pub nonce: Arc<Mutex<String>>,
    pub scope: Arc<Mutex<String>>,
    pub refresh_error: Arc<Mutex<Option<String>>>,
    pub issued: Arc<Mutex<u32>>,
    pub revoke_entered: Arc<std::sync::atomic::AtomicBool>,
    pub revoke_release: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

pub fn fake_jwt(claims: &Value) -> String {
    let b64 = |v: &str| {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in v.as_bytes().chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out
    };
    format!(
        "{}.{}.sig",
        b64(r#"{"alg": "none"}"#),
        b64(&claims.to_string())
    )
}

impl FakeAuth {
    pub fn start() -> FakeAuth {
        let nonce = Arc::new(Mutex::new(String::new()));
        let scope = Arc::new(Mutex::new(
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
                .to_string(),
        ));
        let refresh_error = Arc::new(Mutex::new(None::<String>));
        let issued = Arc::new(Mutex::new(0u32));
        let revoke_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revoke_release = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let base: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let (n, s, r, i, b, re, rr) = (
            nonce.clone(),
            scope.clone(),
            refresh_error.clone(),
            issued.clone(),
            base.clone(),
            revoke_entered.clone(),
            revoke_release.clone(),
        );
        let handler: Arc<Handler> = Arc::new(move |req: &Request| {
            let base = b.lock().unwrap().clone();
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/.well-known/openid-configuration") => (
                    200,
                    json!({"revocation_endpoint": format!("{base}/oauth/revoke")}),
                ),
                ("GET", "/v1/models") => (
                    200,
                    json!({"models": [
                        {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1 Sol", "visibility": "list", "context_window": 500000},
                        {"slug": "internal-x", "display_name": "X", "visibility": "hide"}]}),
                ),
                ("POST", "/oauth/revoke") => {
                    re.store(true, std::sync::atomic::Ordering::SeqCst);
                    let (lock, cond) = &*rr;
                    let mut go = lock.lock().unwrap();
                    while !*go {
                        go = cond.wait(go).unwrap();
                    }
                    (200, json!({}))
                }
                ("POST", "/api/accounts/oauth/token") => {
                    let form = req.form();
                    if form.get("grant_type").map(String::as_str) == Some("refresh_token")
                        && let Some(error) = r.lock().unwrap().clone()
                    {
                        return (400, json!({"error": error}));
                    }
                    let mut count = i.lock().unwrap();
                    *count += 1;
                    let id_token = fake_jwt(&json!({
                        "iss": base, "aud": "oaiapp_test", "sub": "user-1", "email": "dev@example.com",
                        "nonce": n.lock().unwrap().clone(), "exp": crate_now() + 3600.0
                    }));
                    (
                        200,
                        json!({
                            "access_token": format!("access-{count}"), "refresh_token": format!("refresh-{count}"), "id_token": id_token,
                            "token_type": "Bearer", "expires_in": 3600, "scope": s.lock().unwrap().clone()
                        }),
                    )
                }
                _ => (404, json!({"error": "not found"})),
            }
        });
        let server = Server::start(handler);
        *base.lock().unwrap() = server.url.clone();
        FakeAuth {
            server,
            nonce,
            scope,
            refresh_error,
            issued,
            revoke_entered,
            revoke_release,
        }
    }

    pub fn forms(&self) -> Vec<HashMap<String, String>> {
        self.server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/api/accounts/oauth/token")
            .map(Request::form)
            .collect()
    }

    pub fn revoked(&self) -> Vec<HashMap<String, String>> {
        self.server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/oauth/revoke")
            .map(Request::form)
            .collect()
    }
}

fn crate_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// What the person's browser does: reads the authorize URL `handfree login` printed and lands on the redirect URI.
pub struct Browser {
    pub client_id: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub forge_first: bool,
}

impl Default for Browser {
    fn default() -> Self {
        Browser {
            client_id: Some("oaiapp_test".into()),
            state: None,
            error: None,
            forge_first: false,
        }
    }
}

pub struct LoginRun {
    pub output: Output,
    pub authorize: HashMap<String, String>,
    pub callback_statuses: Vec<u16>,
}

pub fn browser_login(
    scratch: &Scratch,
    auth: &FakeAuth,
    extra: &[&str],
    browser: &Browser,
) -> LoginRun {
    let mut args = vec!["login", "--no-browser", "--port", "0"];
    args.extend_from_slice(extra);
    let mut child = handfree_command(scratch, &args, &[("FREEHAND_AUTH_BASE", &auth.server.url)])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut seen = String::new();
    let url = loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).unwrap() == 0 {
            // The child closed stdout without printing the link. What it said on stderr and how it ended is the
            // only way to tell a crash from a refusal, so both are read here: stderr on its own thread, so a child
            // that keeps it open cannot hang the test.
            let mut err_pipe = child.stderr.take();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut text = String::new();
                if let Some(mut err) = err_pipe.take() {
                    let _ = err.read_to_string(&mut text);
                }
                let _ = sender.send(text);
            });
            let stderr = receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|_| "<the child kept stderr open for 5s>".to_string());
            let code = child
                .try_wait()
                .ok()
                .flatten()
                .and_then(|status| status.code());
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "handfree login ended before printing the sign-in link (exit {code:?})\n--- stdout ---\n{seen}\n--- stderr ---\n{stderr}"
            );
        }
        seen.push_str(&line);
        if line.starts_with("http") {
            break line.trim().to_string();
        }
    };
    let query = url.split_once('?').unwrap().1;
    let authorize: HashMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect();
    *auth.nonce.lock().unwrap() = authorize["nonce"].clone();
    let redirect = authorize["redirect_uri"].clone();
    let mut statuses = vec![];
    let mut land = |params: Vec<(&str, String)>| {
        let query: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{k}={}", v.replace(' ', "+")))
            .collect();
        let status = match ureq::get(&format!("{redirect}?{}", query.join("&"))).call() {
            Ok(r) => r.status().as_u16(),
            Err(ureq::Error::StatusCode(code)) => code,
            Err(e) => panic!("callback failed: {e}"),
        };
        statuses.push(status);
    };
    if browser.forge_first {
        land(vec![("code", "evil".into()), ("state", "forged".into())]);
    }
    let mut params = vec![(
        "state",
        browser
            .state
            .clone()
            .unwrap_or_else(|| authorize["state"].clone()),
    )];
    match &browser.error {
        Some(e) => params.push(("error", e.clone())),
        None => params.push(("code", "code-1".into())),
    }
    params.push((
        "scope",
        "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke".into(),
    ));
    if let Some(id) = &browser.client_id {
        params.push(("client_id", id.clone()));
    }
    land(params);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let code = child.wait().unwrap().code().unwrap_or(-1);
    LoginRun {
        output: Output {
            code,
            stdout: seen + &rest,
            stderr,
        },
        authorize,
        callback_statuses: statuses,
    }
}

pub fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}
