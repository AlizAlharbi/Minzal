//! usage: origin serve LISTEN      serves test files made on the spot
//!        origin check FILE SIZE   says whether a downloaded file is right
//!
//! `/anything-104857600.bin` is a file of that many bytes. The bytes depend only
//! on the position, so every address of the same size has the same content, and
//! a program that remembers addresses can be given a new one each time.
//! `/peak` tells the most connections that were open for files at once since the
//! last time it was asked.

use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const CHUNK: u64 = 64 * 1024;

static OPEN: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Counts a connection from its first request for a file until it closes.
struct Open;

impl Open {
    fn new() -> Self {
        PEAK.fetch_max(OPEN.fetch_add(1, Relaxed) + 1, Relaxed);
        Self
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Relaxed);
    }
}

/// Fills `out` with the content of chunk `index`.
fn chunk(index: u64, out: &mut [u8]) {
    // xorshift, seeded by the position, so that misplaced chunks are noticed.
    let mut x = (index + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for word in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        word.copy_from_slice(&x.to_le_bytes()[..word.len()]);
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match &args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve", listen] => {
            let listener = TcpListener::bind(listen).await.expect("bind");
            loop {
                let Ok((client, _)) = listener.accept().await else { continue };
                tokio::spawn(async move {
                    let _ = serve(client).await;
                });
            }
        }
        ["check", file, size] => {
            let size = size.parse().expect("a number");
            match check(file, size) {
                Ok(()) => println!("ok"),
                Err(e) => {
                    println!("{e}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            eprintln!("usage: origin serve LISTEN | origin check FILE SIZE");
            std::process::exit(2);
        }
    }
}

fn check(file: &str, size: u64) -> Result<(), String> {
    let mut f = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let found = f.metadata().map_err(|e| e.to_string())?.len();
    if found != size {
        return Err(format!("{found} bytes instead of {size}"));
    }
    let (mut want, mut got) = (vec![0; CHUNK as usize], vec![0; CHUNK as usize]);
    for index in 0..size.div_ceil(CHUNK) {
        let n = (size - index * CHUNK).min(CHUNK) as usize;
        chunk(index, &mut want);
        f.read_exact(&mut got[..n]).map_err(|e| e.to_string())?;
        if want[..n] != got[..n] {
            return Err(format!("wrong bytes near {}", index * CHUNK));
        }
    }
    Ok(())
}

async fn serve(client: TcpStream) -> std::io::Result<()> {
    client.set_nodelay(true)?;
    let (reader, mut writer) = client.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut open = None;
    loop {
        let Some(request) = lines.next_line().await? else { return Ok(()) };
        let mut range = None;
        while let Some(line) = lines.next_line().await? {
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("range")
            {
                range = value.trim().strip_prefix("bytes=").and_then(|r| r.split_once('-')).map(|(a, b)| (a.to_string(), b.to_string()));
            }
        }
        let mut words = request.split(' ');
        let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        if path == "/peak" {
            let peak = PEAK.swap(OPEN.load(Relaxed), Relaxed).to_string();
            let answer = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{peak}", peak.len());
            writer.write_all(answer.as_bytes()).await?;
            continue;
        }
        let size = path.split('?').next().and_then(|p| p.strip_suffix(".bin")).and_then(|p| p.rsplit('-').next()).and_then(|n| n.parse::<u64>().ok());
        let Some(size) = size.filter(|s| *s > 0 && (method == "GET" || method == "HEAD")) else {
            writer.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        };
        open.get_or_insert_with(Open::new);
        let (status, from, to) = match range {
            None => ("200 OK", 0, size),
            Some((a, b)) => match (a.parse::<u64>(), b.parse::<u64>()) {
                (Ok(a), b) if a < size => ("206 Partial Content", a, b.map_or(size, |b| (b + 1).min(size))),
                (Err(_), Ok(last)) => ("206 Partial Content", size.saturating_sub(last), size),
                _ => {
                    let head = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n");
                    writer.write_all(head.as_bytes()).await?;
                    continue;
                }
            },
        };
        let length = to.saturating_sub(from);
        let mut head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nETag: \"{size}\"\r\n\
             Last-Modified: Thu, 01 Jan 2026 00:00:00 GMT\r\nContent-Length: {length}\r\n"
        );
        if status.starts_with("206") {
            head += &format!("Content-Range: bytes {from}-{}/{size}\r\n", to - 1);
        }
        writer.write_all((head + "\r\n").as_bytes()).await?;
        if method == "HEAD" {
            continue;
        }
        let mut buffer = vec![0; CHUNK as usize];
        let mut at = from;
        while at < to {
            let skip = at % CHUNK;
            let n = (CHUNK - skip).min(to - at);
            chunk(at / CHUNK, &mut buffer);
            writer.write_all(&buffer[skip as usize..(skip + n) as usize]).await?;
            at += n;
        }
    }
}
