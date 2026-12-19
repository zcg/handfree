//! TLS setup shared by the HTTP clients and the WebSocket client.
//!
//! The ring provider is used everywhere: ureq is built with `rustls-no-provider`, so every agent passes this
//! provider explicitly instead of relying on ureq's default aws-lc-rs build or on process-wide installation order.

use std::sync::Arc;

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
