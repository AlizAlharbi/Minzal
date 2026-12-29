//! Encodes a real encrypted stream with ffmpeg, serves it and compares.

mod common;

use common::setup;
use minzal_engine::*;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves a folder, one request per connection.
async fn serve(dir: std::path::PathBuf) -> url::Url {
    watched(dir).await.0
}

/// The same, with a list of what was asked for. Never answers for `hangs`.
async fn watched(dir: std::path::PathBuf) -> (url::Url, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap()).parse().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let (dir, seen) = (dir.clone(), seen.clone());
            tokio::spawn(async move {
                let mut buf = vec![0; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let name = head.split(' ').nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                seen.lock().unwrap().push(name.clone());
                if name.starts_with("hangs") {
                    return std::future::pending().await;
                }
                let data = std::fs::read(dir.join(name)).unwrap_or_default();
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", data.len()).as_bytes()).await;
                let _ = s.write_all(&data).await;
            });
        }
    });
    (url, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_stream_is_joined_into_a_playable_video() {
    let dir = tempfile::tempdir().unwrap();
    let p = |n: &str| dir.path().join(n);
    std::fs::write(p("key"), [7u8; 16]).unwrap();
    std::fs::write(p("info"), format!("key\n{}\n", p("key").display())).unwrap();
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=duration=8:size=320x180:rate=25", "-g", "25"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-hls_time", "1", "-hls_list_size", "0"])
        .arg("-hls_key_info_file").arg(p("info")).arg(p("v.m3u8"))
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped: ffmpeg is not available");
        return;
    }
    let base = serve(dir.path().to_path_buf()).await;
    let b = setup(&base);
    let url = base.join("v.m3u8").unwrap();
    let work = dir.path().join("work");
    let video = hls::run(&b.net, &url, &b.job.options, None, &work, &b.control).await.unwrap();
    assert_eq!(video.extension, "ts");
    let frames = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .arg(&video.path)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&frames.stdout).lines().next(), Some("200"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_during_the_sound_keeps_the_picture() {
    let dir = tempfile::tempdir().unwrap();
    let put = |n: &str, t: &str| std::fs::write(dir.path().join(n), t).unwrap();
    put("all.m3u8", "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"s\",URI=\"sound.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"s\"\npicture.m3u8\n");
    put("picture.m3u8", "#EXTM3U\n#EXTINF:4,\np1\n#EXTINF:4,\np2\n#EXT-X-ENDLIST\n");
    put("sound.m3u8", "#EXTM3U\n#EXTINF:4,\nhangs\n#EXT-X-ENDLIST\n");
    put("p1", "one ");
    put("p2", "two");
    let (base, asked) = watched(dir.path().to_path_buf()).await;
    let (url, work) = (base.join("all.m3u8").unwrap(), dir.path().join("work"));
    let b = setup(&base);
    let stop = async {
        while !asked.lock().unwrap().contains(&"hangs".to_string()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        b.control.cancel.cancel();
    };
    let (r, ()) = tokio::join!(hls::run(&b.net, &url, &b.job.options, None, &work, &b.control), stop);
    assert!(matches!(r, Err(Error::Cancelled)));

    put("sound.m3u8", "#EXTM3U\n#EXTINF:4,\ns1\n#EXT-X-ENDLIST\n");
    put("s1", "sound");
    let b = setup(&base);
    let video = hls::run(&b.net, &url, &b.job.options, None, &work, &b.control).await.unwrap();
    assert_eq!(std::fs::read(&video.path).unwrap(), b"one two");
    assert_eq!(std::fs::read(video.audio.unwrap()).unwrap(), b"sound");
    assert_eq!(asked.lock().unwrap().iter().filter(|n| *n == "p1").count(), 1, "the picture was downloaded twice");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_server_does_not_hold_up_a_pause() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve(dir.path().to_path_buf()).await;
    let b = setup(&base);
    let began = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        b.control.cancel.cancel();
    };
    let url = base.join("hangs.m3u8").unwrap();
    let (r, ()) = tokio::join!(hls::run(&b.net, &url, &b.job.options, None, dir.path(), &b.control), stop);
    assert!(matches!(r, Err(Error::Cancelled)));
    assert!(began.elapsed() < Duration::from_secs(5));
}
