//! `handfree mcp` and `handfree skills` as a user runs them, against fake servers over both transports.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

const FAKE_STDIO_SERVER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_mcp.py");

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let dir = std::env::temp_dir().join(format!("handfree-cli-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Home(dir)
    }

    fn handfree(&self, args: &[&str]) -> Output {
        self.handfree_in(&self.0, args, "")
    }

    fn handfree_in(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_handfree"))
            .args(args)
            .current_dir(cwd)
            .env("FREEHAND_HOME", self.0.join("home"))
            .env("MY_SECRET", "secret-1")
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
        child.wait_with_output().unwrap()
    }

    fn config(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.0.join("home/config.json")).unwrap())
            .unwrap()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

/// Whether a process is still running (signal 0 on Unix, a process query on Windows).
fn process_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid, 0) == 0 }
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
    }
}

/// The named pipe the daemon for `name` listens on (Windows): the one `handfree` reports through its own state.
#[cfg(windows)]
fn pipe_name(home: &Home, name: &str) -> String {
    let listed = home.handfree(&["mcp", "call", name, "pid"]);
    assert_eq!(code(&listed), 0, "{}", err(&listed));
    // The pipe name carries the user's SID, the spec hash and the server's short name; find it by listing the
    // machine's pipes and matching the short name.
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "[System.IO.Directory]::GetFiles('\\\\.\\pipe\\')",
        ])
        .output()
        .expect("list pipes");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .map(str::trim)
        .find(|l| l.contains("handfree-mcp-") && l.ends_with(name))
        .unwrap_or_else(|| panic!("no handfree pipe for {name} in:\n{text}"))
        .to_string()
}

/// One request and one reply over a named pipe (Windows).
#[cfg(windows)]
fn pipe_call(pipe: &str, request: &[u8]) -> String {
    use std::fs::OpenOptions;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe)
        .expect("connect to the pipe");
    file.write_all(request).unwrap();
    // The daemon answers and closes its end at once. On Windows that is not an end of stream but an error on
    // the read that follows the reply (ERROR_BROKEN_PIPE, or ERROR_PIPE_NOT_CONNECTED when the peer has already
    // gone), so what was read before it is the reply.
    let mut reply = String::new();
    let mut chunk = [0u8; 4096];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => reply.push_str(&String::from_utf8_lossy(&chunk[..n])),
            Err(e) => match e.raw_os_error() {
                Some(109) | Some(233) => break,
                _ => panic!("reading the daemon's answer failed: {e}"),
            },
        }
    }
    reply
}

fn add_stdio_server(home: &Home, extra: &[&str]) {
    let mut args = vec!["mcp", "add", "files", "--env", "FAKE_TOKEN=${MY_SECRET}"];
    args.extend(extra);
    args.extend(["--", "python3", FAKE_STDIO_SERVER]);
    let added = home.handfree(&args);
    assert_eq!(code(&added), 0, "{}", err(&added));
}

#[test]
fn a_server_is_added_listed_and_removed_in_config_json() {
    let home = Home::new("config");
    add_stdio_server(&home, &[]);
    assert_eq!(
        home.config()["mcp_servers"]["files"],
        json!({"command": "python3", "args": [FAKE_STDIO_SERVER], "env": {"FAKE_TOKEN": "${MY_SECRET}"}})
    );
    let text = std::fs::read_to_string(home.0.join("home/config.json")).unwrap();
    assert!(
        text.starts_with("{\n \"mcp_servers\": {\n  \"files\": {\n"),
        "indent of one space, as FreeHand writes: {text}"
    );
    assert!(text.ends_with("}\n"));
    assert_eq!(
        out(&home.handfree(&["mcp"])),
        format!("files  python3 {FAKE_STDIO_SERVER}\n")
    );
    assert_eq!(
        code(&home.handfree(&["mcp", "add", "both", "--url", "http://x", "--", "cmd"])),
        2
    );
    assert_eq!(
        code(&home.handfree(&["mcp", "add", "bad name", "--url", "http://x"])),
        2
    );
    assert_eq!(
        code(&home.handfree(&["mcp", "add", "x", "--env", "NOEQUALS", "--", "cmd"])),
        2
    );
    assert_eq!(code(&home.handfree(&["mcp", "remove", "files"])), 0);
    assert_eq!(home.config()["mcp_servers"], json!({}));
    assert_eq!(code(&home.handfree(&["mcp", "remove", "files"])), 1);
    let tools = home.handfree(&["mcp", "tools", "files"]);
    assert_eq!(code(&tools), 2);
    assert!(err(&tools).contains("No MCP server is called 'files'"));
}

#[test]
fn adding_a_server_keeps_the_other_settings_and_their_order() {
    let home = Home::new("order");
    std::fs::create_dir_all(home.0.join("home")).unwrap();
    std::fs::write(
        home.0.join("home/config.json"),
        "{\"zeta\": 1, \"model\": \"m\", \"alpha\": [1]}",
    )
    .unwrap();
    assert_eq!(
        code(&home.handfree(&["mcp", "add", "d", "--url", "http://x/mcp"])),
        0
    );
    let text = std::fs::read_to_string(home.0.join("home/config.json")).unwrap();
    assert!(text.find("zeta").unwrap() < text.find("model").unwrap());
    assert!(text.find("model").unwrap() < text.find("alpha").unwrap());
    assert!(text.contains("\"mcp_servers\""));
    std::fs::write(home.0.join("home/config.json"), "[1]").unwrap();
    assert_eq!(code(&home.handfree(&["mcp"])), 2);
}

#[test]
fn tools_are_listed_and_called_over_standard_input_and_output() {
    let home = Home::new("stdio");
    add_stdio_server(&home, &[]);
    let listed = home.handfree(&["mcp", "tools", "files"]);
    assert_eq!(out(&listed), "echo  Say it back.\nfail  Always fails.\n");
    let one = out(&home.handfree(&["mcp", "tools", "files", "echo"]));
    assert!(
        one.contains("Second line.") && one.contains("\"required\": [\n  \"text\"\n ]"),
        "{one}"
    );
    let missing = home.handfree(&["mcp", "tools", "files", "nope"]);
    assert_eq!(code(&missing), 1);
    assert!(err(&missing).contains("it has: echo, fail"));
    let json_listing = out(&home.handfree(&["mcp", "tools", "files", "--json"]));
    assert_eq!(
        serde_json::from_str::<Value>(&json_listing)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let called = home.handfree(&["mcp", "call", "files", "echo", "{\"text\": \"hi\"}"]);
    assert_eq!(
        (code(&called), out(&called)),
        (0, "hi | roots: -32601 | token: secret-1\n".to_string())
    );
    let piped = home.handfree_in(
        &home.0,
        &["mcp", "call", "files", "echo", "-"],
        "{\"text\": \"from stdin\"}",
    );
    assert!(out(&piped).starts_with("from stdin |"));
    let failed = home.handfree(&["mcp", "call", "files", "fail"]);
    assert_eq!((code(&failed), out(&failed)), (1, "it broke\n".to_string()));
    let chatty = home.handfree(&["mcp", "call", "files", "chatty", "--timeout", "0.2"]);
    assert_eq!(code(&chatty), 1);
    assert!(
        err(&chatty).contains("no answer from the server in"),
        "{}",
        err(&chatty)
    );
    let unknown = home.handfree(&["mcp", "call", "files", "nope"]);
    assert_eq!(code(&unknown), 1);
    assert!(err(&unknown).contains("files: Unknown tool: nope"));
    assert_eq!(
        code(&home.handfree(&["mcp", "call", "files", "echo", "[1]"])),
        2
    );
    assert_eq!(
        code(&home.handfree(&["mcp", "call", "files", "echo", "{not json"])),
        2
    );
}

#[test]
fn a_server_that_does_not_start_or_dies_says_why() {
    let home = Home::new("dies");
    assert_eq!(
        code(&home.handfree(&["mcp", "add", "gone", "--", "/no-such-command"])),
        0
    );
    let gone = home.handfree(&["mcp", "tools", "gone"]);
    assert_eq!(code(&gone), 1);
    // What the OS answers is in the language of the system, so on Windows only FreeHand's own words are
    // compared; on Unix they are the ones the test has always expected.
    #[cfg(unix)]
    let why = "gone: could not start `/no-such-command` (No such file or directory)";
    #[cfg(windows)]
    let why = "gone: could not start `/no-such-command` (";
    assert!(err(&gone).contains(why), "{}", err(&gone));
    let script = home.0.join("dies.py");
    std::fs::write(
        &script,
        "import sys\nprint('missing API key', file=sys.stderr)\nsys.exit(3)\n",
    )
    .unwrap();
    assert_eq!(
        code(&home.handfree(&[
            "mcp",
            "add",
            "dies",
            "--",
            "python3",
            script.to_str().unwrap()
        ])),
        0
    );
    let dies = home.handfree(&["mcp", "tools", "dies"]);
    assert_eq!(code(&dies), 1);
    let message = err(&dies);
    assert!(
        message.contains("dies: the server stopped (exit status 3)")
            && message.contains("missing API key"),
        "{message}"
    );
}

struct FakeHttpServer {
    url: String,
    seen: Arc<Mutex<Vec<Value>>>,
}

fn respond(stream: &mut std::net::TcpStream, status: &str, kind: &str, body: &str, extra: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn fake_http_server() -> FakeHttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/mcp",
        listener.local_addr().unwrap().port()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            let mut headers = std::collections::HashMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.trim().split_once(':') {
                    headers.insert(k.to_lowercase(), v.trim().to_string());
                }
            }
            if let Some(n) = headers.get("content-length") {
                length = n.parse().unwrap();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let m: Value = serde_json::from_slice(&body).unwrap();
            log.lock().unwrap().push(json!({
                "method": m["method"], "auth": headers.get("authorization"),
                "session": headers.get("mcp-session-id"), "version": headers.get("mcp-protocol-version")}));
            if headers.get("authorization").map(String::as_str) != Some("Bearer tok-9") {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "application/json",
                    "{\"error\": \"no\"}",
                    "",
                );
            } else if m["method"] == "initialize" {
                let reply = json!({"jsonrpc": "2.0", "id": m["id"],
                                   "result": {"protocolVersion": "2025-03-26", "capabilities": {}}});
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &reply.to_string(),
                    "Mcp-Session-Id: s-1\r\n",
                );
            } else if m.get("id").is_none() {
                respond(&mut stream, "202 Accepted", "text/plain", "", "");
            } else if m["method"] == "tools/list" {
                let reply = json!({"jsonrpc": "2.0", "id": m["id"],
                                   "result": {"tools": [{"name": "search", "description": "Search the docs."}]}});
                respond(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &reply.to_string(),
                    "",
                );
            } else {
                let events = [
                    json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}),
                    json!({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [
                        {"type": "text", "text": format!("found: {}", m["params"]["arguments"]["q"].as_str().unwrap())}]}}),
                ];
                let body: String = events
                    .iter()
                    .map(|e| format!("event: message\ndata: {e}\n\n"))
                    .collect();
                respond(&mut stream, "200 OK", "text/event-stream", &body, "");
            }
        }
    });
    FakeHttpServer { url, seen }
}

#[test]
fn tools_are_listed_and_called_over_http_with_json_and_event_stream_answers() {
    let home = Home::new("http");
    let server = fake_http_server();
    let added = home.handfree(&[
        "mcp",
        "add",
        "docs",
        "--url",
        &server.url,
        "--header",
        "Authorization=Bearer ${DOCS_TOKEN}",
    ]);
    assert_eq!(code(&added), 0);
    let denied = home.handfree(&["mcp", "tools", "docs"]);
    assert_eq!(code(&denied), 1);
    assert!(
        err(&denied).contains("docs: the server answered HTTP 401"),
        "{}",
        err(&denied)
    );

    let run_with_token = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_handfree"))
            .args(args)
            .env("FREEHAND_HOME", home.0.join("home"))
            .env("DOCS_TOKEN", "tok-9")
            .output()
            .unwrap()
    };
    let listed = run_with_token(&["mcp", "tools", "docs"]);
    assert_eq!(
        out(&listed),
        "search  Search the docs.\n",
        "{}",
        err(&listed)
    );
    let called = run_with_token(&["mcp", "call", "docs", "search", "{\"q\": \"sandbox\"}"]);
    assert_eq!(out(&called), "found: sandbox\n", "{}", err(&called));
    assert!(
        !std::fs::read_to_string(home.0.join("home/config.json"))
            .unwrap()
            .contains("tok-9")
    );
    let seen = server.seen.lock().unwrap();
    let last = seen.last().unwrap();
    assert_eq!(last["method"], "tools/call");
    assert_eq!(last["session"], "s-1");
    assert_eq!(last["version"], "2025-03-26");
}

#[test]
fn a_persistent_server_stays_up_between_calls_until_told_to_stop() {
    let home = Home::new("persistent");
    add_stdio_server(&home, &["--persistent"]);
    assert_eq!(
        out(&home.handfree(&["mcp"])),
        format!("files  python3 {FAKE_STDIO_SERVER} (persistent)\n")
    );
    let first = home.handfree(&["mcp", "call", "files", "pid"]);
    assert_eq!(code(&first), 0, "{}", err(&first));
    let second = home.handfree(&["mcp", "call", "files", "pid"]);
    assert_eq!(
        out(&first),
        out(&second),
        "both calls reach the same server process"
    );
    assert_eq!(
        out(&home.handfree(&["mcp", "tools", "files"])),
        "echo  Say it back.\nfail  Always fails.\n"
    );
    let echoed = home.handfree(&["mcp", "call", "files", "echo", "{\"text\": \"hi\"}"]);
    assert_eq!(out(&echoed), "hi | roots: -32601 | token: secret-1\n");

    // The daemon listens on a socket private to its owner: a 0600 Unix socket, or a named pipe on Windows.
    let server_pid: i32 = out(&first).trim().parse().unwrap();
    let gone = || !process_alive(server_pid);

    #[cfg(unix)]
    {
        // A socket name has a 96-byte limit, so a deep home puts the daemon in the temp directory: the address
        // is recorded beside the home, and that is what a client (and this test) reads.
        let recorded: Vec<PathBuf> = std::fs::read_dir(home.0.join("home/mcp"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "addr"))
            .collect();
        assert_eq!(recorded.len(), 1, "the daemon records one address");
        let sockets: Vec<PathBuf> = vec![PathBuf::from(
            std::fs::read_to_string(&recorded[0]).unwrap().trim(),
        )];
        assert!(
            sockets[0].exists(),
            "the recorded socket exists: {}",
            sockets[0].display()
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&sockets[0]).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let mut stream = std::os::unix::net::UnixStream::connect(&sockets[0]).unwrap();
        stream.write_all(b"{\"op\": \"stop\"}\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert_eq!(reply.trim(), "{\"ok\":true}");
        for _ in 0..100 {
            if !sockets[0].exists() && gone() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the daemon left its socket or the server process behind");
    }

    #[cfg(windows)]
    {
        // A named pipe has no file and no mode bits: the daemon answers `stop`, then the server process is gone.
        let pipe = pipe_name(&home, "files");
        assert!(
            pipe.starts_with(r"\\.\pipe\handfree-mcp-"),
            "the daemon listens on a named pipe: {pipe}"
        );
        let reply = pipe_call(&pipe, b"{\"op\": \"stop\"}\n");
        assert_eq!(reply.trim(), "{\"ok\":true}");
        for _ in 0..100 {
            if gone() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the daemon left the server process behind");
    }
}

#[test]
fn a_non_persistent_server_is_started_for_each_call() {
    let home = Home::new("fresh");
    add_stdio_server(&home, &[]);
    let first = out(&home.handfree(&["mcp", "call", "files", "pid"]));
    let second = out(&home.handfree(&["mcp", "call", "files", "pid"]));
    assert_ne!(first, second);
    assert!(!home.0.join("home/mcp").exists());
}

#[test]
fn skills_are_listed_from_the_persons_directory_and_a_trusted_project() {
    let home = Home::new("skills");
    let skill = |root: &Path, name: &str, description: &str| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nsteps"),
        )
        .unwrap();
    };
    skill(&home.0.join("home/skills"), "mine", "my own");
    let project = home.0.join("proj").canonicalize().unwrap_or_else(|_| {
        std::fs::create_dir_all(home.0.join("proj")).unwrap();
        home.0.join("proj").canonicalize().unwrap()
    });
    skill(&project.join(".agents/skills"), "theirs", "the project's");

    let untrusted = home.handfree_in(&project, &["skills"], "");
    let text = out(&untrusted);
    assert!(
        text.contains("mine  my own\n") && !text.contains("theirs"),
        "{text}"
    );
    assert!(text.contains("This folder is not trusted, so its own skills are left out."));

    let config = json!({"projects": {project.to_str().unwrap(): "trusted"}});
    std::fs::write(home.0.join("home/config.json"), config.to_string()).unwrap();
    let trusted = out(&home.handfree_in(&project, &["skills"], ""));
    assert!(
        trusted.contains("theirs  the project's\n") && !trusted.contains("not trusted"),
        "{trusted}"
    );
}

/// A configured MCP server that redirects is reported as such, and the address it names never receives the
/// configured headers.
#[test]
fn a_redirecting_mcp_server_is_reported_and_its_target_never_gets_the_credentials() {
    for status in ["301", "302", "303", "307", "308"] {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_url = format!(
            "http://127.0.0.1:{}/elsewhere",
            target.local_addr().unwrap().port()
        );
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_url = format!(
            "http://127.0.0.1:{}/mcp",
            origin.local_addr().unwrap().port()
        );
        let answer = format!("{status} Redirect");
        let redirect_to = target_url.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let head = format!(
                    "HTTP/1.1 {answer}\r\nLocation: {redirect_to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
            }
        });
        let home = Home::new("mcp-redirect");
        let added = home.handfree(&[
            "mcp",
            "add",
            "redirect",
            "--url",
            &origin_url,
            "--header",
            "Authorization=Bearer ${SECRET}",
        ]);
        assert_eq!(code(&added), 0, "{}", err(&added));
        let listed = home.handfree(&["mcp", "tools", "redirect"]);
        assert_eq!(code(&listed), 1, "{}", out(&listed));
        let message = err(&listed);
        assert!(
            message.contains(&format!("redirected (HTTP {status}) to {target_url};")),
            "{message}"
        );
        assert!(
            message.contains("Check the complete endpoint with the service provider"),
            "{message}"
        );
        assert!(
            target.accept().is_err(),
            "the redirect target never receives the request"
        );
    }
}

/// A redirect to a relative location names it as given.
#[test]
fn a_relative_mcp_redirect_is_reported_as_given() {
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_url = format!(
        "http://127.0.0.1:{}/mcp",
        origin.local_addr().unwrap().port()
    );
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = origin.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.trim().split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let head = "HTTP/1.1 302 Found\r\nLocation: /service/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
        }
    });
    let home = Home::new("mcp-redirect-relative");
    let added = home.handfree(&["mcp", "add", "relative", "--url", &origin_url]);
    assert_eq!(code(&added), 0, "{}", err(&added));
    let listed = home.handfree(&["mcp", "tools", "relative"]);
    assert_eq!(code(&listed), 1);
    let message = err(&listed);
    assert!(
        message.contains("redirected (HTTP 302) to /service/;"),
        "{message}"
    );
}
