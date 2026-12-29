//! usage: netsim LISTEN UPSTREAM RTT_MS PER_CONN_MBIT TOTAL_MBIT [UNEVEN]
//!
//! Relays TCP and imitates, for every connection:
//! * the round trip, including the one spent on opening the connection
//! * slow start: 14 KB in the first round trip, then doubling
//! * a speed limit per connection, and one shared by all (0 = none)
//! * with UNEVEN=1, connections that differ in speed: 100%, 60%, 30%, 10%

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Instant, sleep_until};

const MBIT: f64 = 1e6 / 8.0;
/// A sleep may end this much late, and the time lost is made up afterwards.
/// Without this a coarse timer lowers every rate.
const CATCH_UP: Duration = Duration::from_millis(20);

/// Hands out moments at which bytes may leave, at a fixed rate.
struct Pipe {
    rate: f64,
    free_at: Instant,
}

impl Pipe {
    fn new(rate: f64) -> Self {
        Self { rate, free_at: Instant::now() }
    }
    fn reserve(&mut self, bytes: usize) -> Instant {
        let now = Instant::now();
        if self.rate <= 0.0 {
            return now;
        }
        self.free_at = self.free_at.max(now.checked_sub(CATCH_UP).unwrap_or(now)) + Duration::from_secs_f64(bytes as f64 / self.rate);
        self.free_at
    }
}

/// Windows wakes sleepers only every 16 ms unless asked for better, and that is
/// too coarse to imitate a line.
#[cfg(windows)]
fn precise_timers() {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(milliseconds: u32) -> u32;
    }
    // Windows 11 ignores that wish from programs without a visible window,
    // unless they opt out: ProcessPowerThrottling (4), IGNORE_TIMER_RESOLUTION (4), off.
    #[repr(C)]
    struct Throttling {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessInformation(process: isize, class: i32, info: *const Throttling, size: u32) -> i32;
    }
    let honour = Throttling { version: 1, control_mask: 4, state_mask: 0 };
    // SAFETY: the calls only read the structure, which outlives them.
    unsafe {
        SetProcessInformation(GetCurrentProcess(), 4, &honour, size_of::<Throttling>() as u32);
        timeBeginPeriod(1);
    }
}

#[tokio::main]
async fn main() {
    #[cfg(windows)]
    precise_timers();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize| a.get(i).map_or(0.0, |s: &String| s.parse::<f64>().expect("a number"));
    let (rtt, per_conn, total, uneven) =
        (Duration::from_secs_f64(num(2) / 1000.0), num(3) * MBIT, num(4) * MBIT, num(5) > 0.0);
    let listener = TcpListener::bind(&a[0]).await.expect("bind");
    let shared = Arc::new(Mutex::new(Pipe::new(total)));
    let count = AtomicUsize::new(0);
    loop {
        let Ok((client, _)) = listener.accept().await else { continue };
        let factor = if uneven { [1.0, 0.6, 0.3, 0.1][count.fetch_add(1, Relaxed) % 4] } else { 1.0 };
        let upstream = a[1].clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = client.set_nodelay(true);
            let Ok(server) = TcpStream::connect(upstream).await else { return };
            let _ = server.set_nodelay(true);
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            // The extra round trip stands for the TCP handshake.
            let up = relay(cr, sw, rtt / 2, rtt, None, Pipe::new(0.0), None);
            let down = relay(sr, cw, rtt / 2, Duration::ZERO, Some(rtt), Pipe::new(per_conn * factor), Some(shared));
            tokio::join!(up, down);
        });
    }
}

/// Even a sleep that is already over costs a tick of the timer, which would cap
/// the speed of each connection.
async fn wait_until(at: Instant) {
    if at > Instant::now() {
        sleep_until(at).await;
    }
}

async fn relay(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
    extra_first: Duration,
    slow_start: Option<Duration>,
    mut own: Pipe,
    shared: Option<Arc<Mutex<Pipe>>>,
) {
    let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(4096);
    let send = async move {
        while let Some((at, data)) = rx.recv().await {
            wait_until(at).await;
            if to.write_all(&data).await.is_err() {
                return;
            }
        }
    };
    let read = async {
        let tx = tx;
        let mut buf = vec![0; 16 * 1024];
        let mut extra = extra_first;
        let (mut window, mut used, mut round) = (14_600usize, 0usize, Instant::now());
        while let Ok(n) = from.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if let Some(rtt) = slow_start.filter(|r| !r.is_zero() && window < 1 << 26) {
                if used == 0 {
                    round = Instant::now();
                }
                used += n;
                if used >= window {
                    sleep_until(round + rtt).await;
                    window *= 2;
                    used = 0;
                }
            }
            let mut at = own.reserve(n);
            if let Some(s) = &shared {
                at = at.max(s.lock().await.reserve(n));
            }
            wait_until(at).await;
            if tx.send((at + delay + extra, buf[..n].to_vec())).await.is_err() {
                return;
            }
            extra = Duration::ZERO;
        }
    };
    tokio::pin!(read, send);
    // If the receiver goes away first, stop reading as well.
    tokio::select! {
        _ = &mut read => send.await,
        _ = &mut send => {}
    }
}
