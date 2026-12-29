//! Started by the browser. Reads messages from the extension on standard input
//! and passes them to the app, which it starts if needed.
//!
//! Each message follows its length, 32 bits in native byte order, which is
//! little-endian on every system this runs on.

use minzal_core::ipc::{Client, Request, Response};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_MESSAGE: u32 = 16 * 1024 * 1024;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    let mut client = None;
    while let Ok(len) = input.read_u32_le().await {
        if len > MAX_MESSAGE {
            return;
        }
        let mut message = vec![0; len as usize];
        if input.read_exact(&mut message).await.is_err() {
            return;
        }
        let response = match serde_json::from_slice::<Request>(&message) {
            // A web page can never reach this, but the extension still gets no
            // more rights than it needs.
            Ok(r @ (Request::Ping | Request::Add { .. } | Request::CaptureRules | Request::Show)) => {
                ask(&mut client, &r).await
            }
            Ok(_) => problem("not allowed"),
            Err(e) => problem(&e.to_string()),
        };
        let text = serde_json::to_vec(&response).expect("plain data");
        let sent = async {
            output.write_u32_le(text.len() as u32).await?;
            output.write_all(&text).await?;
            output.flush().await
        };
        if sent.await.is_err() {
            return;
        }
    }
}

fn problem(text: &str) -> Response {
    Response { error: Some(text.into()), ..Default::default() }
}

async fn ask(client: &mut Option<Client>, request: &Request) -> Response {
    // The app may have been restarted since the last message.
    for _ in 0..2 {
        if client.is_none() {
            *client = connect().await;
        }
        let Some(c) = client else { return problem("Minzal is not running and could not be started") };
        #[cfg(windows)]
        allow_windows_in_front();
        match c.call(request).await {
            Ok(r) => return r,
            Err(_) => *client = None,
        }
    }
    problem("Minzal does not answer")
}

/// Lets the app put its question in front of the browser. Only the program in
/// use, and what it started, may allow that to others.
#[cfg(windows)]
fn allow_windows_in_front() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process: u32) -> i32;
    }
    const ANY: u32 = u32::MAX;
    // SAFETY: takes a number and touches no memory of ours.
    unsafe { AllowSetForegroundWindow(ANY) };
}

async fn connect() -> Option<Client> {
    if let Ok(c) = Client::connect(&minzal_core::data_dir()).await {
        return Some(c);
    }
    start_app()?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Asked again each time: the app moves the folder at its first start.
        if let Ok(c) = Client::connect(&minzal_core::data_dir()).await {
            return Some(c);
        }
    }
    None
}

fn start_app() -> Option<()> {
    let app: PathBuf = std::env::current_exe().ok()?.with_file_name(format!("minzal{}", std::env::consts::EXE_SUFFIX));
    let mut c = std::process::Command::new(&app);
    c.arg("--hidden");
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Browsers end the link's whole process group. The app must survive.
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        c.creation_flags(CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS);
        if c.spawn().is_ok() {
            return Some(());
        }
        // Not every browser allows leaving its group.
        c.creation_flags(DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c.spawn().ok().map(drop)
}
