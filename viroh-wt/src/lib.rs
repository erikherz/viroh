//! Shared TLS/cert + WebTransport-endpoint helpers for the viroh WebTransport
//! binaries.
//!
//! The endpoint is built exactly like moq-native (`moq-dev/moq`): our own quinn
//! endpoint with a 30s idle timeout + 5s keep-alive. web-transport-quinn's
//! `ServerBuilder` leaves quinn's short default idle timeout in place, which lets
//! a browser's WebTransport handshake die after ~4s before the session readies —
//! the bug that made Chrome show "Opening handshake failed".

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

/// A self-signed identity suitable for a browser `serverCertificateHashes` pin.
pub struct Identity {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
    /// base64 SHA-256 of the leaf cert DER — what the browser pins.
    pub hash_b64: String,
}

/// Generate an ECDSA P-256 self-signed cert valid ~13 days. Browsers require
/// `serverCertificateHashes` certs to be ECDSA and valid for <= 14 days.
pub fn self_signed(sans: &[String]) -> Result<Identity> {
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
    use time::{Duration as TimeDuration, OffsetDateTime};

    let mut params =
        CertificateParams::new(sans.to_vec()).context("building certificate params")?;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - TimeDuration::hours(1);
    params.not_after = now + TimeDuration::days(13);

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let cert = params.self_signed(&key_pair)?;
    let der = cert.der().clone();
    let hash_b64 =
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(der.as_ref()));
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

    Ok(Identity {
        chain: vec![der],
        key,
        hash_b64,
    })
}

/// Load a PEM cert chain + private key from files (e.g. Let's Encrypt).
pub fn load_pem(
    cert_path: &str,
    key_path: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    use std::io::BufReader;

    let cert_file =
        std::fs::File::open(cert_path).with_context(|| format!("opening cert {cert_path}"))?;
    let chain: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("parsing cert PEM {cert_path}"))?;
    anyhow::ensure!(!chain.is_empty(), "no certificates in {cert_path}");

    let key_file =
        std::fs::File::open(key_path).with_context(|| format!("opening key {key_path}"))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .with_context(|| format!("parsing key PEM {key_path}"))?
        .ok_or_else(|| anyhow::anyhow!("no private key in {key_path}"))?;

    Ok((chain, key))
}

/// Build a quinn server endpoint tuned like moq-native so browser WebTransport
/// handshakes don't hit quinn's short default idle timeout. 30s idle + 5s
/// keep-alive + no MTU probing, ALPN = WebTransport's `h3`.
pub fn wt_server_endpoint(
    addr: SocketAddr,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<quinn::Endpoint> {
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.mtu_discovery_config(None);

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("rustls TLS1.3")?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("rustls single cert")?;
    tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];

    let qsc = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .context("quic server config")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(qsc));
    server_config.transport_config(Arc::new(transport));

    quinn::Endpoint::server(server_config, addr).context("binding quinn endpoint")
}

/// Accept the WebTransport CONNECT request from an incoming QUIC connection.
/// Callers can read `request.url` (for routing) before calling `request.ok()`.
pub async fn wt_accept(incoming: quinn::Incoming) -> Result<web_transport_quinn::Request> {
    let conn = incoming.accept()?.await?;
    let request = web_transport_quinn::Request::accept(conn).await?;
    Ok(request)
}
