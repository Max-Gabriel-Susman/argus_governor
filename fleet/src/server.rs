//! The update server: HTTPS, one request per connection, serving the
//! repository's metadata and bundles (with byte ranges, so a site's download
//! resumes) and taking the sites' reports.
//!
//! It speaks only what the updater's client asks for: GET with an optional
//! `Range: bytes=N-` or `bytes=N-M`, and POST with a `Content-Length` body.
//! Paths are checked against the repository's names before anything is
//! opened, so no request reaches outside it.
//!
//! A report is taken only from the site it's for: the common name in the
//! client's TLS certificate must be the site the path names. Without a
//! client authority (`--client-ca`) nothing names the client, so the server
//! takes no reports at all.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustls::ServerConfig;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

use crate::cert;

const HEAD_LIMIT: usize = 16 * 1024;
const REPORT_LIMIT: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK: usize = 16 * 1024;

pub struct Server {
    pub repository: PathBuf,
    /// Bytes per second for each bundle download, or `None` for as fast as
    /// it goes. For the drill, which needs a download slow enough to cut.
    pub rate: Option<u64>,
    /// Appends to the reports file are one at a time.
    pub reports: Mutex<()>,
}

/// The TLS the server speaks: TLS 1.3, its certificate and key, and with
/// `client_ca`, a certificate from every site, signed by that authority.
pub fn tls(
    cert: &std::path::Path,
    key: &std::path::Path,
    client_ca: Option<&std::path::Path>,
) -> Result<TlsAcceptor, String> {
    let read = |p: &std::path::Path| -> Result<Vec<CertificateDer<'static>>, String> {
        CertificateDer::pem_file_iter(p)
            .and_then(|i| i.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?;
    let builder = match client_ca {
        Some(ca) => {
            let mut roots = rustls::RootCertStore::empty();
            for c in read(ca)? {
                roots.add(c).map_err(|e| format!("{}: {e}", ca.display()))?;
            }
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|e| e.to_string())?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let config = builder
        .with_single_cert(read(cert)?, key)
        .map_err(|e| e.to_string())?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub async fn serve(server: Arc<Server>, listener: TcpListener, tls: TlsAcceptor) -> io::Result<()> {
    loop {
        let (tcp, peer) = listener.accept().await?;
        let server = server.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let stream = match timeout(TIMEOUT, tls.accept(tcp)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => {
                    warn!(%peer, "TLS: {e}");
                    return;
                }
                Err(_) => return,
            };
            let peer_name = match stream.get_ref().1.peer_certificates() {
                Some([first, ..]) => Peer::Named(cert::site(first)),
                _ => Peer::Anonymous,
            };
            if let Err(e) = server.handle(stream, &peer_name).await {
                warn!(%peer, "{e}");
            }
        });
    }
}

/// Who is on the other end of a connection, as its TLS certificate says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peer {
    /// No client certificate: the server runs without `--client-ca`.
    Anonymous,
    /// The site the certificate names, or why it names none.
    Named(Result<String, cert::Unnamed>),
}

/// Whether `peer` may report for `site`: only the site its certificate
/// names. The reason for a refusal goes in the server's log.
pub fn may_report(peer: &Peer, site: &str) -> Result<(), String> {
    match peer {
        Peer::Anonymous => Err("reports need a client certificate (serve with --client-ca)".into()),
        Peer::Named(Err(why)) => Err(why.to_string()),
        Peer::Named(Ok(name)) if name == site => Ok(()),
        Peer::Named(Ok(name)) => Err(format!("the certificate is {name}'s, not {site}'s")),
    }
}

struct Request {
    method: String,
    path: String,
    range: Option<String>,
    length: u64,
    rest: Vec<u8>,
}

impl Server {
    async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut stream: S,
        peer: &Peer,
    ) -> Result<(), String> {
        let request = timeout(TIMEOUT, read_request(&mut stream))
            .await
            .map_err(|_| "the request timed out".to_string())??;
        let (method, path, range) = (
            request.method.clone(),
            request.path.clone(),
            request.range.clone(),
        );
        let result = match (method.as_str(), route(&path)) {
            ("GET", Route::Metadata(name)) => self.file(&mut stream, "metadata", &name, None).await,
            ("GET", Route::Target(name)) => {
                self.file(&mut stream, "targets", &name, range.as_deref())
                    .await
            }
            ("POST", Route::Report(site)) => match may_report(peer, &site) {
                Ok(()) => self.report(&mut stream, &site, request).await,
                Err(why) => {
                    warn!(%site, "report refused: {why}");
                    respond(&mut stream, 403, "Forbidden", &[], b"")
                        .await
                        .map(|_| 403)
                }
            },
            ("GET" | "POST", _) => respond(&mut stream, 404, "Not Found", &[], b"")
                .await
                .map(|_| 404),
            _ => respond(&mut stream, 405, "Method Not Allowed", &[], b"")
                .await
                .map(|_| 405),
        };
        match result {
            Ok(status) => {
                info!(%method, %path, range = range.as_deref().unwrap_or("-"), status, "request");
                Ok(())
            }
            Err(e) => Err(format!("{method} {path}: {e}")),
        }
    }

    async fn file<S: AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        dir: &str,
        name: &str,
        range: Option<&str>,
    ) -> io::Result<u16> {
        let path = self.repository.join(dir).join(name);
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                respond(stream, 404, "Not Found", &[], b"").await?;
                return Ok(404);
            }
            Err(e) => return Err(e),
        };
        let length = file.metadata().await?.len();
        let (status, start, end) = match range.map(|r| parse_range(r, length)) {
            None => (200, 0, length),
            Some(Some((start, end))) => (206, start, end),
            Some(None) => {
                let header = format!("Content-Range: bytes */{length}\r\n");
                respond(stream, 416, "Range Not Satisfiable", &[&header], b"").await?;
                return Ok(416);
            }
        };
        let mut head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            if status == 200 {
                "OK"
            } else {
                "Partial Content"
            },
            end - start
        );
        if status == 206 {
            head.push_str(&format!(
                "Content-Range: bytes {start}-{}/{length}\r\n",
                end - 1
            ));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await?;
        use tokio::io::AsyncSeekExt;
        file.seek(io::SeekFrom::Start(start)).await?;
        let mut left = end - start;
        let mut chunk = vec![0; CHUNK];
        while left > 0 {
            let want = (left as usize).min(CHUNK);
            let n = file.read(&mut chunk[..want]).await?;
            if n == 0 {
                return Err(io::Error::other("the file got shorter"));
            }
            stream.write_all(&chunk[..n]).await?;
            left -= n as u64;
            if let Some(rate) = self.rate {
                tokio::time::sleep(Duration::from_secs_f64(n as f64 / rate as f64)).await;
            }
        }
        stream.flush().await?;
        Ok(status)
    }

    async fn report<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        site: &str,
        request: Request,
    ) -> io::Result<u16> {
        if request.length > REPORT_LIMIT {
            respond(stream, 413, "Content Too Large", &[], b"").await?;
            return Ok(413);
        }
        let mut body = request.rest;
        body.truncate(request.length as usize);
        while (body.len() as u64) < request.length {
            let mut chunk = vec![0; (request.length as usize - body.len()).min(CHUNK)];
            let n = timeout(TIMEOUT, stream.read(&mut chunk))
                .await
                .map_err(|_| io::Error::other("the body timed out"))??;
            if n == 0 {
                return Err(io::Error::other("the body stopped short"));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        let Some(line) = report_line(&body, site, governor_updater::service::now_ms() / 1000)
        else {
            respond(stream, 400, "Bad Request", &[], b"").await?;
            return Ok(400);
        };
        {
            let _one = self.reports.lock().await;
            use std::io::Write;
            let mut file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(self.repository.join("reports.jsonl"))?;
            file.write_all(line.as_bytes())?;
            file.sync_data()?;
        }
        info!(site, report = line.trim_end(), "report");
        respond(stream, 204, "No Content", &[], b"").await?;
        Ok(204)
    }
}

/// A report as the line kept for it: the site's JSON object, which must name
/// the site it was posted for, with the time the server took it. `None` for
/// anything else. Whether the client may post for that site at all is
/// `may_report`'s question, asked first.
pub fn report_line(body: &[u8], site: &str, now: u64) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object_mut()?;
    if object.get("site")?.as_str()? != site {
        return None;
    }
    object.get("part")?.as_str()?;
    object.get("outcome")?.as_str()?;
    object.insert("received".into(), now.into());
    let mut line = serde_json::to_string(&value).ok()?;
    line.push('\n');
    Some(line)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Metadata(String),
    Target(String),
    Report(String),
    None,
}

/// What a path names, if it's one the server serves. Names are plain:
/// letters, digits, '.', '_' and '-', never starting with a '.'.
pub fn route(path: &str) -> Route {
    let plain = |name: &str| {
        !name.is_empty()
            && !name.starts_with('.')
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if let Some(name) = path.strip_prefix("/metadata/") {
        let versioned = name.split_once('.').is_some_and(|(n, role)| {
            !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
                && matches!(
                    role,
                    "root.json" | "snapshot.json" | "targets.json" | "rollout.json"
                )
        });
        if name == "timestamp.json" || versioned {
            return Route::Metadata(name.into());
        }
    } else if let Some(name) = path.strip_prefix("/targets/") {
        if plain(name) {
            return Route::Target(name.into());
        }
    } else if let Some(rest) = path.strip_prefix("/v1/sites/")
        && let Some(site) = rest.strip_suffix("/report")
        && plain(site)
    {
        return Route::Report(site.into());
    }
    Route::None
}

/// `bytes=N-` or `bytes=N-M` over a file `length` long, as the half-open
/// span to send; `None` if it can't be served.
pub fn parse_range(range: &str, length: u64) -> Option<(u64, u64)> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end = match end {
        "" => length,
        end => end.parse::<u64>().ok()?.checked_add(1)?.min(length),
    };
    (start < end).then_some((start, end))
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Request, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > HEAD_LIMIT {
            return Err("the request's head is too long".into());
        }
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("the connection closed before a request".into());
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buffer[..end]).map_err(|_| "a head that isn't UTF-8")?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(path), Some(_)) = (first.next(), first.next(), first.next()) else {
        return Err("not an HTTP request".into());
    };
    let mut range = None;
    let mut length = 0;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "range" => range = Some(value.trim().to_string()),
            "content-length" => {
                length = value.trim().parse().map_err(|_| "a bad Content-Length")?
            }
            "transfer-encoding" => return Err("Transfer-Encoding isn't spoken".into()),
            _ => {}
        }
    }
    Ok(Request {
        method: method.into(),
        path: path.into(),
        range,
        length,
        rest: buffer[end + 4..].to_vec(),
    })
}

async fn respond<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    reason: &str,
    headers: &[&str],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for h in headers {
        head.push_str(h);
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_repositorys_own_names_are_served() {
        assert_eq!(
            route("/metadata/timestamp.json"),
            Route::Metadata("timestamp.json".into())
        );
        assert_eq!(
            route("/metadata/12.targets.json"),
            Route::Metadata("12.targets.json".into())
        );
        assert_eq!(
            route("/targets/gateway-0.2.0.tar.gz"),
            Route::Target("gateway-0.2.0.tar.gz".into())
        );
        assert_eq!(
            route("/v1/sites/bench-1/report"),
            Route::Report("bench-1".into())
        );
        for bad in [
            "/metadata/../keys/root.key",
            "/metadata/x.root.json",
            "/metadata/1.secret.json",
            "/metadata/.1.root.json",
            "/targets/../metadata/1.root.json",
            "/targets/a/b",
            "/targets/.hidden",
            "/targets/",
            "/v1/sites/../report",
            "/v1/sites/a/b/report",
            "/reports.jsonl",
        ] {
            assert_eq!(route(bad), Route::None, "{bad}");
        }
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 10), Some((0, 10)));
        assert_eq!(parse_range("bytes=4-", 10), Some((4, 10)));
        assert_eq!(parse_range("bytes=4-5", 10), Some((4, 6)));
        assert_eq!(parse_range("bytes=4-99", 10), Some((4, 10)));
        assert_eq!(parse_range("bytes=10-", 10), None);
        assert_eq!(parse_range("bytes=5-4", 10), None);
        assert_eq!(parse_range("bytes=-5", 10), None);
        assert_eq!(parse_range("items=0-", 10), None);
        assert_eq!(parse_range("bytes=0-18446744073709551615", 10), None);
    }

    #[test]
    fn only_the_site_a_certificate_names_may_report_for_it() {
        let named = |n: &str| Peer::Named(Ok(n.into()));
        assert!(may_report(&named("bench-1"), "bench-1").is_ok());
        assert!(may_report(&named("bench-2"), "bench-1").is_err());
        assert!(may_report(&named("bench-1"), "bench-10").is_err());
        assert!(may_report(&named("Bench-1"), "bench-1").is_err());
        assert!(may_report(&Peer::Anonymous, "bench-1").is_err());
        assert!(may_report(&Peer::Named(Err(cert::Unnamed::NoName)), "bench-1").is_err());
        assert!(may_report(&Peer::Named(Err(cert::Unnamed::Several)), "bench-1").is_err());
    }

    #[test]
    fn a_report_must_name_the_site_it_was_posted_for() {
        let body =
            br#"{"site":"bench-1","part":"gateway","version":"0.2.0","outcome":"confirmed"}"#;
        let line = report_line(body, "bench-1", 99).unwrap();
        assert!(
            line.contains("\"received\":99") && line.ends_with("}\n"),
            "{line}"
        );
        assert!(report_line(body, "bench-2", 99).is_none());
        assert!(report_line(b"[1]", "bench-1", 99).is_none());
        assert!(report_line(br#"{"site":"bench-1"}"#, "bench-1", 99).is_none());
    }
}
