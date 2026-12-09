//! A WebSocket client for the Responses API's WebSocket mode: text frames of JSON in both directions, enough of
//! RFC 6455 for that (the handshake, masked client frames, fragmented server messages, ping and close).
//!
//! The socket is read by one thread of its own and written through a channel, so a message typed while a response
//! streams can be sent from the interface's thread without racing the read. Reads time out briefly and come back to
//! the loop, which is what lets it notice a closed connection and an outgoing frame between two reads.

use crate::providers::SendError;
use base64::Engine;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

pub(crate) const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const HANDSHAKE_TIMEOUT_S: f64 = 15.0;
/// A server frame larger than this is treated as a broken stream, not buffered.
const MAX_FRAME: usize = 64 * 1024 * 1024;

/// Why a WebSocket could not be opened or stayed open.
#[derive(Debug)]
pub enum WsError {
    /// The server did not switch protocols; `status` and `body` are its HTTP answer.
    Handshake {
        status: u16,
        body: String,
    },
    /// The connection ended (a close frame, or the socket went away).
    Closed(String),
    Io(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsError::Handshake { status, .. } => write!(f, "HTTP {status}"),
            WsError::Closed(why) | WsError::Io(why) => write!(f, "{why}"),
        }
    }
}

impl From<std::io::Error> for WsError {
    fn from(err: std::io::Error) -> WsError {
        WsError::Io(err.to_string())
    }
}

struct WsUrl {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<WsUrl, WsError> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| WsError::Io(format!("not a WebSocket URL: {url}")))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "wss" | "https" => true,
        "ws" | "http" => false,
        other => {
            return Err(WsError::Io(format!(
                "unsupported WebSocket scheme '{other}'"
            )));
        }
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if port.chars().all(|c| c.is_ascii_digit())
                && !port.is_empty()
                && !authority.ends_with(']') =>
        {
            (
                host,
                port.parse::<u16>()
                    .map_err(|_| WsError::Io(format!("bad port in {url}")))?,
            )
        }
        _ => (authority, if secure { 443 } else { 80 }),
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if host.is_empty() {
        return Err(WsError::Io(format!("no host in {url}")));
    }
    Ok(WsUrl {
        secure,
        host,
        port,
        path: path.to_string(),
    })
}

/// A proxy for this host, from the environment, unless NO_PROXY excludes it (the same variables `ureq` reads).
fn proxy_for(scheme: &str, host: &str) -> Option<(String, String, u16)> {
    if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1" {
        return None;
    }
    let no_proxy = std::env::var("no_proxy")
        .or_else(|_| std::env::var("NO_PROXY"))
        .unwrap_or_default();
    if no_proxy
        .split(',')
        .map(str::trim)
        .any(|p| !p.is_empty() && (p == "*" || host.ends_with(p)))
    {
        return None;
    }
    let names: &[&str] = if scheme == "https" {
        &["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
    } else {
        &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
    };
    let raw = names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))?;
    let raw = raw.trim();
    let without = raw.split("://").nth(1).unwrap_or(raw);
    if raw.to_ascii_lowercase().starts_with("socks") {
        return None; // a SOCKS proxy needs a CONNECT dialect this client does not speak
    }
    let (authority, _) = match without.find('/') {
        Some(at) => (&without[..at], &without[at..]),
        None => (without, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok().unwrap_or(8080)),
        None => (authority.to_string(), 8080),
    };
    (!host.is_empty()).then_some((
        host,
        if raw.contains("://") {
            raw.to_string()
        } else {
            format!("http://{raw}")
        },
        port,
    ))
}

/// SHA-1, needed only for `Sec-WebSocket-Accept` (no dependency for one 20-byte digest).
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bits = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// `n` bytes that are hard to guess, for the handshake key and a frame mask (time, process and a counter hashed).
fn nonce(n: usize) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut digest = Sha256::new();
    digest.update(nanos.to_le_bytes());
    digest.update(std::process::id().to_le_bytes());
    digest.update(count.to_le_bytes());
    digest.finalize()[..n].to_vec()
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, WsError> {
    // rustls needs one crypto provider chosen process-wide; ring is the one the HTTP client already builds.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    // rustls-native-certs 0.7 answers the certificates themselves (0.8 wraps them with the errors).
    for cert in rustls_native_certs::load_native_certs().unwrap_or_default() {
        let _ = roots.add(cert);
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, WsError> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| WsError::Io(format!("could not resolve {host}: {e}")))?
        .collect();
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
    }
    Err(WsError::Io(match last {
        Some(err) => format!("could not connect to {host}:{port}: {err}"),
        None => format!("could not resolve {host}:{port}"),
    }))
}

/// Opens a proxy tunnel with CONNECT. The tunnel starts right after the proxy's header, and the next read is the
/// server's handshake answer (the proxy sends nothing else).
fn tunnel(
    mut tcp: TcpStream,
    proxy: &(String, String, u16),
    target: &str,
    timeout: Duration,
) -> Result<TcpStream, WsError> {
    let authority = target.to_string();
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    // http://user:pass@host:port — the userinfo is the only part of the URL used here.
    if let Some(rest) = proxy.1.split_once("://").map(|(_, rest)| rest)
        && let Some((userinfo, _)) = rest.rsplit_once('@')
    {
        let decoded = percent_decode(userinfo);
        let encoded = base64::engine::general_purpose::STANDARD.encode(decoded);
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("\r\n");
    tcp.set_write_timeout(Some(timeout))?;
    tcp.write_all(request.as_bytes())?;
    tcp.flush()?;
    // One byte at a time: never read past the end of the proxy's answer into the tunnel.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tcp.read(&mut byte)?;
        if n == 0 {
            return Err(WsError::Closed("the proxy closed during CONNECT".into()));
        }
        head.push(byte[0]);
        if head.len() > 65536 {
            return Err(WsError::Io(
                "the proxy's CONNECT answer was too large".into(),
            ));
        }
    }
    let first = String::from_utf8_lossy(&head)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let status = first
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(WsError::Handshake {
            status: if status == 0 { 502 } else { status },
            body: first,
        });
    }
    Ok(tcp)
}

fn handshake(
    stream: &mut Stream,
    url: &WsUrl,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<(), WsError> {
    stream.write_timeout(timeout)?;
    let key = base64::engine::general_purpose::STANDARD.encode(nonce(16));
    let mut request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n",
        url.path, url.host
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream
            .read(&mut byte)
            .map_err(|e| WsError::Io(format!("the handshake failed ({e})")))?;
        if n == 0 {
            return Err(WsError::Closed(
                "the connection closed during the handshake".into(),
            ));
        }
        head.push(byte[0]);
        if head.len() > 65536 {
            return Err(WsError::Io("the handshake answer was too large".into()));
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let status = first
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut got = std::collections::HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            got.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    if status != 101 {
        let body = got
            .get("content-length")
            .and_then(|n| n.parse::<usize>().ok())
            .map(|want| {
                let mut body = vec![0u8; want.min(10_000_000)];
                let _ = stream.read_exact(&mut body);
                String::from_utf8_lossy(&body).into_owned()
            })
            .unwrap_or_default();
        return Err(WsError::Handshake { status, body });
    }
    let expect =
        base64::engine::general_purpose::STANDARD.encode(sha1(format!("{key}{GUID}").as_bytes()));
    if got.get("sec-websocket-accept") != Some(&expect) {
        return Err(WsError::Closed(
            "the server's handshake did not match".into(),
        ));
    }
    Ok(())
}

/// A connected WebSocket: `send` queues a text frame for the I/O thread, `recv` waits for the next message.
pub struct Ws {
    tx: Sender<String>,
    /// One reader at a time (the agent's thread); behind a lock so the handle itself can be shared with the
    /// interface, which only ever sends.
    rx: std::sync::Mutex<Receiver<Result<String, WsError>>>,
    done: Arc<AtomicBool>,
}

impl Ws {
    /// Connects and performs the upgrade. `timeout_s` bounds each read and write; the handshake is bounded shorter.
    pub fn connect(url: &str, headers: &[(String, String)], timeout_s: f64) -> Result<Ws, WsError> {
        let parsed = parse_url(url)?;
        let timeout = Duration::from_secs_f64(timeout_s.max(1.0));
        let handshake_timeout = timeout.min(Duration::from_secs_f64(HANDSHAKE_TIMEOUT_S));
        let (connect_host, connect_port) =
            match proxy_for(if parsed.secure { "https" } else { "http" }, &parsed.host) {
                Some(proxy) => (proxy.0.clone(), proxy.2),
                None => (parsed.host.clone(), parsed.port),
            };
        let mut tcp = connect_tcp(&connect_host, connect_port, handshake_timeout)?;
        tcp.set_nodelay(true).ok();
        if let Some(proxy) = proxy_for(if parsed.secure { "https" } else { "http" }, &parsed.host) {
            tcp = tunnel(
                tcp,
                &proxy,
                &format!("{}:{}", parsed.host, parsed.port),
                handshake_timeout,
            )?;
        }
        tcp.set_read_timeout(Some(handshake_timeout))?;
        let mut stream = if parsed.secure {
            let name = rustls::pki_types::ServerName::try_from(parsed.host.clone())
                .map_err(|e| WsError::Io(format!("bad certificate name: {e}")))?;
            let conn = rustls::ClientConnection::new(tls_config()?, name)
                .map_err(|e| WsError::Io(format!("TLS could not start: {e}")))?;
            Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            Stream::Plain(tcp)
        };
        handshake(&mut stream, &parsed, headers, handshake_timeout)?;
        stream.read_timeout(timeout)?;
        stream.write_timeout(timeout)?;
        stream.set_read_timeout(Duration::from_millis(100))?;

        let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Result<String, WsError>>();
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        std::thread::Builder::new()
            .name("handfree-ws".into())
            .spawn(move || run_io(stream, out_rx, in_tx, flag))
            .map_err(|e| WsError::Io(format!("could not start the WebSocket thread: {e}")))?;
        Ok(Ws {
            tx: out_tx,
            rx: std::sync::Mutex::new(in_rx),
            done,
        })
    }

    pub fn send_json(&self, value: &serde_json::Value) -> bool {
        self.tx.send(value.to_string()).is_ok()
    }

    /// The next message, or a closed connection; `None` when the wait ran out (so the caller can check for a stop).
    pub fn recv_json(&self, wait: Duration) -> Option<Result<String, WsError>> {
        let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.recv_timeout(wait) {
            Ok(item) => Some(item),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Some(Err(WsError::Closed("the WebSocket thread stopped".into())))
            }
        }
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

/// Small helpers so the stream can be configured without matching on TLS everywhere.
trait StreamTimeouts {
    fn read_timeout(&mut self, d: Duration) -> std::io::Result<()>;
    fn write_timeout(&mut self, d: Duration) -> std::io::Result<()>;
    fn set_read_timeout(&mut self, d: Duration) -> std::io::Result<()>;
}

impl StreamTimeouts for Stream {
    fn read_timeout(&mut self, d: Duration) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.set_read_timeout(Some(d)),
            Stream::Tls(s) => s.sock.set_read_timeout(Some(d)),
        }
    }

    fn write_timeout(&mut self, d: Duration) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.set_write_timeout(Some(d)),
            Stream::Tls(s) => s.sock.set_write_timeout(Some(d)),
        }
    }

    fn set_read_timeout(&mut self, d: Duration) -> std::io::Result<()> {
        self.read_timeout(d)
    }
}

/// `%XX` in a proxy URL's userinfo.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = nonce(4);
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => out.push(0x80 | n as u8),
        n if n < 65536 => {
            out.push(0x80 | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// One frame's header and payload, or `None` while more bytes are needed.
fn take_frame(buf: &mut Vec<u8>) -> Result<Option<(bool, u8, Vec<u8>)>, WsError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let mut len = (buf[1] & 0x7F) as usize;
    let mut at = 2;
    if len == 126 {
        if buf.len() < at + 2 {
            return Ok(None);
        }
        len = u16::from_be_bytes([buf[at], buf[at + 1]]) as usize;
        at += 2;
    } else if len == 127 {
        if buf.len() < at + 8 {
            return Ok(None);
        }
        let mut size = [0u8; 8];
        size.copy_from_slice(&buf[at..at + 8]);
        len = u64::from_be_bytes(size).min(usize::MAX as u64) as usize;
        at += 8;
    }
    if len > MAX_FRAME {
        return Err(WsError::Closed("a WebSocket frame was too large".into()));
    }
    let mask = if masked {
        if buf.len() < at + 4 {
            return Ok(None);
        }
        let mask = buf[at..at + 4].to_vec();
        at += 4;
        Some(mask)
    } else {
        None
    };
    if buf.len() < at + len {
        return Ok(None);
    }
    let mut payload = buf[at..at + len].to_vec();
    if let Some(mask) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    buf.drain(..at + len);
    Ok(Some((fin, opcode, payload)))
}

/// Reassembles RFC 6455 data frames into whole messages.
///
/// A message arrives as one frame (`0x1` text or `0x2` binary with `fin`), or as a start frame and continuations
/// (`0x0`, the last one with `fin`). Only the start frame carries the type, so a finished message is judged by the
/// type recorded when it began: checking the frame that ends it instead drops every fragmented message, because
/// that frame is always a continuation.
struct Assembler {
    message: Vec<u8>,
    /// The type the message being assembled began with: `0x1` text, `0x2` binary, `0` when none is open.
    opcode: u8,
    /// The largest message accepted, `MAX_FRAME` unless a test says otherwise.
    max: usize,
}

impl Default for Assembler {
    fn default() -> Assembler {
        Assembler {
            message: Vec::new(),
            opcode: 0,
            max: MAX_FRAME,
        }
    }
}

impl Assembler {
    /// Feeds one received frame; `Some(text)` when this frame finished a text message.
    fn feed(&mut self, fin: bool, op: u8, payload: &[u8]) -> Result<Option<String>, WsError> {
        match op {
            0x1 | 0x2 => {
                if self.opcode != 0 {
                    return Err(WsError::Closed(
                        "a data frame began while a message was unfinished".into(),
                    ));
                }
                self.opcode = op;
                self.message.clear();
                self.message.extend_from_slice(payload);
            }
            0x0 => {
                if self.opcode == 0 {
                    return Err(WsError::Closed(
                        "a continuation frame arrived with no message to continue".into(),
                    ));
                }
                self.message.extend_from_slice(payload);
            }
            // Ping, pong and close are the caller's: they never carry a message.
            _ => return Ok(None),
        }
        if self.message.len() > self.max {
            return Err(WsError::Closed("a WebSocket message was too large".into()));
        }
        if !fin {
            return Ok(None);
        }
        let opcode = std::mem::take(&mut self.opcode);
        let payload = std::mem::take(&mut self.message);
        if opcode == 0x1 {
            Ok(Some(String::from_utf8_lossy(&payload).into_owned()))
        } else {
            Ok(None)
        }
    }
}

fn run_io(
    mut stream: Stream,
    outgoing: Receiver<String>,
    incoming: Sender<Result<String, WsError>>,
    done: Arc<AtomicBool>,
) {
    let mut buf = Vec::new();
    let mut assembler = Assembler::default();
    let mut last_write = Instant::now();
    loop {
        if done.load(Ordering::Relaxed) {
            break;
        }
        // Everything the interface asked to send, in order.
        loop {
            match outgoing.try_recv() {
                Ok(text) => {
                    if stream.write_all(&frame(0x1, text.as_bytes())).is_err()
                        || stream.flush().is_err()
                    {
                        let _ = incoming.send(Err(WsError::Closed("the connection closed".into())));
                        return;
                    }
                    last_write = Instant::now();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        match read_some(&mut stream, &mut buf) {
            Ok(true) => {}
            Ok(false) => {
                if last_write.elapsed() > Duration::from_secs(30) {
                    let _ = stream.write_all(&frame(0x9, b""));
                    let _ = stream.flush();
                    last_write = Instant::now();
                }
                continue;
            }
            Err(err) => {
                let _ = incoming.send(Err(err));
                return;
            }
        }
        loop {
            let got = match take_frame(&mut buf) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(err) => {
                    let _ = incoming.send(Err(err));
                    return;
                }
            };
            let (fin, op, payload) = got;
            match op {
                0x9 => {
                    let _ = stream.write_all(&frame(0xA, &payload));
                    let _ = stream.flush();
                }
                0xA => {}
                0x8 => {
                    let code = if payload.len() >= 2 {
                        u16::from_be_bytes([payload[0], payload[1]])
                    } else {
                        0
                    };
                    let reason =
                        String::from_utf8_lossy(&payload[payload.len().min(2)..]).into_owned();
                    let _ = incoming.send(Err(WsError::Closed(
                        format!("closed by the server ({code}) {reason}")
                            .trim_end()
                            .into(),
                    )));
                    return;
                }
                _ => match assembler.feed(fin, op, &payload) {
                    // A finished text message: hand it over. A binary one is read and dropped.
                    Ok(Some(text)) => {
                        if incoming.send(Ok(text)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = incoming.send(Err(err));
                        return;
                    }
                },
            }
        }
    }
}

/// Reads whatever arrived into `buf`; `false` when the read timed out (nothing new).
fn read_some(stream: &mut Stream, buf: &mut Vec<u8>) -> Result<bool, WsError> {
    let mut chunk = [0u8; 65536];
    match stream.read(&mut chunk) {
        Ok(0) => Err(WsError::Closed("the connection closed".into())),
        Ok(n) => {
            buf.extend_from_slice(&chunk[..n]);
            Ok(true)
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Ok(false)
        }
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(false),
        Err(err) => Err(WsError::Io(err.to_string())),
    }
}

/// What a provider sends as a steer, and the agent hands to the interface.
pub type SteerFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub fn to_send_error(err: WsError) -> SendError {
    match err {
        WsError::Handshake { status, body } => SendError::Status {
            status,
            body,
            retry_after: None,
        },
        other => SendError::WsFallback(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_known_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        // 1000 zero bytes: the padded block boundary is where a hand-rolled SHA-1 usually goes wrong.
        assert_eq!(
            hex(&sha1(&[0u8; 1000])),
            "c577f7a37657053275f3e3ecc06ec22e6b909366"
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_frame_round_trips_with_its_mask() {
        for size in [0usize, 5, 125, 126, 300, 70000] {
            let payload = vec![b'x'; size];
            let bytes = frame(0x1, &payload);
            let mut buf = bytes.clone();
            let (fin, op, got) = take_frame(&mut buf).unwrap().unwrap();
            assert!(fin);
            assert_eq!(op, 0x1);
            assert_eq!(got, payload);
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn a_partial_frame_waits_for_the_rest() {
        let bytes = frame(0x1, b"hello");
        let mut buf = bytes[..4].to_vec();
        assert!(take_frame(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&bytes[4..]);
        assert_eq!(take_frame(&mut buf).unwrap().unwrap().2, b"hello");
    }

    #[test]
    fn urls_are_read_as_ws_or_wss() {
        let u = parse_url("wss://api.openai.com/v1/responses").unwrap();
        assert!(u.secure);
        assert_eq!(u.host, "api.openai.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/v1/responses");
        let u = parse_url("ws://127.0.0.1:9000/x?y=1").unwrap();
        assert!(!u.secure);
        assert_eq!(u.port, 9000);
        assert_eq!(u.path, "/x?y=1");
    }

    /// A message split across frames is delivered once its last frame arrives. The frame that ends it is a
    /// continuation (`0x0`), which is why the type recorded at the start is the one that decides.
    #[test]
    fn a_fragmented_message_is_delivered_when_its_last_frame_arrives() {
        let mut asm = Assembler::default();
        assert_eq!(asm.feed(false, 0x1, b"hel").unwrap(), None);
        assert_eq!(asm.feed(false, 0x0, b"lo").unwrap(), None);
        assert_eq!(
            asm.feed(true, 0x0, b" world").unwrap().as_deref(),
            Some("hello world")
        );
    }

    /// One frame with `fin` is a whole message, and the assembler is ready for the next one on the same socket.
    #[test]
    fn a_single_frame_message_is_delivered_and_the_next_still_works() {
        let mut asm = Assembler::default();
        assert_eq!(asm.feed(true, 0x1, b"hi").unwrap().as_deref(), Some("hi"));
        assert_eq!(
            asm.feed(true, 0x1, b"again").unwrap().as_deref(),
            Some("again")
        );
    }

    /// A binary message is read and dropped, and does not leave the assembler stuck.
    #[test]
    fn a_binary_message_is_read_and_dropped() {
        let mut asm = Assembler::default();
        assert_eq!(asm.feed(false, 0x2, b"\x00\x01").unwrap(), None);
        assert_eq!(asm.feed(true, 0x0, b"\x02").unwrap(), None);
        assert_eq!(asm.feed(true, 0x1, b"ok").unwrap().as_deref(), Some("ok"));
    }

    /// A continuation with nothing to continue, and a new message begun over an unfinished one, are protocol
    /// violations rather than silently concatenated text.
    #[test]
    fn frames_out_of_order_are_refused() {
        let mut asm = Assembler::default();
        assert!(asm.feed(true, 0x0, b"x").is_err());
        let mut asm = Assembler::default();
        assert!(asm.feed(false, 0x1, b"a").unwrap().is_none());
        assert!(asm.feed(true, 0x1, b"b").is_err());
    }

    /// The cap covers the reassembled message, not only each frame: many frames that each fit must not add up to
    /// an unbounded buffer.
    #[test]
    fn a_reassembled_message_over_the_cap_is_refused() {
        let mut asm = Assembler {
            max: 8,
            ..Default::default()
        };
        assert!(asm.feed(false, 0x1, b"12345").unwrap().is_none());
        assert!(asm.feed(true, 0x0, b"6789").is_err());
    }

    /// A frame as a server writes it: RFC 6455 says servers never mask.
    fn server_frame(fin: bool, op: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![if fin { 0x80 | op } else { op }];
        match payload.len() {
            n if n < 126 => out.push(n as u8),
            n if n < 65536 => {
                out.push(126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        out.extend_from_slice(payload);
        out
    }

    /// The whole socket path, not only the assembler: a server that splits one message across three frames (the
    /// shape a proxy or a large answer produces) must still be read as one message. This is the case that was
    /// silently dropped before the assembler existed.
    #[test]
    fn a_server_that_splits_a_message_across_frames_is_read_whole() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration as Wait;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // The handshake: read to the blank line, then answer with the accept the key asks for.
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if sock.read(&mut byte).unwrap_or(0) == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let key = text
                .lines()
                .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap_or_default()
                .trim()
                .to_string();
            let accept = base64::engine::general_purpose::STANDARD
                .encode(sha1(format!("{key}{GUID}").as_bytes()));
            let answer = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(answer.as_bytes()).unwrap();
            sock.write_all(&server_frame(false, 0x1, b"{\"a\":"))
                .unwrap();
            sock.write_all(&server_frame(false, 0x0, b"1,")).unwrap();
            sock.write_all(&server_frame(true, 0x0, b"2}")).unwrap();
            sock.flush().unwrap();
            // Long enough for the client's reader thread to take all three before the socket closes.
            std::thread::sleep(Wait::from_millis(400));
        });

        let ws = Ws::connect(&format!("ws://127.0.0.1:{port}/v1/responses"), &[], 5.0).unwrap();
        let got = ws
            .recv_json(Wait::from_secs(5))
            .expect("a message arrived")
            .unwrap();
        assert_eq!(got, "{\"a\":1,2}");
        drop(ws);
        server.join().unwrap();
    }
}
