//! One POST to a model API, with the failures sorted the way the retry logic needs them.

/// Chunks a response reader may run ahead of its consumer. With 32 KiB per chunk this bounds the queued body to
/// 128 KiB and pushes back on the socket instead of buffering a whole response in memory before anyone reads it.
const QUEUED_CHUNKS: usize = 4;

/// The largest body `read_all` will accumulate. A service answer is expected to be far smaller; this is only a
/// ceiling against a broken or hostile endpoint that streams forever.
pub const RESPONSE_MAX: u64 = 64 * 1024 * 1024;

/// The message for a 3xx answer when redirects are disabled: only the configured endpoint may see the request.
pub const REDIRECT_ERROR: &str =
    "The API returned a redirect. Configure the final API address instead.";

use super::SendError;
use crate::cancel;
use std::io::{BufReader, Read};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    Refused,
    /// Reset, aborted or closed by the other end.
    Connection,
    Dns,
    /// No route: the network is down or the host unreachable.
    Unreachable,
    Timeout,
    /// The HTTP exchange itself broke (a malformed status line or header).
    Protocol,
    /// The machine had no socket to give — no free local port, no buffer, no handle. The service was never
    /// reached, and waiting a moment is what fixes it; retrying at once just hammers the same wall.
    LocalSockets,
    Other,
}

#[derive(Debug)]
pub struct NetError {
    pub kind: NetKind,
    pub detail: String,
}

impl NetError {
    /// The network rather than the service: a lost connection can come back without anything else changing.
    pub fn connection_failure(&self) -> bool {
        matches!(
            self.kind,
            NetKind::Refused | NetKind::Connection | NetKind::Dns | NetKind::Unreachable
        )
    }

    /// What went wrong with the connection, in words.
    pub fn problem(&self) -> String {
        match self.kind {
            NetKind::Refused => {
                "the connection was refused (is the service running at that address?)".into()
            }
            NetKind::Dns => {
                "the service's address could not be found (DNS); check the network or api_base"
                    .into()
            }
            NetKind::Timeout => "the service did not answer in time".into(),
            NetKind::LocalSockets if self.detail.is_empty() => {
                "this machine has no free local socket or port (nothing reached the service)".into()
            }
            NetKind::LocalSockets => format!(
                "this machine has no free local socket or port ({}); nothing reached the service",
                self.detail
            ),
            NetKind::Connection if self.detail.is_empty() => "the connection failed".into(),
            NetKind::Connection | NetKind::Protocol => {
                format!("the connection failed ({})", self.detail)
            }
            NetKind::Unreachable | NetKind::Other => {
                format!("could not reach the service: {}", self.detail)
            }
        }
    }
}

pub struct Response {
    pub content_type: String,
    pub retry_after: Option<f64>,
    pub body: BufReader<CancelReader>,
}

/// Turns a read interrupted by Ctrl-C into an error instead of the retry `BufRead` would do.
pub struct CancelReader {
    chunks: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    /// The thread that owns the socket. Joined once the body has ended: the connection goes back to the pool when
    /// that thread drops the reader, and until it does the next call has to open a new one.
    reader: Option<std::thread::JoinHandle<()>>,
    current: Vec<u8>,
    at: usize,
    done: bool,
}

impl CancelReader {
    fn new(reader: Box<dyn Read + Send>) -> CancelReader {
        let (tx, chunks) = std::sync::mpsc::sync_channel(QUEUED_CHUNKS);
        let reader = std::thread::spawn(move || {
            let mut reader = reader;
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(n) => {
                        if tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
            // A read already blocked in the socket cannot be interrupted on Windows, and the response may still be
            // open when the turn is cancelled. Dropping the receiver makes the next send fail; until then this thread
            // stays blocked and is deliberately abandoned: it owns the socket and ends at the read timeout or with
            // the process, and it touches nothing else.
        });
        CancelReader {
            chunks,
            reader: Some(reader),
            current: Vec::new(),
            at: 0,
            done: false,
        }
    }

    fn cancelled() -> std::io::Error {
        std::io::Error::other("cancelled")
    }
}

impl CancelReader {
    /// Reads and discards the tail so the connection can go back to the pool, waiting at most `wait`. Called once
    /// the reply is complete: a stream is ended by its last event, and what follows is the end of the response.
    pub fn drain_briefly(&mut self, wait: Duration) {
        let deadline = std::time::Instant::now() + wait;
        while !self.done {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            match self.chunks.recv_timeout(left) {
                Ok(Ok(chunk)) if chunk.is_empty() => self.done = true,
                Ok(Ok(_)) => {}
                Ok(Err(_)) => self.done = true,
                Err(_) => return,
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Read for CancelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if cancel::requested() {
                return Err(Self::cancelled());
            }
            if self.at < self.current.len() {
                let n = (self.current.len() - self.at).min(out.len());
                out[..n].copy_from_slice(&self.current[self.at..self.at + n]);
                self.at += n;
                if self.at == self.current.len() {
                    self.current.clear();
                    self.at = 0;
                }
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.chunks.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(chunk)) if chunk.is_empty() => {
                    self.done = true;
                    return Ok(0);
                }
                Ok(Ok(chunk)) => {
                    self.current = chunk;
                    self.at = 0;
                }
                Ok(Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.done = true;
                    return Ok(0);
                }
            }
        }
    }
}

/// The error numbers that mean "no socket to give" rather than "the service is down". On Windows these are the
/// WSA codes; on Unix the C ones. They are named here because both platforms report them, and `io::ErrorKind`
/// lumps them into `Other`.
fn local_socket_failure(code: i32) -> bool {
    #[cfg(windows)]
    {
        // WSAEADDRINUSE, WSAEADDRNOTAVAIL, WSAENOBUFS, WSAEMFILE.
        matches!(code, 10048 | 10049 | 10055 | 10024)
    }
    #[cfg(not(windows))]
    {
        matches!(
            code,
            libc::EADDRINUSE | libc::EADDRNOTAVAIL | libc::ENOBUFS | libc::EMFILE | libc::ENFILE
        )
    }
}

fn classify_io(err: &std::io::Error) -> NetKind {
    use std::io::ErrorKind::*;
    if err.raw_os_error().is_some_and(local_socket_failure) {
        return NetKind::LocalSockets;
    }
    match err.raw_os_error() {
        Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::ENETDOWN) => {
            return NetKind::Unreachable;
        }
        Some(libc::ECONNREFUSED) => return NetKind::Refused,
        _ => {}
    }
    match err.kind() {
        ConnectionRefused => NetKind::Refused,
        ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected | UnexpectedEof => {
            NetKind::Connection
        }
        TimedOut | WouldBlock => NetKind::Timeout,
        _ => NetKind::Other,
    }
}

/// A failed read after the response began: the reply was cut short.
pub fn read_failure(err: std::io::Error) -> SendError {
    if cancel::requested() {
        return SendError::Cancelled;
    }
    let net = NetError {
        kind: classify_io(&err),
        detail: err.to_string(),
    };
    SendError::Interrupted(net.problem())
}

fn io_source<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a std::io::Error> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        cur = e.source();
    }
    None
}

fn transport_error(err: ureq::Error) -> SendError {
    if cancel::requested() {
        return SendError::Cancelled;
    }
    let detail = err.to_string();
    let lower = detail.to_lowercase();
    if lower.contains("certificate")
        || lower.contains("invalidcertificate")
        || lower.contains("unknownissuer")
    {
        return SendError::Fatal(format!("could not reach the service: {detail}"));
    }
    let kind = match &err {
        ureq::Error::BadUri(_) => return SendError::Fatal(detail),
        ureq::Error::HostNotFound => NetKind::Dns,
        ureq::Error::Http(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::TooManyRedirects
        | ureq::Error::RedirectFailed => NetKind::Protocol,
        ureq::Error::Io(io) => classify_io(io),
        ureq::Error::Timeout(_) => NetKind::Timeout,
        ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::InvalidProxyUrl
        | ureq::Error::ConnectionFailed
        | ureq::Error::TlsRequired => NetKind::Connection,
        _ => std::error::Error::source(&err)
            .and_then(|s| io_source(s))
            .map_or(NetKind::Other, classify_io),
    };
    let detail = match &err {
        ureq::Error::Io(io) => io.to_string(),
        _ => std::error::Error::source(&err).map_or(detail, |s| s.to_string()),
    };
    SendError::Network(NetError { kind, detail })
}

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `Retry-After`: seconds, or an HTTP date; never negative.
pub fn parse_retry_after(raw: &str) -> Option<f64> {
    let raw = raw.trim();
    if let Ok(seconds) = raw.parse::<f64>() {
        return seconds.is_finite().then_some(seconds.max(0.0));
    }
    // "Wed, 21 Oct 2015 07:28:00 GMT"
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 || !DAYS.iter().any(|d| parts[0].starts_with(d)) {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = MONTHS.iter().position(|m| *m == parts[2])? as i64 + 1;
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<i64> = parts[4]
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    if hms.len() != 3 {
        return None;
    }
    let at = days_from_civil(year, month, day) * 86_400 + hms[0] * 3600 + hms[1] * 60 + hms[2];
    Some((at as f64 - crate::home::now()).max(0.0))
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
}

pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| h.trim_start_matches('['))
            .unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.to_lowercase()
}

/// The proxy the environment names for `url`, as Python's urllib picks it: none for loopback or a NO_PROXY match.
pub(crate) fn proxy_url(url: &str) -> Option<String> {
    let host = host_of(url);
    if is_loopback(&host) {
        return None;
    }
    let env = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
    };
    if let Some(no_proxy) = env(&["no_proxy", "NO_PROXY"]) {
        for entry in no_proxy.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let entry = entry.trim_start_matches('.');
            if entry == "*" || host == entry || host.ends_with(&format!(".{entry}")) {
                return None;
            }
        }
    }
    let names: &[&str] = if url.starts_with("https") {
        &["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
    } else {
        &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
    };
    env(names)
}

/// One agent per (proxy, timeout), kept for the life of the process. Building one per request meant a new TCP and
/// TLS connection per request, and every abandoned read then held its own socket until the read timeout; reusing
/// the agent keeps connections alive between calls and makes a retry cost nothing.
fn agent_for(url: &str, timeout: Duration) -> std::sync::Arc<ureq::Agent> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static AGENTS: OnceLock<Mutex<HashMap<String, Arc<ureq::Agent>>>> = OnceLock::new();
    let proxy = proxy_url(url);
    let key = format!("{}|{}", timeout.as_millis(), proxy.as_deref().unwrap_or(""));
    let cache = AGENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(agent) = cache.get(&key) {
        return Arc::clone(agent);
    }
    let config = ureq::Agent::config_builder()
        .user_agent(crate::agent::USER_AGENT)
        // A connect that has not answered in thirty seconds is a dead address, and this thread is the one a
        // cancelled turn walks away from: bounding it bounds how long an abandoned socket lives.
        .timeout_connect(Some(timeout.min(Duration::from_secs(30))))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(proxy.and_then(|url| ureq::Proxy::new(&url).ok()))
        .tls_config(crate::net::ureq_tls())
        .build();
    let agent = Arc::new(ureq::Agent::new_with_config(config));
    cache.insert(key, Arc::clone(&agent));
    agent
}

/// POSTs `body`; returns once the status and headers have arrived.
pub fn post(
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout_s: f64,
) -> Result<Response, SendError> {
    if cancel::requested() {
        return Err(SendError::Cancelled);
    }
    let timeout = Duration::from_secs_f64(timeout_s);
    let mut request = agent_for(url, timeout).post(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    // Waiting for the status line happens on its own thread: ureq resumes a read interrupted by Ctrl-C there, so the
    // wait is watched from here instead. The body is read on this thread, where an interrupted read does return.
    let (tx, rx) = std::sync::mpsc::channel();
    let body = body.to_vec();
    std::thread::spawn(move || {
        let _ = tx.send(request.send(body));
    });
    let sent = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(sent) => break sent,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if cancel::requested() => {
                return Err(SendError::Cancelled);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(SendError::Interrupted(
                    "the request ended without an answer".into(),
                ));
            }
        }
    };
    match sent {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);
            if (300..400).contains(&status) {
                return Err(SendError::Status {
                    status,
                    body: REDIRECT_ERROR.to_string(),
                    retry_after: None,
                });
            }
            if status >= 400 {
                let mut raw = Vec::new();
                let mut limited = resp.body_mut().with_config().limit(10_000_000).reader();
                let _ = limited.read_to_end(&mut raw);
                return Err(SendError::Status {
                    status,
                    body: String::from_utf8_lossy(&raw).into_owned(),
                    retry_after,
                });
            }
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = resp.into_body().into_reader();
            Ok(Response {
                content_type,
                retry_after,
                body: BufReader::new(CancelReader::new(Box::new(body))),
            })
        }
        Err(e) => Err(transport_error(e)),
    }
}

/// The rest of a response body as text.
pub fn read_all(resp: &mut Response) -> Result<String, SendError> {
    let mut raw = Vec::new();
    resp.body
        .by_ref()
        .take(RESPONSE_MAX + 1)
        .read_to_end(&mut raw)
        .map_err(read_failure)?;
    if raw.len() as u64 > RESPONSE_MAX {
        return Err(SendError::Interrupted(
            "the service's answer is too large to read".into(),
        ));
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        assert_eq!(parse_retry_after("2.5"), Some(2.5));
        assert_eq!(parse_retry_after("-3"), Some(0.0));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(0.0)
        );
        assert!(parse_retry_after("soon").is_none());
    }

    #[test]
    fn host_of_handles_ports_and_ipv6() {
        assert_eq!(host_of("http://127.0.0.1:4000/v1"), "127.0.0.1");
        assert_eq!(host_of("https://API.openai.com/v1"), "api.openai.com");
        assert_eq!(host_of("http://[::1]:80/x"), "::1");
    }

    #[test]
    fn a_response_body_is_not_read_far_ahead_of_its_consumer() {
        use std::io;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Endless(Arc<AtomicUsize>);
        impl Read for Endless {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let n = out.len().clamp(1, 32 * 1024);
                out[..n].fill(b'x');
                self.0.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
        }

        let produced = Arc::new(AtomicUsize::new(0));
        let reader = CancelReader::new(Box::new(Endless(produced.clone())));
        std::thread::sleep(Duration::from_millis(100));
        let ahead = produced.load(Ordering::SeqCst);
        assert!(ahead > 0, "the reader did not start");
        assert!(
            ahead <= (QUEUED_CHUNKS + 2) * 32 * 1024,
            "queued {ahead} bytes without a consumer"
        );
        drop(reader);
    }

    #[test]
    fn days_from_civil_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 3), 20_790);
    }
}
