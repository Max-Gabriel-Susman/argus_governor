//! The TLS client against a TLS server in the test, with certificates the
//! test makes with openssl in a temporary directory. The server stands in
//! for the broker's TLS listener: it requires a client certificate from the
//! same authority, as the bench's broker does. For a server that speaks
//! only TLS 1.2, which this build of rustls can't be, the test runs
//! `openssl s_server` on a free loopback port instead, and stops it after.

#![cfg(feature = "tls")]

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use governor_mqtt::tls::{self, Error, File};
use rustls::ServerConfig;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// A temporary directory of certificates, removed when dropped.
struct Certificates {
    dir: PathBuf,
}

impl Certificates {
    fn new() -> Self {
        if let Err(e) = Command::new("openssl").arg("version").output() {
            panic!(
                "the TLS tests need openssl, which wouldn't run ({e}): sudo apt install openssl"
            );
        }
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "governor-mqtt-tls-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn openssl(&self, args: &[&str]) {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A self-signed authority, `NAME.crt` and `NAME.key`.
    fn authority(&self, name: &str) {
        self.openssl(&[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "1",
            "-subj",
            &format!("/CN={name}"),
            "-keyout",
            &format!("{name}.key"),
            "-out",
            &format!("{name}.crt"),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ]);
    }

    /// `NAME.crt` and `NAME.key`, signed by `authority`, with these
    /// extensions (in openssl's config syntax, one a line).
    fn leaf(&self, name: &str, authority: &str, extensions: &str) {
        std::fs::write(self.path(&format!("{name}.ext")), extensions).unwrap();
        self.openssl(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-subj",
            &format!("/CN={name}"),
            "-keyout",
            &format!("{name}.key"),
            "-out",
            &format!("{name}.csr"),
        ]);
        self.openssl(&[
            "x509",
            "-req",
            "-days",
            "1",
            "-in",
            &format!("{name}.csr"),
            "-CA",
            &format!("{authority}.crt"),
            "-CAkey",
            &format!("{authority}.key"),
            "-CAcreateserial",
            "-extfile",
            &format!("{name}.ext"),
            "-out",
            &format!("{name}.crt"),
        ]);
    }

    fn broker(&self, name: &str, authority: &str) {
        self.leaf(
            name,
            authority,
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nextendedKeyUsage=serverAuth\n",
        );
    }

    fn client(&self, name: &str, authority: &str) {
        self.leaf(name, authority, "extendedKeyUsage=clientAuth\n");
    }

    /// The usual set: one authority, a broker and a site.
    fn standard() -> Self {
        let certificates = Self::new();
        certificates.authority("ca");
        certificates.broker("broker", "ca");
        certificates.client("site", "ca");
        certificates
    }

    fn client_config(&self, client: &str) -> Arc<rustls::ClientConfig> {
        tls::client_config_from_files(
            &self.path("ca.crt"),
            &self.path(&format!("{client}.crt")),
            &self.path(&format!("{client}.key")),
        )
        .unwrap()
    }
}

impl Drop for Certificates {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

/// A TLS server on a free loopback port with `certificate`, requiring a
/// client certificate from `ca.crt`. It echoes one line, then ends.
async fn server(certificates: &Certificates, certificate: &str) -> SocketAddr {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(certificates.path("ca.crt")).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .unwrap();
    let chain = CertificateDer::pem_file_iter(certificates.path(&format!("{certificate}.crt")))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key =
        PrivateKeyDer::from_pem_file(certificates.path(&format!("{certificate}.key"))).unwrap();
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        // A refused handshake ends here; the client's side reports it.
        if let Ok(mut stream) = acceptor.accept(tcp).await {
            let mut buffer = [0; 64];
            let n = stream.read(&mut buffer).await.unwrap();
            stream.write_all(&buffer[..n]).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    address
}

#[tokio::test]
async fn a_broker_with_a_certificate_from_the_authority_is_trusted_and_sees_ours() {
    let certificates = Certificates::standard();
    let address = server(&certificates, "broker").await;
    let mut stream = tls::connect(address, "127.0.0.1", certificates.client_config("site"))
        .await
        .unwrap();
    let (_, session) = stream.get_ref();
    assert_eq!(
        session.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    stream.write_all(b"ping\n").await.unwrap();
    let mut echoed = Vec::new();
    stream.read_to_end(&mut echoed).await.unwrap();
    assert_eq!(echoed, b"ping\n");
}

/// `openssl s_server` on a free loopback port, speaking only the TLS
/// version `version` asks for (`-tls1_2` or `-tls1_3`), with the broker's
/// certificate and requiring a client certificate from `ca.crt`. It takes
/// one connection. Killed when dropped.
struct OpensslServer {
    child: Child,
    address: SocketAddr,
    /// Both kept open: it ends a connection when its input ends, and what
    /// it prints after listening would otherwise go to a closed pipe.
    _stdin: ChildStdin,
    _stdout: BufReader<ChildStdout>,
}

impl OpensslServer {
    fn start(certificates: &Certificates, version: &str) -> Self {
        let mut child = Command::new("openssl")
            .args([
                "s_server",
                version,
                "-accept",
                "127.0.0.1:0",
                "-cert",
                "broker.crt",
                "-key",
                "broker.key",
                "-Verify",
                "1",
                "-verifyCAfile",
                "ca.crt",
                "-naccept",
                "1",
            ])
            .current_dir(&certificates.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // It prints "ACCEPT 127.0.0.1:PORT" once it listens.
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut address = None;
        let mut line = String::new();
        while stdout.read_line(&mut line).unwrap() > 0 {
            if let Some(listening) = line.trim_end().strip_prefix("ACCEPT ") {
                address = Some(listening.parse().unwrap());
                break;
            }
            line.clear();
        }
        let Some(address) = address else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("openssl s_server ended without listening");
        };
        Self {
            child,
            address,
            _stdin: stdin,
            _stdout: stdout,
        }
    }
}

impl Drop for OpensslServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn a_broker_that_speaks_only_tls_1_2_is_refused() {
    let certificates = Certificates::standard();
    // The same server allowed TLS 1.3 is taken, so only the version
    // differs below.
    let server = OpensslServer::start(&certificates, "-tls1_3");
    let stream = tls::connect(
        server.address,
        "127.0.0.1",
        certificates.client_config("site"),
    )
    .await
    .unwrap();
    assert_eq!(
        stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    drop((stream, server));
    let server = OpensslServer::start(&certificates, "-tls1_2");
    let refused = tls::connect(
        server.address,
        "127.0.0.1",
        certificates.client_config("site"),
    )
    .await;
    let error = refused.expect_err("a TLS 1.2 broker was taken");
    // The server finds no version in common and says so.
    assert!(
        error.to_string().contains("ProtocolVersion"),
        "refused for the wrong reason: {error}"
    );
}

#[tokio::test]
async fn a_broker_with_a_certificate_from_another_authority_is_refused() {
    let certificates = Certificates::standard();
    certificates.authority("other");
    certificates.broker("impostor", "other");
    let address = server(&certificates, "impostor").await;
    let refused = tls::connect(address, "127.0.0.1", certificates.client_config("site")).await;
    let error = refused.expect_err("an impostor broker was trusted");
    assert!(
        error.to_string().contains("UnknownIssuer"),
        "refused for the wrong reason: {error}"
    );
}

#[tokio::test]
async fn a_broker_whose_certificate_names_another_host_is_refused() {
    let certificates = Certificates::standard();
    let address = server(&certificates, "broker").await;
    let refused = tls::connect(
        address,
        "broker.example",
        certificates.client_config("site"),
    )
    .await;
    let error = refused.expect_err("a certificate for another name was taken");
    assert!(
        error.to_string().contains("not valid for name"),
        "refused for the wrong reason: {error}"
    );
}

#[test]
fn a_missing_file_is_named_in_the_error() {
    let certificates = Certificates::standard();
    let error = tls::client_config_from_files(
        &certificates.path("ca.crt"),
        &certificates.path("nobody.crt"),
        &certificates.path("site.key"),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        Error::Read {
            file: File::Certificate,
            ..
        }
    ));
    assert!(
        error
            .to_string()
            .starts_with("can't read the client's certificate ("),
        "{error}"
    );
    assert!(error.to_string().contains("nobody.crt"), "{error}");
}

#[test]
fn an_authority_file_with_no_certificate_is_refused() {
    let certificates = Certificates::standard();
    let error = tls::client_config(
        b"",
        &read(&certificates.path("site.crt")),
        &read(&certificates.path("site.key")),
    )
    .unwrap_err();
    assert!(matches!(error, Error::NoCertificate(File::Authority)));
    // A key is not a certificate either.
    let error = tls::client_config(
        &read(&certificates.path("ca.key")),
        &read(&certificates.path("site.crt")),
        &read(&certificates.path("site.key")),
    )
    .unwrap_err();
    assert!(matches!(error, Error::NoCertificate(File::Authority)));
    assert_eq!(
        error.to_string(),
        "the certificate authority has no certificate in it"
    );
}

#[test]
fn a_key_file_with_no_key_is_refused() {
    let certificates = Certificates::standard();
    let error = tls::client_config(
        &read(&certificates.path("ca.crt")),
        &read(&certificates.path("site.crt")),
        &read(&certificates.path("site.crt")),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Pem {
                file: File::Key,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_key_that_isnt_the_certificates_is_refused() {
    let certificates = Certificates::standard();
    let error = tls::client_config(
        &read(&certificates.path("ca.crt")),
        &read(&certificates.path("site.crt")),
        &read(&certificates.path("broker.key")),
    )
    .unwrap_err();
    assert!(matches!(error, Error::Rustls(_)), "{error:?}");
}
