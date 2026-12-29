// Without this, Windows opens a black console next to the window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod add;
mod app;
mod dialogs;
mod format;
mod history;
mod lang;
mod place;
mod platform;
mod rows;
mod transfers;
#[cfg(windows)]
mod windows;

mod ui {
    slint::include_modules!();
}

use minzal_core::ipc::{Client, Request};
use minzal_core::{Manager, NewDownload};
use std::path::Path;

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("MINZAL_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    if let Err(e) = start() {
        platform::fatal(&e.to_string());
        std::process::exit(1);
    }
}

fn start() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let hidden = args.iter().any(|a| a == "--hidden");
    let links: Vec<NewDownload> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(|text| minzal_core::batch::read_items(text))
        .collect::<Result<Vec<_>, _>>()?
        .concat();
    // Four are plenty for the fastest connections. One for each core would only
    // cost memory.
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?;
    runtime.block_on(minzal_core::haul::move_data());
    let data_dir = minzal_core::data_dir();
    std::fs::create_dir_all(&data_dir)?;
    if runtime.block_on(hand_over(&data_dir, &links, hidden)) {
        return Ok(());
    }

    let (manager, events) = {
        let _in_runtime = runtime.enter();
        let manager = Manager::open(&data_dir)?;
        // Listening starts before requests come in. The browser link sends one
        // as soon as it can, which is before the window is ready to ask.
        let events = manager.subscribe();
        minzal_core::ipc::serve(manager.clone(), &data_dir)?;
        (manager, events)
    };
    app::run(manager.clone(), events, runtime.handle().clone(), hidden, links)?;
    runtime.block_on(manager.shutdown());
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}

/// Passes everything to an app that is already running.
async fn hand_over(data_dir: &Path, links: &[NewDownload], hidden: bool) -> bool {
    let Ok(mut client) = Client::connect(data_dir).await else { return false };
    let request = match (links.is_empty(), hidden) {
        (false, _) => Request::Add { items: links.to_vec(), confirm: true },
        (true, true) => Request::Ping,
        (true, false) => Request::Show,
    };
    client.call(&request).await.is_ok()
}
