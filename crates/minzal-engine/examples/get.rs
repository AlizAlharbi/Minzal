//! Downloads one address with the bare engine: `get URL FILE [CONNECTIONS]`

use minzal_engine::*;
use std::path::PathBuf;
use std::sync::Arc;

struct Fixed(PathBuf);
impl Observer for Fixed {
    fn identified(&self, _: &Meta) -> Result<PathBuf> {
        Ok(self.0.clone())
    }
    fn checkpoint(&self, _: &ResumeState) {}
}

#[tokio::main]
async fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let url = a[0].parse().map_err(|e| Error::BadUrl(format!("{e}")))?;
    let job = Job {
        urls: vec![url],
        options: RequestOptions::default(),
        max_connections: a.get(2).and_then(|n| n.parse().ok()).unwrap_or(32),
        max_retries: 8,
        max_request: None,
        skip: Default::default(),
        resume: None,
    };
    let start = std::time::Instant::now();
    let control = Control::new(Limiter::unlimited(), 0);
    let watch = control.clone();
    if std::env::var_os("TRACE").is_some() {
        tokio::spawn(async move {
            loop {
                let s = watch.snapshot();
                let t = start.elapsed().as_secs_f64();
                eprintln!("{t:.2}s {:4} connections {:6.1} MB {:7.1} MB/s", s.connections, s.done as f64 / 1e6, s.bytes_per_sec / 1e6);
                if std::env::var_os("SEGMENTS").is_some() {
                    for g in &s.segments {
                        eprint!(" {}K@{:.1}", (g.end - g.pos) / 1024, g.bytes_per_sec / 1e6);
                    }
                    eprintln!();
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
    }
    let done = run(&Net::new(Proxy::Direct)?, job, Arc::new(Fixed(a[1].clone().into())), control).await?;
    println!("{} bytes in {:.2}s", done.size, start.elapsed().as_secs_f64());
    Ok(())
}
