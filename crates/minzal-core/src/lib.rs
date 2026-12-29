//! The application without its window. See `docs/ARCHITECTURE.md`.

pub mod batch;
pub mod browser;
mod db;
mod files;
pub mod grabber;
pub mod haul;
pub mod inside;
pub mod ipc;
mod manager;
mod model;
pub mod power;
mod process;
mod schedule;
mod secret;
mod settings;
pub mod site;
pub mod torrent;
pub mod unpack;

pub use minzal_engine as engine;
pub use minzal_engine::{Credentials, format_size};
pub use manager::{Event, Found, Manager, View, can_look_inside};
pub use model::{AfterQueue, Download, Id, Kind, NewDownload, Queue, Sharing, Start, Status, TorrentState};
pub use schedule::Schedule;
pub use settings::{Category, Language, ProxyMode, Quota, Settings, Theme, Torrents};

/// The name shown to people.
pub const APP_NAME: &str = "Minzal";
/// The name used for files, folders and pipes.
pub const APP_ID: &str = "minzal";

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Engine(#[from] minzal_engine::Error),
    #[error("The download list could not be saved: {0}")]
    Database(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Database(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Database(e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Other(e.to_string())
    }
}

/// Where the list and settings live.
pub fn data_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("MINZAL_DATA_DIR") {
        return dir.into();
    }
    let dirs = dirs::data_local_dir().unwrap_or_else(|| ".".into());
    haul::data_dir(&dirs.join(haul::NAME), dirs.join(APP_NAME))
}

/// A short, stable name for any text.
pub fn short_hash(text: &str) -> String {
    // FNV-1a. The standard library does not promise stable results.
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    format!("{hash:016x}")
}

pub fn resume_to_json(state: &minzal_engine::ResumeState) -> Vec<u8> {
    serde_json::to_vec(state).expect("plain data")
}

pub fn resume_from_json(text: &[u8]) -> Option<minzal_engine::ResumeState> {
    serde_json::from_slice(text).ok()
}

#[cfg(test)]
mod tests {
    use super::format_size;

    #[test]
    fn sizes_are_short() {
        let cases = [(0, "0 B"), (999, "999 B"), (1000, "0.98 KB"), (1536, "1.50 KB"), (100 << 20, "100 MB"), (5 << 30, "5.00 GB")];
        for (n, text) in cases {
            assert_eq!(format_size(n), text);
        }
    }
}
