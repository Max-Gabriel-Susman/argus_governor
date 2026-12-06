//! A small HTTPS client: GET, GET with a byte range, and POST, one request
//! per connection, HTTP/1.1 with `Content-Length` bodies only. The update
//! server is ours (fleet/), so the client needs no more of HTTP than that, and
//! it refuses what it doesn't understand (a chunked body, a range that doesn't
//! start where it asked) rather than guess.
//!
//! TLS is rustls with ring, TLS 1.3 only, as the MQTT client's is. The server
//! is checked against one CA, the fleet's, and the site shows its own
//! certificate when it has one. The site's key is a PEM file, or a program
//! that signs for it: deploy/tpm-site-key.sh, so the key stays in the TPM.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::ResolvesClientCert;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{ClientConfig, RootCertStore, SignatureAlgorithm, SignatureScheme};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// How long a connection, or any one read, may take.
pub const TIMEOUT: Duration = Duration::from_secs(20);
/// The most a response's headers may hold.
const HEAD_LIMIT: usize = 16 * 1024;

#[derive(Clone)]
pub struct Client {
    host: String,
    port: u16,
    tls: TlsConnector,
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// How a range request went.
#[derive(Debug, PartialEq, Eq)]
pub enum Ranged {
    /// The file now holds this many bytes.
    Have(u64),
    /// The server has nothing at that path.
    NotFound,
}

/// Where the site's private key is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// A PEM file.
    File(PathBuf),
    /// A program, with its arguments, that reads what to sign on stdin and
    /// writes a DER-encoded ECDSA P-256 signature of its SHA-256 on stdout.
    Command(Vec<String>),
}

impl Client {
    /// A client for `https://HOST:PORT`, trusting `ca`, and showing the
    /// certificate and key given, if any.
    pub fn new(server: &str, ca: &Path, identity: Option<(&Path, &Key)>) -> Result<Client, String> {
        let rest = server
            .strip_prefix("https://")
            .ok_or_else(|| format!("{server}: only https:// is spoken"))?
            .trim_end_matches('/');
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => (
                host.to_string(),
                port.parse::<u16>()
                    .map_err(|e| format!("{server}: port: {e}"))?,
            ),
            None => (rest.to_string(), 443),
        };
        let mut roots = RootCertStore::empty();
        for cert in certs(ca)? {
            roots
                .add(cert)
                .map_err(|e| format!("{}: {e}", ca.display()))?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots);
        let config = match identity {
            Some((cert, Key::File(key))) => builder
                .with_client_auth_cert(certs(cert)?, private_key(key)?)
                .map_err(|e| format!("{}: {e}", key.display()))?,
            Some((cert, Key::Command(command))) => {
                if command.is_empty() {
                    return Err("the key command is empty".into());
                }
                let key = Arc::new(CommandKey {
                    command: command.clone(),
                });
                let certified = CertifiedKey::new(certs(cert)?, key);
                let mut config =
                    builder.with_client_cert_resolver(Arc::new(Resolver(Arc::new(certified))));
                // A resumed TLS 1.3 session proves nothing new: the client
                // doesn't sign again. So that every connection is signed by
                // the TPM, and a changed PCR stops the site at its next
                // connection rather than when a session runs out, nothing
                // is resumed.
                config.resumption = rustls::client::Resumption::disabled();
                config
            }
            None => builder.with_no_client_auth(),
        };
        Ok(Client {
            host,
            port,
            tls: TlsConnector::from(Arc::new(config)),
        })
    }

    async fn connect(&self) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
        let name =
            ServerName::try_from(self.host.clone()).map_err(|e| format!("{}: {e}", self.host))?;
        let tcp = timeout(TIMEOUT, TcpStream::connect((self.host.as_str(), self.port)))
            .await
            .map_err(|_| "connecting timed out".to_string())?
            .map_err(|e| format!("can't connect to {}:{}: {e}", self.host, self.port))?;
        timeout(TIMEOUT, self.tls.connect(name, tcp))
            .await
            .map_err(|_| "the TLS handshake timed out".to_string())?
            .map_err(|e| format!("TLS: {e}"))
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<(String, String)>, Body), String> {
        let mut stream = self.connect().await?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
            self.host,
            body.len()
        );
        timeout(TIMEOUT, async {
            stream.write_all(request.as_bytes()).await?;
            stream.write_all(body).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| "sending timed out".to_string())?
        .map_err(|e| format!("sending: {e}"))?;
        let (status, headers, rest) = read_head(&mut stream).await?;
        let length = header(&headers, "content-length")
            .map(|v| v.parse::<u64>().map_err(|_| format!("Content-Length: {v}")))
            .transpose()?;
        if header(&headers, "transfer-encoding").is_some() {
            return Err("a body with Transfer-Encoding isn't spoken".into());
        }
        Ok((
            status,
            headers,
            Body {
                stream: Box::new(stream),
                buffered: rest,
                length,
            },
        ))
    }

    /// GET `path`, with a body of at most `limit` bytes.
    pub async fn get(&self, path: &str, limit: u64) -> Result<Response, String> {
        let (status, _, body) = self.send("GET", path, "", &[]).await?;
        Ok(Response {
            status,
            body: body.read_all(limit).await?,
        })
    }

    /// POST `body` as JSON to `path`.
    pub async fn post_json(&self, path: &str, body: &[u8]) -> Result<Response, String> {
        let (status, _, response) = self
            .send("POST", path, "Content-Type: application/json\r\n", body)
            .await?;
        Ok(Response {
            status,
            body: response.read_all(64 * 1024).await?,
        })
    }

    /// Continues the download of `path` into `file`, which holds `have` bytes
    /// of a file `length` bytes long. Writes nothing past `length`.
    pub async fn get_range(
        &self,
        path: &str,
        file: &mut File,
        have: u64,
        length: u64,
    ) -> Result<Ranged, String> {
        if have >= length {
            return Ok(Ranged::Have(have));
        }
        let range = format!("Range: bytes={have}-\r\n");
        let (status, headers, body) = self.send("GET", path, &range, &[]).await?;
        let mut have = have;
        match status {
            206 => {
                let range = header(&headers, "content-range").unwrap_or_default();
                let start = range
                    .strip_prefix("bytes ")
                    .and_then(|r| r.split_once('-'))
                    .and_then(|(s, _)| s.parse::<u64>().ok());
                if start != Some(have) {
                    return Err(format!(
                        "asked from byte {have}, got Content-Range {range:?}"
                    ));
                }
            }
            // A server that ignored the range sends the whole file.
            200 => {
                file.set_len(0).await.map_err(|e| e.to_string())?;
                have = 0;
            }
            404 => return Ok(Ranged::NotFound),
            other => return Err(format!("status {other}")),
        }
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(have))
            .await
            .map_err(|e| e.to_string())?;
        have += body.copy_into(file, length - have).await?;
        file.sync_data().await.map_err(|e| e.to_string())?;
        Ok(Ranged::Have(have))
    }
}

struct Body {
    stream: Box<dyn AsyncRead + Unpin + Send>,
    buffered: Vec<u8>,
    length: Option<u64>,
}

impl Body {
    async fn read_all(mut self, limit: u64) -> Result<Vec<u8>, String> {
        let length = self.length.ok_or("no Content-Length")?;
        if length > limit {
            return Err(format!(
                "a body of {length} bytes, over the {limit} allowed"
            ));
        }
        let mut out = std::mem::take(&mut self.buffered);
        out.truncate(length as usize);
        while (out.len() as u64) < length {
            let mut chunk = vec![0; 16 * 1024];
            let n = timeout(TIMEOUT, self.stream.read(&mut chunk))
                .await
                .map_err(|_| "reading timed out".to_string())?
                .map_err(|e| format!("reading: {e}"))?;
            if n == 0 {
                return Err(format!("the body ended at {} of {length} bytes", out.len()));
            }
            let want = (length as usize - out.len()).min(n);
            out.extend_from_slice(&chunk[..want]);
        }
        Ok(out)
    }

    /// Copies the body into `file`, at most `room` bytes of it, and returns
    /// how many were written. A body that ends early isn't an error: what
    /// arrived is kept, and the next request resumes after it.
    async fn copy_into(mut self, file: &mut File, room: u64) -> Result<u64, String> {
        let length = self.length.ok_or("no Content-Length")?;
        if length > room {
            return Err(format!("{length} bytes offered, {room} wanted"));
        }
        let mut written = 0u64;
        let first = std::mem::take(&mut self.buffered);
        let first = &first[..first.len().min(length as usize)];
        file.write_all(first).await.map_err(|e| e.to_string())?;
        written += first.len() as u64;
        let mut chunk = vec![0; 64 * 1024];
        while written < length {
            let n = match timeout(TIMEOUT, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            let take = ((length - written) as usize).min(n);
            file.write_all(&chunk[..take])
                .await
                .map_err(|e| e.to_string())?;
            written += take as u64;
        }
        file.flush().await.map_err(|e| e.to_string())?;
        Ok(written)
    }
}

async fn read_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buffer.len() > HEAD_LIMIT {
            return Err("the response's headers are too long".into());
        }
        let n = timeout(TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| "waiting for the response timed out".to_string())?
            .map_err(|e| format!("reading: {e}"))?;
        if n == 0 {
            return Err("the connection closed before the response".into());
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buffer[..end]).map_err(|_| "headers that aren't UTF-8")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status_line.strip_prefix("HTTP/1.0 "))
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("not an HTTP response: {status_line:?}"))?;
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Ok((status, headers, buffer[end + 4..].to_vec()))
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

/// Always the one certificate, whatever the server asks for: the server's
/// own check decides whether it will do.
#[derive(Debug)]
struct Resolver(Arc<CertifiedKey>);

impl ResolvesClientCert for Resolver {
    fn resolve(&self, _: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        schemes
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// A key some other program holds, ECDSA P-256 only: the one kind the box's
/// TPM can be trusted to make (deploy/tpm-site-key.sh says why).
#[derive(Debug)]
struct CommandKey {
    command: Vec<String>,
}

impl SigningKey for CommandKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| {
                Box::new(CommandSigner {
                    command: self.command.clone(),
                }) as Box<dyn Signer>
            })
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

#[derive(Debug)]
struct CommandSigner {
    command: Vec<String>,
}

impl Signer for CommandSigner {
    /// Runs the program once per handshake. It blocks the updater for as
    /// long as the TPM takes, a fraction of a second, which the updater,
    /// polling every few minutes, can spare.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        sign_with(&self.command, message).map_err(rustls::Error::General)
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}

fn sign_with(command: &[String], message: &[u8]) -> Result<Vec<u8>, String> {
    let (program, args) = command.split_first().ok_or("the key command is empty")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    // The message is a few hundred bytes, well within a pipe's buffer, so
    // writing it all before reading can't deadlock. A program that exits
    // without reading it closes the pipe; its exit status then says what
    // went wrong, so a broken pipe here isn't the error to report.
    match child.stdin.take().ok_or("no stdin")?.write_all(message) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
            return Err(format!("{program}: {e}"));
        }
        _ => {}
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{program} didn't sign ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // A DER ECDSA signature is a SEQUENCE: 0x30, its length, two INTEGERs.
    // Anything else is the program going wrong, which the server would only
    // report as a failed handshake.
    match out.stdout.as_slice() {
        [0x30, len, ..] if out.stdout.len() == *len as usize + 2 => Ok(out.stdout),
        _ => Err(format!(
            "{program} wrote something that isn't a DER signature"
        )),
    }
}

pub fn certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    use rustls::pki_types::pem::PemObject;
    CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>, String> {
    use rustls::pki_types::pem::PemObject;
    PrivateKeyDer::from_pem_file(path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_head_is_read_and_the_rest_kept() {
        let mut input: &[u8] = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\n\r\nhello";
        let (status, headers, rest) = read_head(&mut input).await.unwrap();
        assert_eq!(status, 206);
        assert_eq!(
            header(&headers, "content-range").as_deref(),
            Some("bytes 5-9/10")
        );
        assert_eq!(rest, b"hello");
    }

    #[tokio::test]
    async fn something_that_isnt_http_is_refused() {
        let mut input: &[u8] = b"SSH-2.0-OpenSSH\r\n\r\n";
        assert!(read_head(&mut input).await.is_err());
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn a_key_command_gets_the_message_and_its_der_signature_is_taken() {
        // Echoes a DER SEQUENCE whose contents are the message, so the test
        // sees both that stdin arrived and that stdout came back whole.
        let signature = sign_with(&sh("printf '\\060\\003'; cat"), b"abc").unwrap();
        assert_eq!(signature, b"\x30\x03abc");
    }

    #[test]
    fn a_key_command_that_fails_or_writes_something_else_signs_nothing() {
        let refused = sign_with(&sh("echo 'the TPM refused' >&2; exit 1"), b"m").unwrap_err();
        assert!(refused.contains("the TPM refused"), "{refused}");
        assert!(sign_with(&sh("printf 'not der'"), b"m").is_err());
        assert!(sign_with(&sh("printf '\\060\\005ab'"), b"m").is_err());
        assert!(sign_with(&sh(":"), b"m").is_err());
        assert!(sign_with(&[], b"m").is_err());
        assert!(sign_with(&["/nonexistent/signer".into()], b"m").is_err());
    }
}
