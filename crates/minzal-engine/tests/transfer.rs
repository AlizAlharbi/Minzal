mod common;

use common::*;
use minzal_engine::*;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

const MB: usize = 1024 * 1024;

/// A server that allows few connections. Data is slow to start, so all the
/// others are turned away before the first byte arrives.
fn strict(allowed: usize, how: TurnAway) -> Behavior {
    Behavior { max_connections: allowed, turn_away: how, latency: Duration::from_millis(150), rate: 8_000_000, ..Default::default() }
}

/// Every one of these must still produce a perfect file.
macro_rules! survives {
    ($($name:ident: $len:expr, $behavior:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let server = Server::start($len, $behavior).await;
            let mut b = setup(&server.url);
            b.job.max_connections = 32;
            let done = b.run().await.unwrap();
            assert_eq!(done.size, $len as u64);
            b.assert_matches(&server.data);
        }
    )*};
}

survives! {
    a_normal_server: 60 * MB + 123, Behavior::default();
    a_tiny_file: 1, Behavior::default();
    an_empty_file: 0, Behavior::default();
    a_file_of_exactly_one_opening: 4 * MB, Behavior::default();
    no_support_for_parts: 9 * MB, Behavior { ranges: false, ..Default::default() };
    unknown_length: 9 * MB, Behavior { ranges: false, send_length: false, ..Default::default() };
    connections_that_keep_dropping: 30 * MB, Behavior { drop_after: 1_500_000, ..Default::default() };
    only_two_connections_allowed: 20 * MB, Behavior { max_connections: 2, rate: 8_000_000, ..Default::default() };
    one_connection_allowed: 80 * MB, strict(1, TurnAway::Busy);
    two_allowed_and_the_rest_forbidden: 80 * MB, strict(2, TurnAway::Forbidden);
    three_allowed_and_the_rest_hung_up_on: 80 * MB, strict(3, TurnAway::HangUp);
    a_cap_on_the_length_of_a_part: 20 * MB, Behavior { cap: 700_000, ..Default::default() };
    wrong_positions_at_first: 12 * MB, Behavior { wrong_ranges: 3, ..Default::default() };
    errors_at_first: 12 * MB, Behavior { errors_first: 3, ..Default::default() };
    a_slow_first_byte: 12 * MB, Behavior { latency: Duration::from_millis(400), ..Default::default() };
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_connection_does_not_hold_up_the_rest() {
    let server = Server::start(40 * MB, Behavior { stall_one: true, rate: 10_000_000, ..Default::default() }).await;
    let b = setup(&server.url);
    let start = Instant::now();
    b.run().await.unwrap();
    b.assert_matches(&server.data);
    assert!(server.stalled.load(SeqCst), "the test did not stall anything");
    assert!(start.elapsed() < Duration::from_secs(12), "waited for the silent connection: {:?}", start.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn more_connections_are_used_when_each_one_is_slow() {
    let server = Server::start(60 * MB, Behavior { rate: 1_000_000, ..Default::default() }).await;
    let mut b = setup(&server.url);
    b.job.max_connections = 32;
    let start = Instant::now();
    b.run().await.unwrap();
    b.assert_matches(&server.data);
    // One connection would need 63 s and eight would need 8 s.
    assert!(start.elapsed() < Duration::from_millis(6000), "{:?}", start.elapsed());
    assert!(server.peak.load(SeqCst) > 16);
}

#[tokio::test(flavor = "multi_thread")]
async fn almost_nothing_is_downloaded_twice() {
    let server = Server::start(100 * MB, Behavior { rate: 20_000_000, ..Default::default() }).await;
    let b = setup(&server.url);
    b.run().await.unwrap();
    let extra = server.sent.load(SeqCst) - (100 * MB) as u64;
    assert!(extra < 12 * MB as u64, "{extra} bytes were wasted");
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_and_resuming_continues_where_it_stopped() {
    let server = Server::start(40 * MB, Behavior { rate: 2_000_000, ..Default::default() }).await;
    let mut b = setup(&server.url);
    let c = b.control.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        c.cancel.cancel();
    });
    assert!(matches!(b.run().await, Err(Error::Cancelled)));

    let state = b.rec.state.lock().clone().unwrap();
    let kept = state.done.len();
    assert!(kept > 5 * MB as u64, "only {kept} bytes kept");
    // Every byte that is claimed must be right.
    let file = std::fs::read(&b.rec.path).unwrap();
    for r in state.done.iter() {
        let r = r.start as usize..r.end as usize;
        assert!(file[r.clone()] == server.data[r]);
    }

    let before = server.sent.load(SeqCst);
    b.job.resume = Some(state);
    b.control = Control::new(Limiter::unlimited(), 0);
    b.run().await.unwrap();
    b.assert_matches(&server.data);
    let second = server.sent.load(SeqCst) - before;
    assert!(second < (40 * MB) as u64 - kept + 6 * MB as u64, "resuming fetched {second} bytes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_file_is_never_mixed_with_the_old_one() {
    let server = Server::start(20 * MB, Behavior { rate: 2_000_000, ..Default::default() }).await;
    let mut b = setup(&server.url);
    let c = b.control.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        c.cancel.cancel();
    });
    let _ = b.run().await;
    *server.behavior.etag.lock() = "v2".into();
    b.job.resume = b.rec.state.lock().clone();
    b.control = Control::new(Limiter::unlimited(), 0);
    assert!(matches!(b.run().await, Err(Error::Changed)));
}

#[tokio::test(flavor = "multi_thread")]
async fn speed_limit_is_respected() {
    let server = Server::start(6 * MB, Behavior::default()).await;
    let b = setup(&server.url);
    b.control.global.set_rate(2 * MB as u64);
    let start = Instant::now();
    b.run().await.unwrap();
    b.assert_matches(&server.data);
    let t = start.elapsed().as_secs_f64();
    assert!((2.6..4.0).contains(&t), "6 MB at 2 MB/s took {t:.1}s");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_mirror_is_dropped() {
    let good = Server::start(20 * MB, Behavior::default()).await;
    let other = Server::start(20 * MB, Behavior { etag: parking_lot::Mutex::new("other".into()), ..Default::default() }).await;
    // Same size check: a mirror with a different file is not used.
    let wrong = Server::start(19 * MB, Behavior::default()).await;
    let mut b = setup(&"http://127.0.0.1:1/file.bin".parse().unwrap());
    b.job.urls.extend([good.url.clone(), other.url.clone(), wrong.url.clone()]);
    b.job.max_retries = 30;
    b.run().await.unwrap();
    // Whichever answered first decides which file it is.
    let size = std::fs::metadata(&b.rec.path).unwrap().len() as usize;
    b.assert_matches(if size == 20 * MB { &good.data } else { &wrong.data });
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in() {
    let basic = Server::start(MB, Behavior { basic_auth: Some("Basic dTpw"), ..Default::default() }).await;
    let mut b = setup(&basic.url);
    assert!(matches!(b.run().await, Err(Error::AuthRequired)));
    b.job.options.credentials = Some(Credentials { user: "u".into(), password: "p".into() });
    b.run().await.unwrap();

    let digest = Server::start(9 * MB, Behavior { digest: true, ..Default::default() }).await;
    b.job.urls = vec![digest.url.clone()];
    b.run().await.unwrap();
    b.assert_matches(&digest.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_and_secrets_do_not_follow_a_redirect_to_another_host() {
    let target = Server::start(9 * MB, Behavior::default()).await;
    let first = Server::start(MB, Behavior { cookie: Some("sid=42"), ..Default::default() }).await;
    let mut b = setup(&first.url);
    b.job.options.headers =
        vec![("Cookie".into(), "sid=42; other=1".into()), ("X-Api-Key".into(), "secret".into())];
    b.run().await.unwrap();

    // The other server is addressed by name, which makes it a different host.
    let elsewhere = target.url.as_str().replace("127.0.0.1", "localhost");
    *first.behavior.redirect_to.lock() = Some(elsewhere);
    b.job.options.credentials = Some(Credentials { user: "u".into(), password: "p".into() });
    b.run().await.unwrap();
    b.assert_matches(&target.data);
    let seen = target.seen_headers.lock();
    for h in seen.iter() {
        assert!(!h.starts_with("cookie:") && !h.starts_with("authorization:"), "leaked {h}");
        assert!(!h.contains("secret"), "leaked {h}");
    }
}

#[tokio::test]
async fn probing_reads_the_name_and_size() {
    let server = Server::start(
        5 * MB,
        Behavior { disposition: Some("attachment; filename=\"../r\u{e9}sum\u{e9}.pdf\""), ..Default::default() },
    )
    .await;
    let b = setup(&server.url);
    let meta = probe(&b.net, &server.url, &b.job.options).await.unwrap();
    assert_eq!(meta.filename, "résumé.pdf");
    assert_eq!(meta.identity.size, Some(5 * MB as u64));
    assert!(meta.resumable);
}

#[tokio::test]
async fn a_missing_file_fails_at_once() {
    let server = Server::start(MB, Behavior { cookie: Some("never"), ..Default::default() }).await;
    let b = setup(&server.url);
    let start = Instant::now();
    assert!(matches!(b.run().await, Err(Error::Status(403))));
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refused_connections_is_treated_gently_next_time() {
    let behavior = Behavior { max_connections: 3, rate: 8_000_000, ..Default::default() };
    let server = Server::start(20 * MB, behavior).await;
    let first = setup(&server.url);
    first.run().await.unwrap();
    let tried = server.peak.swap(0, SeqCst);
    assert!(tried > 4, "the first download did not try: {tried}");
    let second = Bench { net: first.net.clone(), ..setup(&server.url) };
    second.run().await.unwrap();
    second.assert_matches(&server.data);
    // Connections that end and are replaced don't count, only those at once.
    let again = server.peak.load(SeqCst);
    assert!(again <= 4, "{again} connections at once");
}

/// As measured at OVH: every request beyond an allowance is told to wait ten
/// seconds, while one connection alone is fast.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_counts_requests_does_not_stop_the_download() {
    for allowance in [1, 2, 5, 9] {
        let behavior = Behavior { allowance, rate: 20_000_000, latency: Duration::from_millis(30), ..Default::default() };
        let server = Server::start(60 * MB, behavior).await;
        let mut b = setup(&server.url);
        b.job.max_connections = 32;
        let start = Instant::now();
        b.run().await.unwrap();
        b.assert_matches(&server.data);
        // One connection needs 3.1 s for everything.
        assert!(start.elapsed() < Duration::from_secs(5), "{allowance} allowed: {:?}", start.elapsed());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unwanted_parts_are_not_downloaded() {
    let server = Server::start(40 * MB, Behavior::default()).await;
    let mut b = setup(&server.url);
    let mb = MB as u64;
    let skip = RangeSet::from(vec![(0, 7 * mb + 5), (9 * mb, 30 * mb), (31 * mb, 39 * mb)]);
    b.job.skip = skip.clone();
    b.run().await.unwrap();
    let got = std::fs::read(&b.rec.path).unwrap();
    assert_eq!(got.len(), 40 * MB);
    for r in skip.complement(40 * mb).iter() {
        let r = r.start as usize..r.end as usize;
        assert!(got[r.clone()] == server.data[r]);
    }
    let sent = server.sent.load(SeqCst);
    assert!(sent < 6 * mb, "{sent} bytes were sent for 4 MB");
}

#[tokio::test(flavor = "multi_thread")]
async fn all_connections_come_back_after_the_line_was_down() {
    let server = Server::start(80 * MB, Behavior { rate: 700_000, ..Default::default() }).await;
    let mut b = setup(&server.url);
    b.job.max_connections = 32;
    let (s, c) = (server.clone(), b.control.clone());
    let watch = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        s.down.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        s.down.store(false, SeqCst);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        c.snapshot().connections
    });
    b.run().await.unwrap();
    b.assert_matches(&server.data);
    let after = watch.await.unwrap();
    assert!(after > 24, "only {after} connections were left");
}
