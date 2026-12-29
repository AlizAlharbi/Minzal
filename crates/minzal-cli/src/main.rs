use clap::{Parser, Subcommand};
use minzal_core::engine::{self, Control, Job, Limiter, Meta, Net, Observer, Proxy, RequestOptions, ResumeState};
use minzal_core::ipc::{Client, Request};
use minzal_core::{Id, NewDownload, Start, Status, batch};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Minzal from the command line.
#[derive(Parser)]
#[command(name = "minzal-cli", version)]
struct Args {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Download here and now, without the app
    Get {
        url: String,
        /// Other addresses of the same file
        #[arg(short, long)]
        mirror: Vec<String>,
        /// Where to save: a file or an existing folder
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Most connections to use
        #[arg(short = 'x', long, default_value_t = 32)]
        connections: usize,
        /// Speed limit in KB/s
        #[arg(short, long, default_value_t = 0)]
        limit: u64,
        /// MD5, SHA-1, SHA-256 or SHA-512 the file must have
        #[arg(short, long)]
        checksum: Option<String>,
        /// Extra header, such as "Cookie: a=b"
        #[arg(short = 'H', long)]
        header: Vec<String>,
        #[arg(short, long)]
        quiet: bool,
    },
    /// Add downloads to the app. [1-20] in an address adds twenty
    Add {
        /// Web addresses, magnet links, .torrent files, or pages of videos
        urls: Vec<String>,
        /// Only list them, do not start
        #[arg(long)]
        later: bool,
        /// For videos: at most this many lines, such as 1080
        #[arg(long)]
        height: Option<u32>,
        /// For videos: only the sound
        #[arg(long)]
        sound: bool,
    },
    /// Show the app's downloads
    List,
    /// Start downloads by number, or all if you give none
    Start { ids: Vec<Id> },
    /// Pause downloads by number, or all if you give none
    Pause { ids: Vec<Id> },
    /// Remove downloads by number
    Remove {
        #[arg(required = true)]
        ids: Vec<Id>,
        /// Also delete the finished files
        #[arg(long)]
        files: bool,
    },
    /// Bring the window to the front
    Show,
    /// Close the app
    Quit,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run(Args::parse().command).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

async fn run(command: Cmd) -> Outcome<()> {
    let request = match command {
        Cmd::Get { url, mirror, output, connections, limit, checksum, header, quiet } => {
            let mut urls = vec![url.parse()?];
            for m in mirror {
                urls.push(m.parse()?);
            }
            let headers = header
                .iter()
                .map(|h| h.split_once(':').map(|(k, v)| (k.trim().into(), v.trim().into())))
                .collect::<Option<Vec<_>>>()
                .ok_or("A header looks like this: \"Name: value\"")?;
            let job = Job {
                urls,
                options: RequestOptions { headers, ..Default::default() },
                max_connections: connections.clamp(1, 64),
                max_retries: 12,
                max_request: None,
                skip: Default::default(),
                resume: None,
            };
            return get(job, output, limit * 1024, checksum, quiet).await;
        }
        Cmd::Add { urls, later, height, sound } => {
            let start = if later { Start::Later } else { Start::Queue };
            let mut items = Vec::new();
            for u in urls {
                for text in batch::expand(&u)? {
                    items.push(NewDownload { start, max_height: height, sound_only: sound, ..NewDownload::from_text(&text)? });
                }
            }
            Request::Add { items, confirm: false }
        }
        Cmd::List => Request::List,
        Cmd::Start { ids } if ids.is_empty() => Request::ResumeAll,
        Cmd::Start { ids } => Request::Start { ids },
        Cmd::Pause { ids } if ids.is_empty() => Request::PauseAll,
        Cmd::Pause { ids } => Request::Pause { ids },
        Cmd::Remove { ids, files } => Request::Remove { ids, delete_files: files },
        Cmd::Show => Request::Show,
        Cmd::Quit => Request::Quit,
    };
    let mut client = Client::connect(&minzal_core::data_dir()).await.map_err(|_| "Minzal is not running")?;
    let response = client.call(&request).await?;
    if let Some(e) = response.error {
        return Err(e.into());
    }
    for r in response.list {
        let percent = r.size.filter(|s| *s > 0).map_or("   ?".into(), |s| format!("{:3}%", r.done * 100 / s));
        let state = match r.status {
            Status::Active => format!("{}/s", size(r.bytes_per_sec)),
            s => format!("{s:?}").to_lowercase(),
        };
        println!("{:4}  {percent}  {state:>12}  {}", r.id, r.title);
        if let Some(e) = r.error {
            println!("{:26}{e}", "");
        }
    }
    Ok(())
}

/// Saves progress next to the file, so that the same command continues.
struct Files {
    output: Option<PathBuf>,
    state_file: PathBuf,
    name: std::sync::OnceLock<PathBuf>,
}

impl Observer for Files {
    fn identified(&self, meta: &Meta) -> engine::Result<PathBuf> {
        let path = match &self.output {
            Some(o) if o.is_dir() => o.join(&meta.filename),
            Some(o) => o.clone(),
            None => meta.filename.clone().into(),
        };
        if path.exists() {
            return Err(engine::Error::Disk(format!("{} already exists", path.display())));
        }
        let mut part = path.clone().into_os_string();
        part.push(".minzal-part");
        let _ = self.name.set(path);
        Ok(part.into())
    }
    fn checkpoint(&self, state: &ResumeState) {
        // Written to one side first, so it is never half a file.
        let temp = self.state_file.with_extension("tmp");
        if std::fs::write(&temp, minzal_core::resume_to_json(state)).is_ok() {
            let _ = std::fs::rename(temp, &self.state_file);
        }
    }
}

async fn get(mut job: Job, output: Option<PathBuf>, limit: u64, checksum: Option<String>, quiet: bool) -> Outcome<()> {
    // Named after the address, because the file name is not known yet.
    let folder = output.as_deref().map_or(Path::new("."), |o| {
        if o.is_dir() { o } else { o.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")) }
    });
    let state_file = folder.join(format!(".minzal-{}", minzal_core::short_hash(job.urls[0].as_str())));
    job.resume = std::fs::read(&state_file).ok().and_then(|t| minzal_core::resume_from_json(&t));
    let resumed_name = job
        .resume
        .as_ref()
        .and_then(|r| r.part_path.to_str()?.strip_suffix(".minzal-part").map(PathBuf::from));

    let files = Arc::new(Files { output, state_file: state_file.clone(), name: Default::default() });
    let control = Control::new(Limiter::unlimited(), limit);
    let started = Instant::now();

    let on_ctrl_c = control.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel.cancel();
        }
    });
    let show = !quiet && std::io::stderr().is_terminal();
    if show {
        let c = control.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let s = c.snapshot();
                let total = s.size.map_or("?".into(), size);
                let percent = s.size.filter(|n| *n > 0).map_or(0, |n| s.done * 100 / n);
                let note = s.problem.unwrap_or_default();
                eprint!("\r\x1b[K{percent:3}%  {} of {total}  {}/s  {} connections  {note}", size(s.done), size(s.bytes_per_sec as u64), s.connections);
                let _ = std::io::stderr().flush();
            }
        });
    }
    let result = engine::run(&Net::new(Proxy::System)?, job, files.clone(), control).await;
    if show {
        eprintln!();
    }
    let done = match result {
        Err(engine::Error::Cancelled) => return Err("Stopped. Run the same command to continue".into()),
        r => r?,
    };
    if let Some(sum) = checksum {
        engine::checksum::verify(&done.part_path, &sum)?;
    }
    let target = files.name.get().cloned().or(resumed_name).ok_or("the file name was lost")?;
    std::fs::rename(&done.part_path, &target)?;
    let _ = std::fs::remove_file(state_file);
    if !quiet {
        let secs = started.elapsed().as_secs_f64();
        println!("{}  {} in {secs:.1} s", target.display(), size(done.size));
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    minzal_core::format_size(bytes)
}
