//! Opens a byte range of a remote file, whatever the protocol.

use crate::error::{Error, Result};
use crate::net::Net;
use crate::{Credentials, ftp, naming};
use bytes::Bytes;
use parking_lot::Mutex;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

/// Our own name. Some servers cut off a program that claims to be a browser
/// but does not behave like one. Downloads from the browser extension bring
/// the browser's name with them.
pub const USER_AGENT: &str = concat!("Minzal/", env!("CARGO_PKG_VERSION"));

const MAX_REDIRECTS: usize = 20;

/// Tells whether two responses describe the same version of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub size: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Identity {
    /// Different machines of one site sometimes give the same file different
    /// tags, so one matching mark is enough. With no marks, size decides.
    pub fn same_file(&self, other: &Identity) -> bool {
        if let (Some(a), Some(b)) = (self.size, other.size)
            && a != b
        {
            return false;
        }
        let tag = both(&self.etag, &other.etag)
            .map(|(a, b)| a.trim_start_matches("W/") == b.trim_start_matches("W/"));
        let date = both(&self.last_modified, &other.last_modified).map(|(a, b)| a == b);
        match (tag, date) {
            (None, None) => true,
            (a, b) => a == Some(true) || b == Some(true),
        }
    }
}

fn both<'a>(a: &'a Option<String>, b: &'a Option<String>) -> Option<(&'a str, &'a str)> {
    Some((a.as_deref()?, b.as_deref()?))
}

/// What the first response revealed about a file.
#[derive(Debug, Clone)]
pub struct Meta {
    pub identity: Identity,
    pub filename: String,
    pub content_type: Option<String>,
    /// The server can send parts of the file.
    pub resumable: bool,
    /// The address after redirects.
    pub final_url: Url,
}

/// Asks for the whole file, but as a part.
pub const EVERYTHING: Range<u64> = 0..u64::MAX;

pub struct Opened {
    pub meta: Meta,
    /// The bytes that will arrive. `None` means the whole file.
    pub range: Option<Range<u64>>,
    pub body: Body,
}

pub enum Body {
    Http(reqwest::Response),
    Raw(Box<dyn AsyncRead + Send + Unpin>),
}

impl Body {
    /// The next piece, or `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        match self {
            Body::Http(r) => Ok(r.chunk().await?),
            Body::Raw(r) => {
                let mut buf = bytes::BytesMut::with_capacity(128 * 1024);
                let n = r.read_buf(&mut buf).await.map_err(|e| Error::Network(e.to_string()))?;
                Ok((n > 0).then(|| buf.freeze()))
            }
        }
    }
}

// One for each address, so the difference in size does not matter.
#[allow(clippy::large_enum_variant)]
pub enum Source {
    Http(HttpSource),
    Ftp(ftp::FtpSource),
}

/// Everything needed to ask for a file the way the browser would have.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    /// Extra headers. `Cookie` is moved into a jar so that it only ever goes to
    /// the host it belongs to.
    pub headers: Vec<(String, String)>,
    pub user_agent: Option<String>,
    pub referrer: Option<String>,
    pub credentials: Option<Credentials>,
}

impl Source {
    pub fn new(net: &Net, url: &Url, options: &RequestOptions) -> Result<Self> {
        match url.scheme() {
            "http" | "https" => Ok(Source::Http(HttpSource::new(net, url, options)?)),
            "ftp" | "ftps" => Ok(Source::Ftp(ftp::FtpSource::new(net, url, options)?)),
            other => Err(Error::BadUrl(format!("{other} links are not supported"))),
        }
    }

    pub async fn open(&self, range: Option<Range<u64>>) -> Result<Opened> {
        match self {
            Source::Http(s) => s.open(range).await,
            Source::Ftp(s) => s.open(range).await,
        }
    }

    /// Forgets shortcuts learned earlier, such as a redirect that may have
    /// expired.
    pub fn refresh(&self) {
        if let Source::Http(s) = self {
            *s.resolved.lock() = s.url.clone();
        }
    }
}

pub struct HttpSource {
    client: Client,
    fallback: Client,
    use_fallback: AtomicBool,
    url: Url,
    /// Where redirects led. Later segments go straight there.
    resolved: Mutex<Url>,
    headers: HeaderMap,
    private_headers: HeaderMap,
    credentials: Option<Credentials>,
    digest: Mutex<Option<digest_auth::WwwAuthenticateHeader>>,
}

impl HttpSource {
    fn new(net: &Net, url: &Url, options: &RequestOptions) -> Result<Self> {
        let mut url = url.clone();
        url.set_fragment(None);
        let mut credentials = options.credentials.clone();
        if !url.username().is_empty() {
            credentials.get_or_insert(Credentials {
                user: decode(url.username()),
                password: decode(url.password().unwrap_or_default()),
            });
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }

        let jar = Arc::new(reqwest::cookie::Jar::default());
        let mut headers = HeaderMap::new();
        let mut private_headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        let agent = options.user_agent.as_deref().unwrap_or(USER_AGENT);
        for (name, value) in [("user-agent", Some(agent)), ("referer", options.referrer.as_deref())] {
            if let Some(v) = value.and_then(|v| HeaderValue::from_str(v).ok()) {
                headers.insert(HeaderName::from_static(name), v);
            }
        }
        for (name, value) in &options.headers {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else { continue };
            let Ok(val) = HeaderValue::from_str(value) else { continue };
            match name {
                header::COOKIE => {
                    for pair in value.split(';').map(str::trim).filter(|p| p.contains('=')) {
                        jar.add_cookie_str(&format!("{pair}; Path=/"), &url);
                    }
                }
                // These describe the connection or the range, which are ours.
                header::HOST
                | header::RANGE
                | header::IF_RANGE
                | header::ACCEPT_ENCODING
                | header::CONNECTION
                | header::CONTENT_LENGTH
                | header::TRANSFER_ENCODING => {}
                // Anything else may be a secret, so it stays with the site.
                _ => {
                    private_headers.insert(name, val);
                }
            }
        }
        // A compressed response has no usable byte positions.
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));

        Ok(Self {
            client: net.client(jar.clone(), false)?,
            fallback: net.client(jar, true)?,
            use_fallback: AtomicBool::new(false),
            resolved: Mutex::new(url.clone()),
            url,
            headers,
            private_headers,
            credentials,
            digest: Mutex::new(None),
        })
    }

    /// Sends the request and follows redirects. This is done here and not by
    /// the HTTP library so that private headers never reach another site.
    async fn send(&self, range: &Option<Range<u64>>) -> Result<reqwest::Response> {
        let mut target = self.resolved.lock().clone();
        for _ in 0..MAX_REDIRECTS {
            let resp = self.send_to(&target, range).await?;
            let status = resp.status();
            if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }
            let location = resp
                .headers()
                .get(header::LOCATION)
                .ok_or_else(|| Error::Protocol("a redirect to nowhere".into()))?;
            let next = target
                .join(&String::from_utf8_lossy(location.as_bytes()))
                .map_err(|e| Error::Protocol(format!("a redirect to an invalid address: {e}")))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(Error::Protocol("a redirect to something that is not a web address".into()));
            }
            target = next;
        }
        Err(Error::Protocol("too many redirects".into()))
    }

    async fn send_to(&self, target: &Url, range: &Option<Range<u64>>) -> Result<reqwest::Response> {
        let same_site = target.origin() == self.url.origin();
        let client =
            if self.use_fallback.load(Ordering::Relaxed) { &self.fallback } else { &self.client };
        let mut req = client.get(target.clone()).headers(self.headers.clone());
        if let Some(r) = range {
            let last = if r.end == u64::MAX { String::new() } else { (r.end - 1).to_string() };
            req = req.header(header::RANGE, format!("bytes={}-{last}", r.start));
        }
        if same_site {
            req = req.headers(self.private_headers.clone());
            if let Some(c) = &self.credentials {
                let answer = self.digest.lock().as_mut().map(|challenge| {
                    let mut uri = target.path().to_string();
                    if let Some(q) = target.query() {
                        uri = format!("{uri}?{q}");
                    }
                    let ctx = digest_auth::AuthContext::new(&c.user, &c.password, uri);
                    challenge.respond(&ctx).map(|a| a.to_header_string())
                });
                req = match answer {
                    Some(Ok(h)) => req.header(header::AUTHORIZATION, h),
                    Some(Err(_)) => return Err(Error::AuthRequired),
                    None => req.basic_auth(&c.user, Some(&c.password)),
                };
            }
        }
        Ok(req.send().await?)
    }

    async fn open(&self, range: Option<Range<u64>>) -> Result<Opened> {
        let mut resp = match self.send(&range).await {
            // A few servers speak only HTTP/2.
            Err(Error::Network(why)) if why.contains("HTTP/2") || why.contains("ALPN") || why.contains("NoApplicationProtocol") => {
                self.use_fallback.store(true, Ordering::Relaxed);
                self.send(&range).await?
            }
            r => r?,
        };
        if matches!(resp.status(), StatusCode::HTTP_VERSION_NOT_SUPPORTED | StatusCode::UPGRADE_REQUIRED)
            && !self.use_fallback.swap(true, Ordering::Relaxed)
        {
            resp = self.send(&range).await?;
        }
        if resp.status() == StatusCode::UNAUTHORIZED && self.credentials.is_some() {
            let challenge = resp
                .headers()
                .get_all(header::WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter(|v| v.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("digest")))
                .find_map(|v| digest_auth::parse(v).ok());
            if let Some(challenge) = challenge {
                *self.digest.lock() = Some(challenge);
                resp = self.send(&range).await?;
            }
        }
        self.interpret(resp, range)
    }

    fn interpret(&self, resp: reqwest::Response, asked: Option<Range<u64>>) -> Result<Opened> {
        let status = resp.status();
        let headers = resp.headers();
        let text = |n: HeaderName| headers.get(n).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
        let content_range = text(header::CONTENT_RANGE).and_then(|v| parse_content_range(&v));

        let (size, range) = match status {
            StatusCode::PARTIAL_CONTENT => {
                let (Some(got), total) =
                    content_range.ok_or_else(|| Error::Protocol("a part without a position".into()))?
                else {
                    return Err(Error::Protocol("a part without a position".into()));
                };
                let want = asked.clone().unwrap_or(0..u64::MAX);
                if got.start != want.start || got.end > want.end {
                    return Err(Error::Protocol(format!(
                        "asked for bytes {}-{} and got {}-{}",
                        want.start, want.end, got.start, got.end
                    )));
                }
                (total, Some(got))
            }
            StatusCode::OK => {
                let len = resp.content_length();
                // Everything was asked for, so some do not call it a part.
                let has_parts = text(header::ACCEPT_RANGES).is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
                (len, len.filter(|_| has_parts && asked == Some(EVERYTHING)).map(|l| 0..l))
            }
            StatusCode::RANGE_NOT_SATISFIABLE => match content_range {
                // Asking an empty file for its first bytes ends up here.
                Some((None, Some(0))) => (Some(0), None),
                _ => return Err(Error::Changed),
            },
            StatusCode::UNAUTHORIZED => return Err(Error::AuthRequired),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                return Err(Error::Busy {
                    retry_after: text(header::RETRY_AFTER).and_then(|v| parse_retry_after(&v)),
                });
            }
            other => return Err(Error::Status(other.as_u16())),
        };

        let final_url = resp.url().clone();
        let content_type = text(header::CONTENT_TYPE);
        let meta = Meta {
            identity: Identity {
                size,
                etag: text(header::ETAG),
                last_modified: text(header::LAST_MODIFIED),
            },
            filename: naming::choose(
                text(header::CONTENT_DISPOSITION).as_deref(),
                &final_url,
                content_type.as_deref(),
            ),
            content_type,
            resumable: status == StatusCode::PARTIAL_CONTENT,
            final_url: final_url.clone(),
        };
        *self.resolved.lock() = final_url;
        Ok(Opened { meta, range, body: Body::Http(resp) })
    }
}

fn decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// Parses `bytes 0-99/1000`, `bytes 0-99/*` and `bytes */1000`.
fn parse_content_range(v: &str) -> Option<(Option<Range<u64>>, Option<u64>)> {
    let (range, total) = v.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let total = total.trim().parse().ok();
    if range.trim() == "*" {
        return Some((None, total));
    }
    let (a, b) = range.split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    let end = b.checked_add(1)?;
    (a < end && total.is_none_or(|t| end <= t)).then_some((Some(a..end), total))
}

fn parse_retry_after(v: &str) -> Option<Duration> {
    let wait = match v.trim().parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => httpdate::parse_http_date(v).ok()?.duration_since(SystemTime::now()).ok()?,
    };
    Some(wait.min(Duration::from_secs(300)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_forms() {
        assert_eq!(parse_content_range("bytes 0-99/1000"), Some((Some(0..100), Some(1000))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((Some(5..10), None)));
        assert_eq!(parse_content_range("bytes */1000"), Some((None, Some(1000))));
        assert_eq!(parse_content_range("bytes 9-5/10"), None);
        assert_eq!(parse_content_range("bytes 0-99/50"), None);
        assert_eq!(parse_content_range(&format!("bytes 0-{}/*", u64::MAX)), None);
    }

    #[test]
    fn identity_rules() {
        let id = |size, tag: Option<&str>, date: Option<&str>| Identity {
            size,
            etag: tag.map(Into::into),
            last_modified: date.map(Into::into),
        };
        let base = id(Some(1), Some("a"), Some("d"));
        assert!(base.same_file(&id(Some(1), Some("W/a"), None)));
        assert!(base.same_file(&id(Some(1), Some("b"), Some("d"))), "another machine, same date");
        assert!(!base.same_file(&id(Some(1), Some("b"), Some("e"))));
        assert!(!base.same_file(&id(Some(2), Some("a"), Some("d"))));
        assert!(id(Some(1), None, None).same_file(&id(Some(1), None, None)));
    }
}
