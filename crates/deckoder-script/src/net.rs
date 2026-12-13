//! `net`: HTTP and TCP for the scripts, without blocking the deck.
//!
//! A script call only records what it asks for. The host hands each request to a
//! worker thread and, once the answer is in, calls the script's callback from its
//! own thread, within the usual time budget.
//!
//! TLS (https) follows docs/crypto.md: TLS 1.3 only, hybrid X25519MLKEM768 key
//! exchange first, AES-256-GCM or ChaCha20-Poly1305.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs;
use ureq::http::{Method, Response, StatusCode, Uri, header};

/// Requests in flight, all keys together.
pub(crate) const MAX_IN_FLIGHT: usize = 16;
/// Requests in flight for one key.
pub(crate) const MAX_PER_KEY: usize = 2;
/// Refused requests of one key whose answer is not delivered yet; past it, asking
/// again is an error of the script.
pub(crate) const MAX_REFUSED: usize = 2;
/// Largest answer kept, and largest body sent.
pub(crate) const MAX_BODY: u64 = 1 << 20;
/// Most headers a script may send with a request.
pub(crate) const MAX_HEADERS: usize = 64;
/// Most bytes of a request's headers, names and values together.
pub(crate) const MAX_HEADER_BYTES: usize = 32 << 10;
/// Longest address of a request.
pub(crate) const MAX_URL: usize = 8 << 10;
/// Longest host name of a TCP request.
pub(crate) const MAX_HOST: usize = 255;
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(30);
/// Time for a whole TCP exchange: resolution, connection, sending and reading.
const TCP_TIMEOUT: Duration = Duration::from_secs(5);
/// Redirects followed before giving up.
const MAX_REDIRECTS: usize = 5;

pub(crate) const METHODS: [&str; 6] = ["GET", "POST", "PUT", "DELETE", "HEAD", "PATCH"];

/// Whether the scripts' requests reach the network.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Network {
    #[default]
    Online,
    /// Nothing is sent: each request is answered with this error.
    Offline(String),
    /// Only safe requests (HTTP GET and HEAD, RFC 9110 §9.2.1, and bare TCP
    /// connections) are sent; the others, and TCP exchanges, are answered
    /// with this error. For a preview whose
    /// deck sends the same requests: the display stays live, while a command
    /// is never sent twice.
    ReadOnly(String),
}

/// What a script asked for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Job {
    Http {
        url: String,
        method: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        timeout: Duration,
    },
    Tcp {
        host: String,
        port: u16,
        data: Vec<u8>,
    },
    /// Only connects, then closes: sends nothing, reads nothing.
    Connect { host: String, port: u16 },
}

/// The answer handed to the callback.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Http {
        /// 0 when there is no answer at all.
        status: u16,
        /// Raw bytes: Luau strings hold any byte.
        body: Vec<u8>,
        headers: BTreeMap<String, String>,
        error: Option<String>,
    },
    Tcp {
        data: Vec<u8>,
        error: Option<String>,
    },
}

impl Outcome {
    pub(crate) fn failed(job: &Job, error: String) -> Self {
        match job {
            Job::Http { .. } => Self::http_failed(error),
            Job::Tcp { .. } | Job::Connect { .. } => Self::tcp_failed(error),
        }
    }

    pub(crate) fn http_failed(error: String) -> Self {
        Outcome::Http {
            status: 0,
            body: Vec::new(),
            headers: BTreeMap::new(),
            error: Some(error),
        }
    }

    pub(crate) fn tcp_failed(error: String) -> Self {
        Outcome::Tcp {
            data: Vec::new(),
            error: Some(error),
        }
    }
}

/// Runs jobs on worker threads and collects their outcomes.
pub(crate) struct Net {
    tx: Sender<(u64, Outcome)>,
    rx: Receiver<(u64, Outcome)>,
    in_flight: Arc<AtomicUsize>,
}

impl Net {
    pub(crate) fn new() -> Self {
        let (tx, rx) = channel();
        Self {
            tx,
            rx,
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Starts `job`; its outcome comes out of [`Net::poll`] under `id`.
    pub(crate) fn start(&self, id: u64, job: Job) {
        let job_copy = job.clone();
        let tx = self.tx.clone();
        let in_flight = self.in_flight.clone();
        in_flight.fetch_add(1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("deckoder-net".into())
            .spawn(move || {
                let outcome = run(&job);
                in_flight.fetch_sub(1, Ordering::Relaxed);
                let _ = tx.send((id, outcome));
            });
        if let Err(e) = spawned {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            let _ = self
                .tx
                .send((id, Outcome::failed(&job_copy, format!("réseau : {e}"))));
        }
    }

    /// Answers `id` at once, without running anything.
    pub(crate) fn refuse(&self, id: u64, outcome: Outcome) {
        let _ = self.tx.send((id, outcome));
    }

    /// Outcomes that came in since the last call.
    pub(crate) fn poll(&self) -> Vec<(u64, Outcome)> {
        self.rx.try_iter().collect()
    }
}

fn run(job: &Job) -> Outcome {
    match job {
        Job::Http {
            url,
            method,
            headers,
            body,
            timeout,
        } => http(url, method, headers, body.as_deref(), *timeout),
        Job::Tcp { host, port, data } => tcp(host, *port, data, TCP_TIMEOUT),
        Job::Connect { host, port } => connect(host, *port, TCP_TIMEOUT),
    }
}

/// The rustls provider of docs/crypto.md: TLS 1.3 suites with 256-bit keys, and the
/// hybrid post-quantum key exchange before the classical ones.
pub(crate) fn crypto_provider() -> CryptoProvider {
    use aws_lc_rs::cipher_suite::{TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256};
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
    CryptoProvider {
        // Only TLS 1.3 suites: rustls then never offers TLS 1.2.
        cipher_suites: vec![TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256],
        kx_groups: vec![X25519MLKEM768, SECP384R1, X25519, SECP256R1],
        ..aws_lc_rs::default_provider()
    }
}

pub(crate) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(crypto_provider()))
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            // Redirects are followed by `send`, which keeps https and the
            // script's headers within their origin.
            .max_redirects(0)
            .user_agent(concat!("deckoder/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(MAX_TIMEOUT))
            .build()
            .new_agent()
    })
}

/// The origin of an address: scheme, host and port.
fn origin(uri: &Uri) -> Option<(String, String, u16)> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, host, port))
}

/// Whether a redirect from `from` to `to` may be followed, and with the
/// request's own headers: never from https to http, and the headers only
/// within the same origin.
fn redirect(from: &Uri, to: &Uri) -> Result<bool, String> {
    let secure = |u: &Uri| {
        u.scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
    };
    if secure(from) && !secure(to) {
        return Err(format!("redirection de https vers http refusée : {to}"));
    }
    Ok(origin(from) == origin(to))
}

/// Headers kept across origins: they tell nothing about the caller.
const NEUTRAL_HEADERS: [&str; 2] = ["accept", "accept-language"];

/// Why [`send`] failed, and where the redirect chain was then: the address
/// that did not answer (refused connection, failed certificate, timeout) or
/// whose redirect was refused. `None` when no address was asked.
#[derive(Debug)]
pub(crate) struct SendError {
    pub(crate) at: Option<Uri>,
    pub(crate) message: String,
}

/// Sends a request and follows its redirects (see [`redirect`]), all within
/// `timeout`. Returns the address that answered and the answer.
pub(crate) fn send(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(Uri, Response<ureq::Body>), SendError> {
    let uri: Uri = url.trim().parse().map_err(|e| SendError {
        at: None,
        message: format!("adresse invalide : {e}"),
    })?;
    let mut at = uri.clone();
    send_from(uri, &mut at, method, headers, body, timeout).map_err(|message| SendError {
        at: Some(at),
        message,
    })
}

/// [`send`] from `uri`, keeping in `at` the address of the chain being asked.
fn send_from(
    mut uri: Uri,
    at: &mut Uri,
    method: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(Uri, Response<ureq::Body>), String> {
    let deadline = Instant::now() + timeout;
    let mut method = Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut headers = headers.to_vec();
    let mut body = body.map(<[u8]>::to_vec);
    let agent = agent();
    for _ in 0..=MAX_REDIRECTS {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("délai dépassé".into());
        }
        let mut req = ureq::http::Request::builder()
            .method(method.clone())
            .uri(uri.clone());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let req = req
            .body(body.clone().unwrap_or_default())
            .map_err(|e| format!("requête invalide : {e}"))?;
        let req = agent
            .configure_request(req)
            .timeout_global(Some(left))
            .build();
        let resp = agent.run(req).map_err(|e| e.to_string())?;
        let status = resp.status();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok());
        let Some(location) = location.filter(|_| status.is_redirection()) else {
            return Ok((uri, resp));
        };
        let next: Uri = crate::favicon::join(&uri, location)
            .and_then(|u| u.parse().ok())
            .ok_or_else(|| format!("redirection invalide : {location}"))?;
        let same_origin = redirect(&uri, &next)?;
        if matches!(
            status,
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
        ) {
            // The method and body would go again: not for those that change
            // something, as ureq does.
            if matches!(
                method,
                Method::POST | Method::PUT | Method::PATCH | Method::DELETE
            ) {
                return Ok((uri, resp));
            }
        } else if method != Method::HEAD {
            method = Method::GET;
            body = None;
            headers.retain(|(k, _)| {
                !k.eq_ignore_ascii_case("content-type") && !k.eq_ignore_ascii_case("content-length")
            });
        }
        if !same_origin {
            headers.retain(|(k, _)| NEUTRAL_HEADERS.contains(&k.to_ascii_lowercase().as_str()));
        }
        uri = next;
        at.clone_from(&uri);
    }
    Err(format!("plus de {MAX_REDIRECTS} redirections"))
}

fn http(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Outcome {
    let (_, mut resp) = match send(method, url, headers, body, timeout) {
        Ok(r) => r,
        Err(e) => return Outcome::http_failed(e.message),
    };
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let (body, error) = match resp.body_mut().with_config().limit(MAX_BODY).read_to_vec() {
        Ok(b) => (b, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    Outcome::Http {
        status,
        body,
        headers,
        error,
    }
}

/// Resolves `host`, giving up at `deadline`: the lookup itself cannot be
/// interrupted, so it runs aside.
fn resolve(host: &str, port: u16, deadline: Instant) -> std::io::Result<Vec<SocketAddr>> {
    let (tx, rx) = channel();
    let host = host.to_owned();
    std::thread::Builder::new()
        .name("deckoder-dns".into())
        .spawn(move || {
            let _ = tx.send((host.as_str(), port).to_socket_addrs().map(Vec::from_iter));
        })?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| Err(timed_out()))
}

fn timed_out() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "délai dépassé")
}

/// The time left before `deadline`, or a timeout error once it has passed.
fn left(deadline: Instant) -> std::io::Result<Duration> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() { Err(timed_out()) } else { Ok(d) }
}

/// A connection to the first address of `host` that takes it, before
/// `deadline`.
fn open(host: &str, port: u16, deadline: Instant) -> std::io::Result<TcpStream> {
    let mut last = None;
    for a in resolve(host, port, deadline)? {
        match TcpStream::connect_timeout(&a, left(deadline)?) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "adresse introuvable")
    }))
}

/// Only connects, within `timeout`, and closes at once: whether something
/// listens there, whatever it does with a connection afterwards.
fn connect(host: &str, port: u16, timeout: Duration) -> Outcome {
    let error = open(host, port, Instant::now() + timeout)
        .err()
        .map(|e| format!("{host}:{port} : {e}"));
    Outcome::Tcp {
        data: Vec::new(),
        error,
    }
}

/// Connects, sends `data`, closes the sending side and reads until the server
/// closes or [`MAX_BODY`], all within `timeout`. What came before the delay is
/// still an answer, with an error.
fn tcp(host: &str, port: u16, data: &[u8], timeout: Duration) -> Outcome {
    let deadline = Instant::now() + timeout;
    let left = || left(deadline);
    let mut out = Vec::new();
    let result = (|| -> std::io::Result<()> {
        let mut stream = open(host, port, deadline)?;
        let mut sent = 0;
        while sent < data.len() {
            stream.set_write_timeout(Some(left()?))?;
            match stream.write(&data[sent..]) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let _ = stream.shutdown(Shutdown::Write);
        let mut buf = [0u8; 8192];
        while (out.len() as u64) < MAX_BODY {
            stream.set_read_timeout(Some(left()?))?;
            let room = (MAX_BODY as usize - out.len()).min(buf.len());
            match stream.read(&mut buf[..room]) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock) => {
                    return Err(timed_out());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })();
    let error = result.err().map(|e| format!("{host}:{port} : {e}"));
    Outcome::Tcp { data: out, error }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    fn wait(net: &Net) -> (u64, Outcome) {
        let t0 = Instant::now();
        loop {
            if let Some(r) = net.poll().pop() {
                return r;
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "no answer");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn tls_is_1_3_only_with_the_hybrid_exchange_first() {
        let p = crypto_provider();
        assert!(
            p.cipher_suites
                .iter()
                .all(|s| s.version() == &rustls::version::TLS13),
            "no TLS 1.2 suite, so TLS 1.2 is never offered"
        );
        let names: Vec<String> = p
            .cipher_suites
            .iter()
            .map(|s| format!("{:?}", s.suite()))
            .collect();
        assert_eq!(
            names,
            ["TLS13_AES_256_GCM_SHA384", "TLS13_CHACHA20_POLY1305_SHA256"]
        );
        let groups: Vec<String> = p
            .kx_groups
            .iter()
            .map(|g| format!("{:?}", g.name()))
            .collect();
        assert_eq!(
            groups,
            ["X25519MLKEM768", "secp384r1", "X25519", "secp256r1"]
        );
    }

    #[test]
    fn tcp_sends_and_reads_until_the_server_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = String::new();
            s.read_to_string(&mut got).unwrap();
            s.write_all(format!("reçu : {got}").as_bytes()).unwrap();
        });
        let net = Net::new();
        net.start(
            7,
            Job::Tcp {
                host: "127.0.0.1".into(),
                port,
                data: b"bonjour".to_vec(),
            },
        );
        let (id, out) = wait(&net);
        assert_eq!(id, 7);
        assert_eq!(
            out,
            Outcome::Tcp {
                data: "reçu : bonjour".into(),
                error: None
            }
        );
        assert_eq!(net.in_flight(), 0);
    }

    #[test]
    fn http_reads_status_headers_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // The request may arrive in several pieces: read the headers, then
            // the body they announce.
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len: usize = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if n == 0 || req.len() >= end + 4 + len {
                        break;
                    }
                }
                assert!(n > 0, "requête incomplète");
            }
            let req = String::from_utf8_lossy(&req).into_owned();
            let body = if req.starts_with("POST /essai") {
                "ok"
            } else {
                "?"
            };
            write!(
                s,
                "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nX-Essai: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let net = Net::new();
        net.start(
            1,
            Job::Http {
                url: format!("http://127.0.0.1:{port}/essai"),
                method: "POST".into(),
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: Some(b"x".to_vec()),
                timeout: Duration::from_secs(5),
            },
        );
        let (_, out) = wait(&net);
        let Outcome::Http {
            status,
            body,
            headers,
            error,
        } = out
        else {
            panic!("{out:?}")
        };
        assert_eq!((status, body.as_slice(), error), (201, &b"ok"[..], None));
        assert_eq!(headers.get("x-essai").map(String::as_str), Some("1"));
    }

    #[test]
    fn refused_connections_are_reported() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let net = Net::new();
        net.start(
            1,
            Job::Http {
                url: format!("http://127.0.0.1:{port}/"),
                method: "GET".into(),
                headers: vec![],
                body: None,
                timeout: Duration::from_secs(5),
            },
        );
        let (_, out) = wait(&net);
        assert!(
            matches!(
                &out,
                Outcome::Http {
                    status: 0,
                    error: Some(_),
                    ..
                }
            ),
            "{out:?}"
        );
    }

    /// Answers each connection with `answer(request head)`, until dropped.
    /// Answers each connection once, then closes it: every answer must say
    /// `Connection: close`, or the client may send its next request (a
    /// redirect) on the closed connection and fail now and then.
    fn http_server(answer: impl Fn(&str) -> Vec<u8> + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                let _ = s.write_all(&answer(&String::from_utf8_lossy(&head)));
            }
        });
        port
    }

    fn http_get(url: &str, headers: &[(&str, &str)]) -> Outcome {
        http(
            url,
            "GET",
            &headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>(),
            None,
            Duration::from_secs(5),
        )
    }

    /// A redirect keeps the script's headers within the origin only.
    #[test]
    fn redirects_keep_headers_within_their_origin() {
        let has_key = |head: &str| head.to_ascii_lowercase().contains("x-api-key: s3cret");
        let other = http_server(move |head| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{}",
                u8::from(has_key(head))
            )
            .into_bytes()
        });
        let first = http_server(move |head| {
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            match path.as_str() {
                "/ici" => "HTTP/1.1 302 Found\r\nLocation: /la\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                "/ailleurs" => format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                _ => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{}",
                    u8::from(has_key(head))
                ),
            }
            .into_bytes()
        });
        let key = [("X-API-Key", "s3cret")];
        let body = |o: Outcome| match o {
            Outcome::Http {
                status: 200, body, ..
            } => body,
            o => panic!("{o:?}"),
        };
        assert_eq!(
            body(http_get(&format!("http://127.0.0.1:{first}/ici"), &key)),
            b"1"
        );
        assert_eq!(
            body(http_get(
                &format!("http://127.0.0.1:{first}/ailleurs"),
                &key
            )),
            b"0"
        );
    }

    /// A redirect is followed to the exact path it gives.
    #[test]
    fn redirects_keep_the_exact_path() {
        let port = http_server(|head| {
            let path = head.split_whitespace().nth(1).unwrap_or_default();
            match path {
                "/api/items?page=1" => {
                    "HTTP/1.1 302 Found\r\nLocation: ?page=2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "/api/items?page=2" => {
                    "HTTP/1.1 302 Found\r\nLocation: /a//b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                _ => format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{path}",
                    path.len()
                ),
            }
            .into_bytes()
        });
        let out = http_get(&format!("http://127.0.0.1:{port}/api/items?page=1"), &[]);
        let Outcome::Http {
            status: 200, body, ..
        } = out
        else {
            panic!("{out:?}")
        };
        assert_eq!(String::from_utf8_lossy(&body), "/a//b");
    }

    #[test]
    fn redirects_never_leave_https() {
        let u = |s: &str| s.parse::<Uri>().unwrap();
        assert!(redirect(&u("https://a.org/x"), &u("http://a.org/y")).is_err());
        assert!(redirect(&u("HTTPS://a.org/x"), &u("http://b.org/y")).is_err());
        assert_eq!(
            redirect(&u("https://a.org/x"), &u("https://a.org:443/y")),
            Ok(true)
        );
        assert_eq!(
            redirect(&u("http://a.org/x"), &u("https://a.org/y")),
            Ok(false)
        );
        assert_eq!(
            redirect(&u("http://a.org/x"), &u("http://a.org:8080/")),
            Ok(false)
        );
        assert_eq!(
            redirect(&u("http://A.org/x"), &u("http://a.org:80/z")),
            Ok(true)
        );
    }

    /// Bodies are bytes, both ways: nothing is lost to UTF-8.
    #[test]
    fn bodies_keep_their_bytes() {
        let raw: &[u8] = &[0xff, 0x00, 0xfe, b'a'];
        let port = http_server(move |_| {
            let mut r =
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n".to_vec();
            r.extend_from_slice(&[0xff, 0x00, 0xfe, b'a']);
            r
        });
        let Outcome::Http { body, .. } = http_get(&format!("http://127.0.0.1:{port}/"), &[]) else {
            panic!()
        };
        assert_eq!(body, raw);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap();
            s.write_all(&got).unwrap();
        });
        let out = tcp("127.0.0.1", port, raw, Duration::from_secs(5));
        assert_eq!(
            out,
            Outcome::Tcp {
                data: raw.to_vec(),
                error: None
            }
        );
    }

    /// A server that keeps sending a little does not hold the exchange past
    /// its delay: what came is returned, with an error.
    #[test]
    fn tcp_has_one_deadline_for_the_whole_exchange() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            while s.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t0 = Instant::now();
        let Outcome::Tcp { data, error } = tcp("127.0.0.1", port, b"", Duration::from_millis(400))
        else {
            panic!()
        };
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(!data.is_empty() && data.iter().all(|b| *b == b'x'));
        assert!(error.is_some_and(|e| e.contains("délai")));
    }

    /// A bare connection succeeds as soon as the server takes it, even one
    /// that then never answers nor closes, and fails where nothing listens.
    #[test]
    fn connect_only_takes_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            // Held open, silent, until the test ends.
            let _ = rx.recv();
            drop(s);
        });
        let t0 = Instant::now();
        let out = connect("127.0.0.1", port, Duration::from_secs(5));
        assert_eq!(
            out,
            Outcome::Tcp {
                data: Vec::new(),
                error: None
            }
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let _ = tx.send(());
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let Outcome::Tcp { error, .. } = connect("127.0.0.1", port, Duration::from_secs(5)) else {
            panic!()
        };
        assert!(error.is_some_and(|e| e.starts_with(&format!("127.0.0.1:{port} : "))));
    }

    /// Needs the Internet: Cloudflare's trace page reports the TLS version and the
    /// key exchange it saw.
    #[test]
    #[ignore]
    fn real_https_uses_tls_1_3_and_the_hybrid_exchange() {
        let net = Net::new();
        net.start(
            1,
            Job::Http {
                url: "https://www.cloudflare.com/cdn-cgi/trace".into(),
                method: "GET".into(),
                headers: vec![],
                body: None,
                timeout: Duration::from_secs(10),
            },
        );
        let (_, out) = wait(&net);
        let Outcome::Http { status, body, .. } = out else {
            panic!()
        };
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("tls=TLSv1.3"), "{body}");
        assert!(body.contains("kex=X25519MLKEM768"), "{body}");
    }
}
