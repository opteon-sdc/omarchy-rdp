//! Self-signed TLS identity used for RDP's TLS/NLA transport.

use std::fs;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::io::Write as _;

use anyhow::{Context as _, Result};
use ironrdp_server::TlsIdentityCtx;
use ironrdp_server::tokio_rustls::{TlsAcceptor, rustls};
use sha2::{Digest as _, Sha256};

use crate::config::config_dir;

pub struct Identity {
    pub acceptor: TlsAcceptor,
    pub pub_key: Vec<u8>,
    pub fingerprint: String,
}

fn paths() -> (PathBuf, PathBuf) {
    let dir = config_dir().join("tls");
    (dir.join("cert.pem"), dir.join("key.pem"))
}

/// Loads the server certificate, generating a new one on first run.
pub fn load_or_create() -> Result<Identity> {
    let (cert_path, key_path) = paths();
    if !cert_path.exists() || !key_path.exists() {
        generate(&cert_path, &key_path)?;
    }

    let ctx = TlsIdentityCtx::init_from_paths(&cert_path, &key_path)?;
    let fingerprint = fingerprint(ctx.certs.first().context("empty certificate chain")?);

    // Built by hand instead of TlsIdentityCtx::make_acceptor(), which turns on
    // SSLKEYLOGFILE support; we never want session keys written to disk.
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(ctx.certs.clone(), ctx.priv_key.clone_key())
        .context("bad certificate/key")?;

    Ok(Identity {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        pub_key: ctx.pub_key,
        fingerprint,
    })
}

/// SHA-256 fingerprint of the certificate, shown so users can verify it on first connect.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn current_fingerprint() -> Result<Option<String>> {
    let (cert_path, key_path) = paths();
    if !cert_path.exists() {
        return Ok(None);
    }
    let ctx = TlsIdentityCtx::init_from_paths(&cert_path, &key_path)?;
    Ok(ctx.certs.first().map(|c| fingerprint(c)))
}

fn generate(cert_path: &PathBuf, key_path: &PathBuf) -> Result<()> {
    let host = fs::read_to_string("/etc/hostname")
        .map(|h| h.trim().to_owned())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "omarchy".into());
    let certified = rcgen::generate_simple_self_signed(vec![host, "localhost".into()])?;

    let dir = cert_path.parent().expect("cert path has a parent");
    fs::create_dir_all(dir)?;

    let mut key = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(key_path)?;
    key.write_all(certified.signing_key.serialize_pem().as_bytes())?;
    fs::write(cert_path, certified.cert.pem())?;
    tracing::info!("generated new TLS certificate at {}", cert_path.display());
    Ok(())
}
