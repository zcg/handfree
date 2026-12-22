//! TLS setup shared by the HTTP clients and the WebSocket client.
//!
//! The ring provider is used everywhere: ureq is built with `rustls-no-provider`, so every agent passes this
//! provider explicitly instead of relying on ureq's default aws-lc-rs build or on process-wide installation order.

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The rustls crypto provider used by every TLS connection in the process.
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    // ring has no post-quantum key exchange, which rustls deprecated the helper for in 0.23.48. Keeping ring keeps
    // the binary free of the aws-lc-rs native build and matches what the project shipped before this upgrade.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The ureq TLS config: rustls with the ring provider and the system's own root certificates.
pub fn ureq_tls() -> ureq::tls::TlsConfig {
    use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};
    static CONFIG: std::sync::OnceLock<TlsConfig> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let loaded = rustls_native_certs::load_native_certs();
            let certs: Vec<Certificate<'static>> = loaded
                .certs
                .iter()
                .map(|cert| Certificate::from_der(cert.as_ref()).to_owned())
                .collect();
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(RootCerts::new_with_certs(&certs))
                .unversioned_rustls_crypto_provider(crypto_provider())
                .build()
        })
        .clone()
}

/// Keep the resolver's first family preferred while giving another family a chance instead of waiting behind
/// every address of a stalled one.
pub fn interleave_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if addrs.is_empty() {
        return addrs;
    }
    let first = addrs[0].is_ipv4();
    let (mut preferred, mut alternate): (Vec<_>, Vec<_>) =
        addrs.into_iter().partition(|a| a.is_ipv4() == first);
    let mut ordered = Vec::new();
    while !preferred.is_empty() && !alternate.is_empty() {
        ordered.push(preferred.remove(0));
        ordered.push(alternate.remove(0));
    }
    ordered.extend(preferred);
    ordered.extend(alternate);
    ordered
}

/// TCP connect to any resolved address under one shared deadline, staggering attempts so a working address family
/// is not stuck behind every address of a stalled one. The first socket that connects wins.
pub fn connect_tcp(addrs: Vec<SocketAddr>, timeout: Duration) -> std::io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "getaddrinfo returned no addresses",
        ));
    }
    let addrs = interleave_addrs(addrs);
    let deadline = Instant::now() + timeout;
    let stagger = timeout
        .checked_div(addrs.len() as u32 + 1)
        .unwrap_or(timeout)
        .min(Duration::from_millis(250));
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, addr) in addrs.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            if i > 0 {
                let wait = stagger.mul_f64(i as f64);
                let left = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(wait.min(left));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = tx.send(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out",
                )));
                return;
            }
            let _ = tx.send(TcpStream::connect_timeout(&addr, left));
        });
    }
    drop(tx);
    let mut last = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last = Some(err),
            Err(_) => break,
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")))
}
