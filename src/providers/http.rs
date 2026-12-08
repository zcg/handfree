//! One POST to a model API, with the failures sorted the way the retry logic needs them.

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
    current: Vec<u8>,
    at: usize,
    done: bool,
}

impl CancelReader {
    fn new(reader: Box<dyn Read + Send>) -> CancelReader {
        let (tx, chunks) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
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
            current: Vec::new(),
            at: 0,
            done: false,
        }
    }

    fn cancelled() -> std::io::Error {
        std::io::Error::other("cancelled")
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

fn classify_io(err: &std::io::Error) -> NetKind {
    use std::io::ErrorKind::*;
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

fn transport_error(t: ureq::Transport) -> SendError {
    if cancel::requested() {
        return SendError::Cancelled;
    }
    let detail = t.to_string();
    let lower = detail.to_lowercase();
    if lower.contains("certificate")
        || lower.contains("invalidcertificate")
        || lower.contains("unknownissuer")
    {
        return SendError::Fatal(format!("could not reach the service: {detail}"));
    }
    let kind = match t.kind() {
        ureq::ErrorKind::InvalidUrl
        | ureq::ErrorKind::UnknownScheme
        | ureq::ErrorKind::InsecureRequestHttpsOnly => return SendError::Fatal(detail),
        ureq::ErrorKind::Dns => NetKind::Dns,
        ureq::ErrorKind::BadStatus
        | ureq::ErrorKind::BadHeader
        | ureq::ErrorKind::TooManyRedirects => NetKind::Protocol,
        ureq::ErrorKind::ProxyConnect | ureq::ErrorKind::ProxyUnauthorized => NetKind::Connection,
        _ => {
            let source = std::error::Error::source(&t).and_then(io_source);
            source.map_or(NetKind::Other, classify_io)
        }
    };
    let detail = std::error::Error::source(&t).map_or(detail, |s| s.to_string());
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
fn proxy_for(url: &str) -> Option<ureq::Proxy> {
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
    ureq::Proxy::new(env(names)?).ok()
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
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(crate::agent::USER_AGENT)
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .redirects(0);
    if let Some(proxy) = proxy_for(url) {
        builder = builder.proxy(proxy);
    }
    let mut request = builder.build().post(url);
    for (name, value) in headers {
        request = request.set(name, value);
    }
    // Waiting for the status line happens on its own thread: ureq resumes a read interrupted by Ctrl-C there, so the
    // wait is watched from here instead. The body is read on this thread, where an interrupted read does return.
    let (tx, rx) = std::sync::mpsc::channel();
    let body = body.to_vec();
    std::thread::spawn(move || {
        let _ = tx.send(request.send_bytes(&body));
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
        Ok(resp) => Ok(Response {
            content_type: resp.header("content-type").unwrap_or("").to_string(),
            retry_after: resp.header("retry-after").and_then(parse_retry_after),
            body: BufReader::new(CancelReader::new(Box::new(resp.into_reader()))),
        }),
        Err(ureq::Error::Status(status, resp)) => {
            let retry_after = resp.header("retry-after").and_then(parse_retry_after);
            let mut raw = Vec::new();
            let _ = resp.into_reader().take(10_000_000).read_to_end(&mut raw);
            Err(SendError::Status {
                status,
                body: String::from_utf8_lossy(&raw).into_owned(),
                retry_after,
            })
        }
        Err(ureq::Error::Transport(t)) => Err(transport_error(t)),
    }
}

/// The rest of a response body as text.
pub fn read_all(resp: &mut Response) -> Result<String, SendError> {
    let mut raw = Vec::new();
    resp.body.read_to_end(&mut raw).map_err(read_failure)?;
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
    fn days_from_civil_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 3), 20_790);
    }
}
