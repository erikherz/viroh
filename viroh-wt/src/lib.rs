//! Shared TLS/cert helpers for the viroh WebTransport binaries.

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
    use time::{Duration, OffsetDateTime};

    let mut params =
        CertificateParams::new(sans.to_vec()).context("building certificate params")?;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::hours(1);
    params.not_after = now + Duration::days(13);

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
