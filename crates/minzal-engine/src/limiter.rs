//! Speed limits, shared by any number of connections and changeable at any time.

use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// A token bucket. Cloning gives another handle to the same bucket.
#[derive(Debug, Clone)]
pub struct Limiter(Arc<Mutex<Bucket>>);

#[derive(Debug)]
struct Bucket {
    /// Bytes per second. 0 means unlimited.
    rate: u64,
    /// May go negative: that is time the callers still have to wait.
    tokens: f64,
    updated: Instant,
}

/// Bursts are capped at this many seconds of traffic.
const BURST: f64 = 0.1;
/// Longest single sleep, so that a raised limit takes effect quickly.
const MAX_SLEEP: f64 = 0.25;

impl Limiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self(Arc::new(Mutex::new(Bucket { rate: bytes_per_sec, tokens: 0.0, updated: Instant::now() })))
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        let mut b = self.0.lock();
        b.refill();
        b.rate = bytes_per_sec;
        // Debt built up at the old rate must not be paid at the new one.
        b.tokens = b.tokens.max(0.0).min(bytes_per_sec as f64 * BURST);
    }

    pub fn rate(&self) -> u64 {
        self.0.lock().rate
    }

    /// Accounts for bytes that something else already moved. Whoever takes next
    /// waits for them.
    pub fn charge(&self, n: u64) {
        let mut b = self.0.lock();
        if b.rate > 0 {
            b.refill();
            // At most a few seconds of debt, or one burst would block the rest
            // for a long time.
            b.tokens = (b.tokens - n as f64).max(-3.0 * b.rate as f64);
        }
    }

    /// Accounts for `n` bytes, waiting as long as the limit requires.
    pub async fn take(&self, n: u64) {
        {
            let mut b = self.0.lock();
            if b.rate == 0 {
                return;
            }
            b.refill();
            b.tokens -= n as f64;
        }
        loop {
            let wait = {
                let mut b = self.0.lock();
                b.refill();
                if b.rate == 0 || b.tokens >= 0.0 {
                    return;
                }
                -b.tokens / b.rate as f64
            };
            tokio::time::sleep(Duration::from_secs_f64(wait.clamp(0.001, MAX_SLEEP))).await;
        }
    }
}

impl Bucket {
    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = (now - self.updated).as_secs_f64();
        self.updated = now;
        let rate = self.rate as f64;
        self.tokens = (self.tokens + elapsed * rate).min(rate * BURST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn many_connections_together_respect_the_limit() {
        let limiter = Limiter::new(1_000_000);
        let start = Instant::now();
        let tasks: Vec<_> = (0..10)
            .map(|_| {
                let l = limiter.clone();
                tokio::spawn(async move {
                    for _ in 0..50 {
                        l.take(10_000).await;
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        let secs = start.elapsed().as_secs_f64();
        assert!((4.6..5.5).contains(&secs), "5 MB at 1 MB/s took {secs}s");
    }

    #[tokio::test(start_paused = true)]
    async fn removing_the_limit_releases_waiters() {
        let limiter = Limiter::new(1000);
        let l = limiter.clone();
        let waiter = tokio::spawn(async move { l.take(1_000_000).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        limiter.set_rate(0);
        tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
    }
}
