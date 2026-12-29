//! Shared network set-up: TLS, name lookup and proxies.

use crate::error::{Error, Result};
use parking_lot::Mutex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rustls_platform_verifier::BuilderVerifierExt;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Proxy {
    /// Whatever the operating system is set to.
    #[default]
    System,
    Direct,
    /// `http://`, `https://`, `socks4://` or `socks5h://`, with an optional
    /// `user:password@`.
    Url(String),
}

/// Created once and shared by all transfers.
#[derive(Clone)]
pub struct Net {
    pub(crate) tls: Arc<rustls::ClientConfig>,
    resolver: Arc<SpreadResolver>,
    proxy: Proxy,
    /// How many connections each server accepted when it last refused one.
    modest: Arc<Mutex<HashMap<String, (Instant, usize)>>>,
}

/// A server that wanted fewer connections is treated gently for this long.
const REMEMBER: Duration = Duration::from_secs(6 * 3600);

impl Net {
    pub fn new(proxy: Proxy) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        // reqwest looks for a process-wide default in some paths. A second
        // install fails harmlessly.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .and_then(|b| b.with_platform_verifier())
            .map_err(|e| Error::Network(format!("TLS set-up failed: {e}")))?
            .with_no_client_auth();
        if let Proxy::Url(url) = &proxy {
            reqwest::Proxy::all(url).map_err(|e| Error::BadUrl(format!("proxy: {e}")))?;
        }
        Ok(Self { tls: Arc::new(tls), resolver: Arc::default(), proxy, modest: Arc::default() })
    }

    /// The number of connections a server is known to accept, if it refused some.
    pub(crate) fn accepts(&self, host: &str) -> Option<usize> {
        let known = self.modest.lock();
        known.get(host).filter(|(at, _)| at.elapsed() < REMEMBER).map(|(_, n)| *n)
    }

    /// Notes how many connections worked, for the next file from there.
    pub(crate) fn remember(&self, host: &str, working: usize) {
        let mut known = self.modest.lock();
        known.retain(|_, (at, _)| at.elapsed() < REMEMBER);
        known.insert(host.to_string(), (Instant::now(), working.max(1)));
    }

    /// A client for one transfer. TLS sessions and name lookups are shared
    /// between clients, connections and cookies are not.
    ///
    /// HTTP/1.1 is used on purpose: HTTP/2 would put every segment on one TCP
    /// connection, and then splitting the file gains nothing.
    pub(crate) fn client(&self, cookies: Arc<reqwest::cookie::Jar>, http2: bool) -> Result<reqwest::Client> {
        let mut tls = (*self.tls).clone();
        tls.alpn_protocols = if http2 {
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        } else {
            vec![b"http/1.1".to_vec()]
        };
        let mut b = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .dns_resolver(self.resolver.clone())
            .cookie_provider(cookies)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(20))
            .tcp_keepalive(Duration::from_secs(30))
            .referer(false);
        if !http2 {
            b = b.http1_only();
        }
        b = match &self.proxy {
            Proxy::System => b,
            Proxy::Direct => b.no_proxy(),
            Proxy::Url(u) => {
                b.proxy(reqwest::Proxy::all(u).map_err(|e| Error::BadUrl(format!("proxy: {e}")))?)
            }
        };
        Ok(b.build()?)
    }
}

/// The addresses of each name, and when they were looked up.
type Known = HashMap<String, (Instant, Vec<SocketAddr>)>;

/// Large sites answer with several addresses. Each new connection starts with
/// the next one, so segments are served by different machines and a limit or
/// slow spot on one of them matters less.
#[derive(Default)]
struct SpreadResolver {
    cache: Arc<Mutex<Known>>,
    turn: AtomicUsize,
}

const DNS_TTL: Duration = Duration::from_secs(60);

impl Resolve for SpreadResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let turn = self.turn.fetch_add(1, Ordering::Relaxed);
        let cache = self.cache.clone();
        Box::pin(async move {
            let hit = cache.lock().get(&host).filter(|(at, _)| at.elapsed() < DNS_TTL).map(|(_, a)| a.clone());
            let addrs = match hit {
                Some(a) => a,
                None => {
                    let found: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
                    let mut cache = cache.lock();
                    cache.retain(|_, (at, _)| at.elapsed() < DNS_TTL);
                    cache.insert(host, (Instant::now(), found.clone()));
                    found
                }
            };
            Ok(Box::new(rotate(addrs, turn).into_iter()) as Addrs)
        })
    }
}

/// Rotates within the address family that the system prefers and keeps the
/// other family as a fallback.
fn rotate(addrs: Vec<SocketAddr>, turn: usize) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else { return addrs };
    let v6 = first.is_ipv6();
    let (mut main, rest): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == v6);
    let n = main.len();
    main.rotate_left(turn % n);
    main.extend(rest);
    main
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_the_preferred_family_first() {
        let a: Vec<SocketAddr> =
            ["1.1.1.1:0", "[::1]:0", "2.2.2.2:0"].iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(rotate(a.clone(), 0)[0], a[0]);
        assert_eq!(rotate(a.clone(), 1)[0], a[2]);
        assert!(rotate(a, 1)[2].is_ipv6());
    }
}
