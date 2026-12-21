//! TLS for both drivers, on rustls with the aws-lc-rs provider.
//!
//! `SslMode::Prefer` and `Require` encrypt the connection without verifying
//! the server certificate — the libpq meaning of those modes, and what most
//! self-hosted and cloud databases with private CAs need. `VerifyCa` checks
//! the certificate against the CA file (or the Mozilla roots without one),
//! and `VerifyFull` also checks that it names the host. A client certificate,
//! when given, is presented in every mode that encrypts.
//!
//! The files are read and parsed here, before connecting, so a missing or
//! malformed file is reported by name rather than as a handshake failure.

use std::path::Path;
use std::sync::Arc;

use dataforge_core::{ConnectionConfig, SslMode};
use rust_i18n::t;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{CryptoProvider, aws_lc_rs},
    pki_types::{
        CertificateDer, PrivateKeyDer, ServerName, UnixTime,
        pem::{self, PemObject},
    },
};

use crate::DriverError;

/// A PEM or DER file as read, and what it holds.
pub(crate) struct Loaded<T> {
    pub(crate) bytes: Vec<u8>,
    pub(crate) parsed: T,
}

/// The certificate files a connection uses, read and checked.
#[derive(Default)]
pub(crate) struct TlsFiles {
    /// Only for the verifying modes.
    pub(crate) ca: Option<Loaded<Vec<CertificateDer<'static>>>>,
    pub(crate) identity: Option<(
        Loaded<Vec<CertificateDer<'static>>>,
        Loaded<PrivateKeyDer<'static>>,
    )>,
}

impl TlsFiles {
    /// The files `config` names that its SSL mode uses; none when it does
    /// not encrypt.
    pub(crate) fn load(config: &ConnectionConfig) -> Result<Self, DriverError> {
        let files = &config.ssl_files;
        if config.ssl_mode == SslMode::Disable {
            return Ok(Self::default());
        }
        let ca = match &files.ca_cert {
            Some(path) if config.ssl_mode.verifies() => {
                Some(certificates(path, &t!("tls.ca_file"))?)
            }
            _ => None,
        };
        let identity = match (&files.client_cert, &files.client_key) {
            (Some(cert), Some(key)) => Some((
                certificates(cert, &t!("tls.client_cert"))?,
                private_key(key)?,
            )),
            (None, None) => None,
            _ => {
                return Err(DriverError::Tls(t!("tls.pair_required").into_owned()));
            }
        };
        Ok(Self { ca, identity })
    }
}

fn read(path: &Path, what: &str) -> Result<Vec<u8>, DriverError> {
    std::fs::read(path).map_err(|err| {
        DriverError::Tls(
            t!(
                "tls.read_failed",
                what = what,
                path = path.display(),
                error = err
            )
            .into_owned(),
        )
    })
}

/// Every certificate in a PEM file, or the one certificate of a DER file.
fn certificates(
    path: &Path,
    what: &str,
) -> Result<Loaded<Vec<CertificateDer<'static>>>, DriverError> {
    let bytes = read(path, what)?;
    let invalid = |detail: &dyn std::fmt::Display| {
        DriverError::Tls(
            t!(
                "tls.invalid",
                what = what,
                path = path.display(),
                detail = detail
            )
            .into_owned(),
        )
    };
    let parsed = if bytes.starts_with(b"-----BEGIN") || std::str::from_utf8(&bytes).is_ok() {
        CertificateDer::pem_slice_iter(&bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| invalid(&err))?
    } else {
        vec![CertificateDer::from(bytes.clone())]
    };
    if parsed.is_empty() {
        return Err(invalid(&t!("tls.no_pem_cert")));
    }
    Ok(Loaded { bytes, parsed })
}

/// An unencrypted PKCS#8, PKCS#1 or SEC1 key in PEM.
fn private_key(path: &Path) -> Result<Loaded<PrivateKeyDer<'static>>, DriverError> {
    let what: &str = &t!("tls.client_key");
    let bytes = read(path, what)?;
    let parsed = PrivateKeyDer::from_pem_slice(&bytes).map_err(|err| {
        let detail = match err {
            pem::Error::NoItemsFound => t!("tls.no_pem_key").into_owned(),
            other => other.to_string(),
        };
        DriverError::Tls(
            t!(
                "tls.invalid",
                what = what,
                path = path.display(),
                detail = detail
            )
            .into_owned(),
        )
    })?;
    Ok(Loaded { bytes, parsed })
}

/// The rustls config for `mode` with `files`.
pub(crate) fn client_config(mode: SslMode, files: &TlsFiles) -> Result<ClientConfig, DriverError> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let verifier: Arc<dyn ServerCertVerifier> = if mode.verifies() {
        let mut roots = RootCertStore::empty();
        match &files.ca {
            Some(ca) => {
                for cert in &ca.parsed {
                    roots.add(cert.clone()).map_err(|err| {
                        DriverError::Tls(t!("tls.bad_ca_cert", error = err).into_owned())
                    })?;
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|err| DriverError::Tls(t!("tls.ca_unusable", error = err).into_owned()))?;
        if mode == SslMode::VerifyFull {
            webpki
        } else {
            Arc::new(AnyHostName(webpki))
        }
    } else {
        Arc::new(AcceptAnyCertificate(provider.clone()))
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    Ok(match &files.identity {
        Some((cert, key)) => builder
            .with_client_auth_cert(cert.parsed.clone(), key.parsed.clone_key())
            .map_err(|err| {
                DriverError::Tls(t!("tls.identity_unusable", error = err).into_owned())
            })?,
        None => builder.with_no_client_auth(),
    })
}

/// Checks the chain like the wrapped verifier, but accepts a certificate issued for
/// another host name: libpq's `verify-ca`.
#[derive(Debug)]
struct AnyHostName(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for AnyHostName {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // The chain is checked first, so a name error means it passed.
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Accepts any certificate, but still checks that the handshake signatures
/// are valid for the certificate presented.
#[derive(Debug)]
struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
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
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dataforge_core::{DbKind, SslFiles};

    use super::*;

    fn config(mode: SslMode, files: SslFiles) -> ConnectionConfig {
        let mut config = ConnectionConfig::new(DbKind::Postgres);
        config.ssl_mode = mode;
        config.ssl_files = files;
        config
    }

    fn error(mode: SslMode, files: SslFiles) -> String {
        match TlsFiles::load(&config(mode, files)) {
            Ok(_) => panic!("loaded"),
            Err(err) => err.to_string(),
        }
    }

    fn file(dir: &tempfile::TempDir, name: &str, contents: &str) -> Option<PathBuf> {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        Some(path)
    }

    #[test]
    fn files_go_unread_when_their_mode_does_not_use_them() {
        let missing = Some(PathBuf::from("/nonexistent/dataforge.pem"));
        let all = SslFiles {
            ca_cert: missing.clone(),
            client_cert: missing.clone(),
            client_key: missing.clone(),
        };
        assert!(TlsFiles::load(&config(SslMode::Disable, all)).is_ok());
        let ca_only = SslFiles {
            ca_cert: missing,
            ..SslFiles::default()
        };
        assert!(TlsFiles::load(&config(SslMode::Require, ca_only)).is_ok());
    }

    #[test]
    fn a_missing_file_is_named() {
        let files = SslFiles {
            ca_cert: Some(PathBuf::from("/nonexistent/ca.pem")),
            ..SslFiles::default()
        };
        let err = error(SslMode::VerifyFull, files);
        assert!(
            err.contains("CA certificate file /nonexistent/ca.pem"),
            "{err}"
        );
    }

    #[test]
    fn a_client_certificate_needs_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let files = SslFiles {
            client_cert: file(&dir, "client.pem", "x"),
            ..SslFiles::default()
        };
        assert!(error(SslMode::Require, files).contains("set together"));
    }

    #[test]
    fn a_text_file_without_certificates_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let files = SslFiles {
            ca_cert: file(&dir, "ca.pem", "not a certificate\n"),
            ..SslFiles::default()
        };
        let err = error(SslMode::VerifyCa, files);
        assert!(err.contains("no PEM certificate found"), "{err}");
    }

    /// A fresh self-signed certificate and its unencrypted key, as PEM.
    fn certificate(dir: &tempfile::TempDir) -> (Option<PathBuf>, Option<PathBuf>) {
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        (
            file(dir, "client.pem", &made.cert.pem()),
            file(dir, "client.key", &made.signing_key.serialize_pem()),
        )
    }

    #[test]
    fn an_encrypted_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, _) = certificate(&dir);
        // The section's label is what matters; its body is never decoded.
        let key =
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";
        let files = SslFiles {
            client_cert: cert,
            client_key: file(&dir, "encrypted.key", key),
            ..SslFiles::default()
        };
        let err = error(SslMode::Require, files);
        assert!(err.contains("no unencrypted PEM key found"), "{err}");
    }

    #[test]
    fn a_client_certificate_and_ca_make_a_config() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = certificate(&dir);
        let files = SslFiles {
            ca_cert: cert.clone(),
            client_cert: cert,
            client_key: key,
        };
        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let loaded = TlsFiles::load(&config(mode, files.clone())).unwrap();
            assert_eq!(loaded.ca.is_some(), mode.verifies());
            let config = client_config(mode, &loaded).unwrap();
            assert!(config.client_auth_cert_resolver.has_certs(), "{mode:?}");
        }
    }
}
