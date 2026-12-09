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
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs;

/// Requests in flight, all keys together.
pub(crate) const MAX_IN_FLIGHT: usize = 16;
/// Requests in flight for one key.
pub(crate) const MAX_PER_KEY: usize = 2;
/// Largest answer kept; the rest is cut.
pub(crate) const MAX_BODY: u64 = 1 << 20;
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const METHODS: [&str; 6] = ["GET", "POST", "PUT", "DELETE", "HEAD", "PATCH"];

/// What a script asked for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Job {
    Http {
        url: String,
        method: String,
        headers: Vec<(String, String)>,
        body: Option<String>,
        timeout: Duration,
    },
    Tcp {
        host: String,
        port: u16,
        data: String,
    },
}

/// The answer handed to the callback.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Http {
        /// 0 when there is no answer at all.
        status: u16,
        body: String,
        headers: BTreeMap<String, String>,
        error: Option<String>,
    },
    Tcp {
        data: String,
        error: Option<String>,
    },
}

impl Outcome {
    pub(crate) fn failed(job: &Job, error: String) -> Self {
        match job {
            Job::Http { .. } => Outcome::Http {
                status: 0,
                body: String::new(),
                headers: BTreeMap::new(),
                error: Some(error),
            },
            Job::Tcp { .. } => Outcome::Tcp {
                data: String::new(),
                error: Some(error),
            },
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
        Job::Tcp { host, port, data } => tcp(host, *port, data),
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
            .max_redirects(5)
            .user_agent(concat!("deckoder/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(MAX_TIMEOUT))
            .build()
            .new_agent()
    })
}

fn http(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
) -> Outcome {
    let fail = |error: String| Outcome::Http {
        status: 0,
        body: String::new(),
        headers: BTreeMap::new(),
        error: Some(error),
    };
    let mut req = ureq::http::Request::builder().method(method).uri(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let req = match req.body(body.unwrap_or_default().to_owned()) {
        Ok(r) => r,
        Err(e) => return fail(format!("requête invalide : {e}")),
    };
    let agent = agent();
    let req = agent
        .configure_request(req)
        .timeout_global(Some(timeout))
        .build();
    let mut resp = match agent.run(req) {
        Ok(r) => r,
        Err(e) => return fail(e.to_string()),
    };
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let (body, error) = match resp.body_mut().with_config().limit(MAX_BODY).read_to_vec() {
        Ok(b) => (String::from_utf8_lossy(&b).into_owned(), None),
        Err(e) => (String::new(), Some(e.to_string())),
    };
    Outcome::Http {
        status,
        body,
        headers,
        error,
    }
}

/// Connects, sends `data`, closes the sending side and reads until the server
/// closes, [`MAX_BODY`] or [`TCP_TIMEOUT`].
fn tcp(host: &str, port: u16, data: &str) -> Outcome {
    let result = (|| -> std::io::Result<(Vec<u8>, Option<String>)> {
        let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
        let mut last = None;
        let mut stream = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, TCP_TIMEOUT) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let mut stream = match stream {
            Some(s) => s,
            None => {
                return Err(last.unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "adresse introuvable")
                }));
            }
        };
        stream.set_read_timeout(Some(TCP_TIMEOUT))?;
        stream.set_write_timeout(Some(TCP_TIMEOUT))?;
        stream.write_all(data.as_bytes())?;
        let _ = stream.shutdown(Shutdown::Write);
        let mut out = Vec::new();
        match stream.take(MAX_BODY).read_to_end(&mut out) {
            Ok(_) => Ok((out, None)),
            // What came before the delay is still an answer.
            Err(e) if !out.is_empty() => Ok((out, Some(e.to_string()))),
            Err(e) => Err(e),
        }
    })();
    match result {
        Ok((data, error)) => Outcome::Tcp {
            data: String::from_utf8_lossy(&data).into_owned(),
            error,
        },
        Err(e) => Outcome::Tcp {
            data: String::new(),
            error: Some(format!("{host}:{port} : {e}")),
        },
    }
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
                data: "bonjour".into(),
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
                body: Some("x".into()),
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
        assert_eq!((status, body.as_str(), error), (201, "ok", None));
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
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("tls=TLSv1.3"), "{body}");
        assert!(body.contains("kex=X25519MLKEM768"), "{body}");
    }
}
