//! TLS for the connection to the broker (the `tls` feature): TLS 1.3 with
//! rustls and its ring provider, trusting only the certificate authority
//! it's given, never the system's roots or a bundled list, and presenting a
//! client certificate, which the broker requires.
//!
//! The files are PEM, read with rustls's own types (`rustls-pki-types`).
//! The authority's file may hold more than one certificate; the client's
//! certificate file holds its certificate first, then any intermediates.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::{self, PemObject};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// Which file was wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File {
    Authority,
    Certificate,
    Key,
}

impl fmt::Display for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Authority => "the certificate authority",
            Self::Certificate => "the client's certificate",
            Self::Key => "the client's key",
        })
    }
}

/// Why there's no TLS configuration.
#[derive(Debug)]
pub enum Error {
    Read {
        file: File,
        path: PathBuf,
        error: io::Error,
    },
    /// The file isn't PEM, or has no item of the kind wanted.
    Pem { file: File, error: pem::Error },
    /// A PEM file with no certificate in it.
    NoCertificate(File),
    /// rustls refused what it was given: an authority certificate it can't
    /// parse, or a key that doesn't fit the certificate.
    Rustls(rustls::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { file, path, error } => {
                write!(f, "can't read {file} ({}): {error}", path.display())
            }
            Self::Pem { file, error } => write!(f, "{file} isn't usable PEM: {error}"),
            Self::NoCertificate(file) => write!(f, "{file} has no certificate in it"),
            Self::Rustls(error) => write!(f, "TLS: {error}"),
        }
    }
}

impl std::error::Error for Error {}

/// The client's TLS configuration, from the PEM files' contents.
pub fn client_config(
    authority_pem: &[u8],
    certificate_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<ClientConfig>, Error> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(File::Authority, authority_pem)? {
        roots.add(certificate).map_err(Error::Rustls)?;
    }
    let chain = certificates(File::Certificate, certificate_pem)?;
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|error| Error::Pem {
        file: File::Key,
        error,
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(Error::Rustls)?
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)
        .map_err(Error::Rustls)?;
    Ok(Arc::new(config))
}

/// The client's TLS configuration, from the PEM files.
pub fn client_config_from_files(
    authority: &Path,
    certificate: &Path,
    key: &Path,
) -> Result<Arc<ClientConfig>, Error> {
    let read = |file, path: &Path| {
        std::fs::read(path).map_err(|error| Error::Read {
            file,
            path: path.to_owned(),
            error,
        })
    };
    client_config(
        &read(File::Authority, authority)?,
        &read(File::Certificate, certificate)?,
        &read(File::Key, key)?,
    )
}

/// Opens a TCP connection to `address` and does the TLS handshake over it,
/// checking that the broker's certificate is from the authority and names
/// `server_name` (a DNS name, or an IP address in its subject alternative
/// names). The stream is ready for [`crate::connection::spawn`].
pub async fn connect(
    address: SocketAddr,
    server_name: &str,
    config: Arc<ClientConfig>,
) -> io::Result<TlsStream<TcpStream>> {
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let tcp = TcpStream::connect(address).await?;
    tcp.set_nodelay(true)?;
    TlsConnector::from(config).connect(name, tcp).await
}

fn certificates(file: File, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, Error> {
    let certificates = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| Error::Pem { file, error })?;
    if certificates.is_empty() {
        return Err(Error::NoCertificate(file));
    }
    Ok(certificates)
}
