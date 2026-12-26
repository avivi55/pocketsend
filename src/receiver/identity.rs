/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use rcgen::{CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring as ring_provider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use sha2::{Digest, Sha256};
use thiserror::Error;

const CERT_FILE: &str = "cert.pem";
const KEY_FILE: &str = "key.pem";

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation error: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("TLS configuration error: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("missing certificate in {0}")]
    MissingCert(String),
    #[error("missing private key in {0}")]
    MissingKey(String),
}

// `rustls` 0.23.49+ marks `ring::default_provider` deprecated in favor of `aws-lc-rs`,
// which pulls in C++ build complexity under `cargo-zigbuild` for ARMv7 glibc 2.23.
#[allow(deprecated)]
fn ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    ring_provider::default_provider()
}

/// Installs the `ring` crypto provider as the process default (idempotent).
pub fn init_crypto_provider() {
    let _ = ring_crypto_provider().install_default();
}

/// Persistent device TLS identity and LocalSend v2 SHA-256 fingerprint.
#[derive(Debug)]
pub struct Identity {
    cert_der: CertificateDer<'static>,
    key_der: PrivateKeyDer<'static>,
    fingerprint: String,
}

impl Identity {
    /// Loads `cert.pem` and `key.pem` from `config_dir`, or generates and persists a new
    /// self-signed ECDSA P-256 identity on first run.
    pub fn load_or_generate(config_dir: &Path) -> Result<Self, IdentityError> {
        fs::create_dir_all(config_dir)?;
        let cert_path = config_dir.join(CERT_FILE);
        let key_path = config_dir.join(KEY_FILE);

        if cert_path.is_file() && key_path.is_file() {
            return Self::load_from_paths(&cert_path, &key_path);
        }

        let (cert_pem, key_pem) = generate_self_signed_pem()?;
        write_file_atomic(&cert_path, cert_pem.as_bytes(), None)?;
        write_file_atomic(&key_path, key_pem.as_bytes(), Some(0o600))?;

        Self::load_from_paths(&cert_path, &key_path)
    }

    fn load_from_paths(cert_path: &Path, key_path: &Path) -> Result<Self, IdentityError> {
        let cert_bytes = fs::read(cert_path)?;
        let key_bytes = fs::read(key_path)?;

        let mut cert_reader = Cursor::new(&cert_bytes);
        let cert_der = rustls_pemfile::certs(&mut cert_reader)
            .next()
            .ok_or_else(|| IdentityError::MissingCert(cert_path.display().to_string()))??
            .into_owned();

        let mut key_reader = Cursor::new(&key_bytes);
        let key_der = rustls_pemfile::private_key(&mut key_reader)?
            .ok_or_else(|| IdentityError::MissingKey(key_path.display().to_string()))?
            .clone_key();

        let fingerprint = compute_fingerprint(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    /// Uppercase 64-character hex SHA-256 digest of the DER-encoded certificate.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Raw DER-encoded certificate bytes.
    pub fn cert_der(&self) -> &[u8] {
        self.cert_der.as_ref()
    }

    /// Builds a `rustls::ServerConfig` presenting this identity.
    pub fn server_config(&self) -> Result<Arc<ServerConfig>, IdentityError> {
        let provider = Arc::new(ring_crypto_provider());
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], self.key_der.clone_key())?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// Computes the uppercase hex SHA-256 fingerprint of DER-encoded certificate bytes.
pub fn compute_fingerprint(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    hex::encode_upper(digest)
}

fn generate_self_signed_pem() -> Result<(String, String), IdentityError> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::new(vec!["localsend".to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "LocalSend");
    params.distinguished_name = dn;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];

    let cert = params.self_signed(&key_pair)?;
    Ok((cert.pem(), key_pair.serialize_pem()))
}

fn write_file_atomic(path: &Path, content: &[u8], mode: Option<u32>) -> Result<(), std::io::Error> {
    let tmp_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!(".{name}.tmp"),
        None => ".tmp".to_string(),
    };
    let tmp_path = path.with_file_name(tmp_name);
    let mut file = fs::File::create(&tmp_path)?;
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(fs::Permissions::from_mode(m)) {
            tracing::debug!(
                path = %path.display(),
                error = %e,
                "ignoring set_permissions error (e.g. FAT32 storage)"
            );
        }
    }
    use std::io::Write;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Builds a `rustls::ClientConfig` that accepts peer self-signed TLS certificates
/// (required for LocalSend v2 peer-to-peer `/v2/register` HTTPS calls).
pub fn build_insecure_client_config() -> Result<Arc<ClientConfig>, IdentityError> {
    let provider = Arc::new(ring_crypto_provider());
    let verifier = Arc::new(AcceptSelfSignedVerifier {
        algs: provider.signature_verification_algorithms,
    });
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[derive(Debug)]
struct AcceptSelfSignedVerifier {
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for AcceptSelfSignedVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn generates_persists_and_reloads_identical_identity() {
        init_crypto_provider();
        let dir = TempDir::new().expect("tempdir");

        let first = Identity::load_or_generate(dir.path()).expect("generate");
        assert_eq!(first.fingerprint().len(), 64);
        assert!(first
            .fingerprint()
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(dir.path().join(KEY_FILE)).expect("key metadata");
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let second = Identity::load_or_generate(dir.path()).expect("reload");
        assert_eq!(first.cert_der(), second.cert_der());
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert!(second.server_config().is_ok());
        assert!(build_insecure_client_config().is_ok());
    }
}
