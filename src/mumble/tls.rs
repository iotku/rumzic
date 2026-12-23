//! Certificates, ours and the server's.

use std::fmt::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, anyhow, bail};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::warn;

use super::{Options, Verification};

pub(super) struct Tls {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    verifier: Arc<Verifier>,
}

impl Tls {
    pub fn new(options: &Options, host: &str) -> anyhow::Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let policy = Policy::new(&options.verification, &provider)?;
        Self::with_policy(options, host, provider, policy)
    }

    /// The provider is given explicitly, as the process default depends on what other crates do.
    fn with_policy(
        options: &Options,
        host: &str,
        provider: Arc<CryptoProvider>,
        policy: Policy,
    ) -> anyhow::Result<Self> {
        let verifier = Arc::new(Verifier {
            policy,
            provider: provider.clone(),
            failure: Mutex::default(),
        });
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone());
        let config = match (&options.certificate, &options.key) {
            (Some(certificate), key) => {
                let key = key.as_ref().unwrap_or(certificate);
                builder
                    .with_client_auth_cert(load_certificates(certificate)?, load_key(key)?)
                    .with_context(|| format!("can't use the certificate {}", certificate.display()))?
            }
            (None, Some(_)) => bail!("there is a key, but no certificate"),
            (None, None) => builder.with_no_client_auth(),
        };
        Ok(Self {
            connector: Arc::new(config).into(),
            server_name: ServerName::try_from(host.to_owned())
                .with_context(|| format!("invalid host name {host:?}"))?,
            verifier,
        })
    }

    pub async fn connect(&self, stream: TcpStream) -> Result<TlsStream<TcpStream>, String> {
        self.verifier.take_failure();
        let result = self.connector.connect(self.server_name.clone(), stream).await;
        result.map_err(|error| self.verifier.take_failure().unwrap_or_else(|| format!("TLS: {error}")))
    }
}

fn load_certificates(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
        .map_err(|error| anyhow!("can't read the certificate {}: {error}", path.display()))?;
    if certificates.is_empty() {
        bail!("{} doesn't contain a certificate in PEM format", path.display());
    }
    Ok(certificates)
}

fn load_key(path: &Path) -> anyhow::Result<PrivateKeyDer<'static>> {
    use rustls::pki_types::pem::Error;
    PrivateKeyDer::from_pem_file(path).map_err(|error| match error {
        Error::NoItemsFound => anyhow!("{} doesn't contain an unencrypted key in PEM format", path.display()),
        error => anyhow!("can't read the key {}: {error}", path.display()),
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

#[derive(Debug)]
enum Policy {
    /// None if the system has no root certificates. That isn't an error until connecting, when we can tell the user
    /// about the server's fingerprint.
    System(Option<Arc<WebPkiServerVerifier>>),
    Pinned([u8; 32]),
    Insecure,
}

impl Policy {
    fn new(verification: &Verification, provider: &Arc<CryptoProvider>) -> anyhow::Result<Self> {
        Ok(match verification {
            Verification::Pinned(fingerprint) => Policy::Pinned(*fingerprint),
            Verification::Insecure => Policy::Insecure,
            Verification::System => {
                let found = rustls_native_certs::load_native_certs();
                for error in &found.errors {
                    warn!("can't load some of the system's root certificates: {error}");
                }
                let mut roots = RootCertStore::empty();
                roots.add_parsable_certificates(found.certs);
                Policy::system(roots, provider)?
            }
        })
    }

    fn system(roots: RootCertStore, provider: &Arc<CryptoProvider>) -> anyhow::Result<Self> {
        if roots.is_empty() {
            return Ok(Policy::System(None));
        }
        let verifier = WebPkiServerVerifier::builder_with_provider(roots.into(), provider.clone()).build()?;
        Ok(Policy::System(Some(verifier)))
    }
}

#[derive(Debug)]
struct Verifier {
    policy: Policy,
    provider: Arc<CryptoProvider>,
    /// Why the certificate was refused. rustls has no way to return custom messages which are fit for users.
    failure: Mutex<Option<String>>,
}

impl Verifier {
    fn take_failure(&self) -> Option<String> {
        self.failure.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    fn fail(&self, message: String) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
    }

    /// If any certificate will do, then so do those which can't even be parsed.
    fn check_signature(
        &self,
        result: Result<HandshakeSignatureValid, Error>,
    ) -> Result<HandshakeSignatureValid, Error> {
        match (&self.policy, result) {
            (Policy::Insecure, Err(Error::InvalidCertificate(error))) if error != CertificateError::BadSignature => {
                Ok(HandshakeSignatureValid::assertion())
            }
            (_, result) => result,
        }
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let fingerprint: [u8; 32] = Sha256::digest(certificate).into();
        let error = match &self.policy {
            Policy::Insecure => return Ok(ServerCertVerified::assertion()),
            Policy::Pinned(expected) if *expected == fingerprint => return Ok(ServerCertVerified::assertion()),
            Policy::Pinned(expected) => {
                self.fail(format!(
                    "the server's certificate has the SHA-256 fingerprint {}, but should have {}",
                    hex(&fingerprint),
                    hex(expected),
                ));
                return Err(CertificateError::ApplicationVerificationFailure.into());
            }
            Policy::System(None) => CertificateError::UnknownIssuer.into(),
            Policy::System(Some(verifier)) => {
                match verifier.verify_server_cert(certificate, intermediates, name, ocsp, now) {
                    Ok(verified) => return Ok(verified),
                    Err(error) => error,
                }
            }
        };
        self.fail(format!(
            "can't verify the server's certificate ({error}). If you trust it anyway, use --cert-sha256 {}",
            hex(&fingerprint),
        ));
        Err(error)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        self.check_signature(verify_tls12_signature(message, certificate, signature, algorithms))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        self.check_signature(verify_tls13_signature(message, certificate, signature, algorithms))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rcgen::{CertifiedKey, generate_simple_self_signed};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    fn certificate() -> CertifiedKey<rcgen::KeyPair> {
        generate_simple_self_signed(["127.0.0.1".into()]).unwrap()
    }

    fn options(verification: Verification) -> Options {
        Options {
            server: "127.0.0.1".into(),
            username: "bot".into(),
            password: None,
            certificate: None,
            key: None,
            verification,
        }
    }

    /// Presents `shown`, but signs with the key of `signer`.
    async fn connect(tls: Tls, shown: &CertifiedKey<rcgen::KeyPair>, signer: &rcgen::KeyPair) -> Result<(), String> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let key = PrivateKeyDer::try_from(signer.serialize_der()).unwrap();
        // Doesn't check whether they belong together
        let certified = rustls::sign::CertifiedKey::new(
            vec![shown.cert.der().clone()],
            provider.key_provider.load_private_key(key).unwrap(),
        );
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(certified)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(mut stream) = TlsAcceptor::from(Arc::new(config)).accept(stream).await {
                let _ = stream.read_u8().await;
            }
        });
        tls.connect(TcpStream::connect(address).await.unwrap()).await.map(drop)
    }

    fn tls(verification: Verification) -> Tls {
        Tls::new(&options(verification), "127.0.0.1").unwrap()
    }

    fn with_roots(roots: RootCertStore) -> Tls {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let policy = Policy::system(roots, &provider).unwrap();
        Tls::with_policy(&options(Verification::System), "127.0.0.1", provider, policy).unwrap()
    }

    #[tokio::test]
    async fn pinning() {
        let (cert, other) = (certificate(), certificate());
        let fingerprint: [u8; 32] = Sha256::digest(cert.cert.der()).into();
        let pinned = || tls(Verification::Pinned(fingerprint));
        connect(pinned(), &cert, &cert.signing_key).await.unwrap();

        let error = connect(pinned(), &other, &other.signing_key).await.unwrap_err();
        let actual = hex(&Sha256::digest(other.cert.der()));
        assert!(error.contains(&actual) && error.contains(&hex(&fingerprint)), "{error}");

        // Anyone can present the certificate, but not prove that it's theirs
        connect(pinned(), &cert, &other.signing_key).await.unwrap_err();
    }

    #[tokio::test]
    async fn insecure_accepts_anything() {
        let cert = certificate();
        connect(tls(Verification::Insecure), &cert, &cert.signing_key)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn untrusted_certificates_can_be_pinned_by_what_the_error_says() {
        let (cert, other) = (certificate(), certificate());
        let mut roots = RootCertStore::empty();
        roots.add(other.cert.der().clone()).unwrap();
        for roots in [RootCertStore::empty(), roots] {
            let error = connect(with_roots(roots), &cert, &cert.signing_key).await.unwrap_err();
            let hint = format!("--cert-sha256 {}", hex(&Sha256::digest(cert.cert.der())));
            assert!(error.contains(&hint), "{error}");
        }
    }

    #[tokio::test]
    async fn trusted_certificates_are_accepted() {
        let cert = certificate();
        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        connect(with_roots(roots), &cert, &cert.signing_key).await.unwrap();
    }

    #[test]
    fn client_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, content: &str| -> PathBuf {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        };
        let (cert, other) = (certificate(), certificate());
        let both = write("both", &(cert.cert.pem() + &cert.signing_key.serialize_pem()));
        let certificate = write("cert", &cert.cert.pem());
        let key = write("key", &cert.signing_key.serialize_pem());
        let other_key = write("other", &other.signing_key.serialize_pem());
        let empty = write("empty", "");
        let missing = dir.path().join("missing");

        let load = |certificate: Option<&PathBuf>, key: Option<&PathBuf>| {
            let options = Options {
                certificate: certificate.cloned(),
                key: key.cloned(),
                ..options(Verification::Insecure)
            };
            Tls::new(&options, "localhost")
                .map(drop)
                .map_err(|error| format!("{error:#}"))
        };
        assert_eq!(load(Some(&both), None), Ok(()));
        assert_eq!(load(Some(&certificate), Some(&key)), Ok(()));
        for (certificate, key, expected) in [
            (Some(&certificate), None, "cert doesn't contain an unencrypted key"),
            (Some(&certificate), Some(&other_key), "can't use the certificate"),
            (Some(&empty), Some(&key), "empty doesn't contain a certificate"),
            (Some(&missing), None, "missing: "),
            (Some(&certificate), Some(&missing), "can't read the key"),
            (None, Some(&key), "no certificate"),
        ] {
            let error = load(certificate, key).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }
}
