//! A small HTTP server that misbehaves on request.

#![allow(dead_code)]

use minzal_engine::*;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

/// How a server says that there are too many connections.
#[derive(Clone, Copy)]
pub enum TurnAway {
    Busy,
    Forbidden,
    HangUp,
}

pub struct Behavior {
    pub ranges: bool,
    pub send_length: bool,
    /// Bytes per second for each connection. 0 means no limit.
    pub rate: u64,
    /// Requests answered in ten seconds. More are told to wait that long.
    pub allowance: usize,
    pub latency: Duration,
    /// More simultaneous connections than this are turned away.
    pub max_connections: usize,
    pub turn_away: TurnAway,
    /// Close the connection after this many bytes of a body.
    pub drop_after: u64,
    /// The second connection goes silent after a few bytes, once.
    pub stall_one: bool,
    /// Answer with a different position than asked, this many times.
    pub wrong_ranges: usize,
    /// Never send more than this much per request.
    pub cap: u64,
    pub basic_auth: Option<&'static str>,
    pub digest: bool,
    pub cookie: Option<&'static str>,
    pub disposition: Option<&'static str>,
    pub redirect_to: Mutex<Option<String>>,
    pub etag: Mutex<String>,
    /// Refuse this many requests with 500 first.
    pub errors_first: usize,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            ranges: true,
            send_length: true,
            rate: 0,
            allowance: usize::MAX,
            latency: Duration::ZERO,
            max_connections: usize::MAX,
            turn_away: TurnAway::Busy,
            drop_after: u64::MAX,
            stall_one: false,
            wrong_ranges: 0,
            cap: u64::MAX,
            basic_auth: None,
            digest: false,
            cookie: None,
            disposition: None,
            redirect_to: Mutex::new(None),
            etag: Mutex::new("v1".into()),
            errors_first: 0,
        }
    }
}

pub struct Server {
    pub behavior: Behavior,
    pub data: Vec<u8>,
    pub url: Url,
    pub open: AtomicUsize,
    pub peak: AtomicUsize,
    pub connections: AtomicUsize,
    pub requests: AtomicUsize,
    pub sent: AtomicU64,
    pub stalled: AtomicBool,
    /// Nobody gets through, and all connections break.
    pub down: AtomicBool,
    recent: Mutex<Vec<std::time::Instant>>,
    /// Header lines received, in lower case.
    pub seen_headers: Mutex<HashSet<String>>,
}

pub fn pattern(len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

impl Server {
    pub async fn start(len: usize, behavior: Behavior) -> Arc<Self> {
        Self::with_data(pattern(len), behavior).await
    }

    pub async fn with_data(data: Vec<u8>, behavior: Behavior) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.bin", listener.local_addr().unwrap()).parse().unwrap();
        let server = Arc::new(Server {
            behavior,
            data,
            url,
            open: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            connections: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
            sent: AtomicU64::new(0),
            stalled: AtomicBool::new(false),
            down: AtomicBool::new(false),
            recent: Mutex::default(),
            seen_headers: Mutex::default(),
        });
        let s = server.clone();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                let s = s.clone();
                tokio::spawn(async move {
                    let id = s.connections.fetch_add(1, SeqCst);
                    let now = s.open.fetch_add(1, SeqCst) + 1;
                    s.peak.fetch_max(now, SeqCst);
                    let _ = s.serve(sock, id, now).await;
                    s.open.fetch_sub(1, SeqCst);
                });
            }
        });
        server
    }

    async fn serve(&self, sock: TcpStream, id: usize, open_now: usize) -> std::io::Result<()> {
        sock.set_nodelay(true)?;
        let b = &self.behavior;
        let mut sock = BufReader::new(sock);
        loop {
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                if sock.read_line(&mut line).await? == 0 {
                    return Ok(());
                }
                if line.trim().is_empty() {
                    break;
                }
                head.push(line.trim().to_string());
            }
            if self.down.load(SeqCst) {
                return Ok(());
            }
            let n = self.requests.fetch_add(1, SeqCst);
            self.seen_headers.lock().extend(head.iter().map(|h| h.to_ascii_lowercase()));
            let header = |name: &str| {
                head.iter().skip(1).find_map(|h| {
                    let (k, v) = h.split_once(':')?;
                    k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                })
            };
            tokio::time::sleep(b.latency).await;

            let mut simple = async |status: &str, extra: String| {
                sock.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n{extra}\r\n").as_bytes()).await
            };
            if n < b.errors_first {
                simple("500 Oops", String::new()).await?;
                continue;
            }
            if open_now > b.max_connections {
                let status = match b.turn_away {
                    TurnAway::Busy => "503 Busy",
                    TurnAway::Forbidden => "403 Forbidden",
                    TurnAway::HangUp => return Ok(()),
                };
                simple(status, "Connection: close\r\n".into()).await?;
                return Ok(());
            }
            let is_too_much = {
                let mut recent = self.recent.lock();
                recent.retain(|t| t.elapsed() < Duration::from_secs(10));
                recent.push(std::time::Instant::now());
                recent.len() > b.allowance
            };
            if is_too_much {
                simple("429 Too Many", "Retry-After: 10\r\n".into()).await?;
                continue;
            }
            let redirect = b.redirect_to.lock().clone();
            if let Some(to) = redirect {
                simple("302 Found", format!("Location: {to}\r\n")).await?;
                continue;
            }
            if let Some(expect) = b.basic_auth
                && header("authorization").as_deref() != Some(expect)
            {
                simple("401 No", "WWW-Authenticate: Basic realm=\"x\"\r\n".into()).await?;
                continue;
            }
            if b.digest && !header("authorization").is_some_and(|a| a.starts_with("Digest") && a.contains("response=")) {
                simple("401 No", "WWW-Authenticate: Digest realm=\"x\", nonce=\"abc\", qop=\"auth\"\r\n".into()).await?;
                continue;
            }
            if let Some(expect) = b.cookie
                && !header("cookie").is_some_and(|c| c.contains(expect))
            {
                simple("403 No cookie", String::new()).await?;
                continue;
            }

            let len = self.data.len() as u64;
            let range = header("range").filter(|_| b.ranges).and_then(|v| {
                let (a, z) = v.strip_prefix("bytes=")?.split_once('-')?;
                let a: u64 = a.parse().ok()?;
                let z = z.parse::<u64>().map_or(len, |z| (z + 1).min(len));
                Some(a..z.min(a.saturating_add(b.cap)))
            });
            let mut out = String::new();
            let body = match range {
                Some(r) if r.start >= len => {
                    simple("416 Range", format!("Content-Range: bytes */{len}\r\n")).await?;
                    continue;
                }
                Some(r) => {
                    let shift = u64::from(n < b.wrong_ranges);
                    out += &format!(
                        "HTTP/1.1 206 Partial\r\nContent-Range: bytes {}-{}/{len}\r\nContent-Length: {}\r\n",
                        r.start + shift, r.end - 1 + shift, r.end - r.start
                    );
                    r
                }
                None => {
                    out += "HTTP/1.1 200 OK\r\n";
                    out += &if b.send_length { format!("Content-Length: {len}\r\n") } else { "Connection: close\r\n".into() };
                    0..len
                }
            };
            if let Some(d) = b.disposition {
                out += &format!("Content-Disposition: {d}\r\n");
            }
            out += &format!("ETag: \"{}\"\r\n\r\n", b.etag.lock());
            sock.write_all(out.as_bytes()).await?;

            let mut left_before_drop = b.drop_after;
            let started = tokio::time::Instant::now();
            let mut sent = 0u64;
            for piece in self.data[body.start as usize..body.end as usize].chunks(16 * 1024) {
                if left_before_drop < piece.len() as u64 || self.down.load(SeqCst) {
                    return Ok(());
                }
                left_before_drop -= piece.len() as u64;
                if b.stall_one && id == 1 && sent > 100_000 && !self.stalled.swap(true, SeqCst) {
                    std::future::pending::<()>().await;
                }
                sock.write_all(piece).await?;
                sent += piece.len() as u64;
                self.sent.fetch_add(piece.len() as u64, SeqCst);
                if b.rate > 0 {
                    let due = Duration::from_secs_f64(sent as f64 / b.rate as f64);
                    tokio::time::sleep_until(started + due).await;
                }
            }
            if !b.send_length {
                return Ok(());
            }
        }
    }
}

/// Stores what the engine reports, as the real application would.
pub struct Recorder {
    pub path: PathBuf,
    pub meta: Mutex<Option<Meta>>,
    pub state: Mutex<Option<ResumeState>>,
}

impl Observer for Recorder {
    fn identified(&self, meta: &Meta) -> Result<PathBuf> {
        *self.meta.lock() = Some(meta.clone());
        Ok(self.path.clone())
    }
    fn checkpoint(&self, state: &ResumeState) {
        *self.state.lock() = Some(state.clone());
    }
}

pub struct Bench {
    pub dir: tempfile::TempDir,
    pub rec: Arc<Recorder>,
    pub control: Arc<Control>,
    pub net: Net,
    pub job: Job,
}

pub fn setup(url: &Url) -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let rec = Arc::new(Recorder { path: dir.path().join("out.part"), meta: Mutex::default(), state: Mutex::default() });
    Bench {
        dir,
        rec,
        control: Control::new(Limiter::unlimited(), 0),
        net: Net::new(Proxy::Direct).unwrap(),
        job: Job {
            urls: vec![url.clone()],
            options: RequestOptions::default(),
            max_connections: 16,
            max_retries: 8,
            max_request: None,
            skip: Default::default(),
            resume: None,
        },
    }
}

impl Bench {
    pub async fn run(&self) -> Result<Outcome> {
        tokio::time::timeout(
            Duration::from_secs(60),
            run(&self.net, self.job.clone(), self.rec.clone(), self.control.clone()),
        )
        .await
        .expect("the download hangs")
    }

    pub fn assert_matches(&self, data: &[u8]) {
        let got = std::fs::read(&self.rec.path).unwrap();
        assert_eq!(got.len(), data.len(), "wrong length");
        assert!(got == data, "wrong content");
    }
}
