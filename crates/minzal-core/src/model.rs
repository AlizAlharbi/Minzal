use crate::inside::Wanted;
use crate::schedule::Schedule;
use minzal_engine::{Credentials, RangeSet};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub type Id = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for its queue.
    Queued,
    Active,
    /// Stopped by the user. Stays stopped until the user starts it.
    Paused,
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    File,
    /// A video that is delivered in pieces (HLS).
    Video,
    /// The page of a video. Where the video itself is has to be asked each time.
    Site,
    Torrent,
}

/// What a download of kind `Torrent` has on top of the others.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentState {
    pub hash: String,
    /// Positions of the chosen files. `None` means all.
    pub only: Option<Vec<usize>>,
    /// Name and folder are settled and the files belong to this download.
    pub placed: bool,
    /// Bytes given to others in all runs so far.
    pub sent: u64,
    pub sharing: Sharing,
}

/// Whether a finished torrent is given to others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sharing {
    #[default]
    Off,
    /// Until the amount from the settings is reached.
    Share,
    /// Switched on by hand, and stays on until switched off.
    Always,
}

/// One entry of the list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Download {
    #[serde(skip)]
    pub id: Id,
    /// The first is the main address, the rest are mirrors.
    pub urls: Vec<String>,
    pub kind: Kind,
    /// Empty until it is known.
    pub name: String,
    /// The user chose the name, so the server's suggestion is ignored.
    pub name_is_chosen: bool,
    pub dir: PathBuf,
    /// The user chose the folder, so the category does not decide it.
    pub dir_is_chosen: bool,
    pub category: String,
    pub status: Status,
    pub queue: Id,
    /// Order within the queue.
    pub position: i64,
    pub size: Option<u64>,
    pub done: u64,
    pub resumable: bool,
    pub added: i64,
    pub finished: Option<i64>,
    pub error: Option<String>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    /// Bytes per second, 0 for no limit.
    pub speed_limit: u64,
    pub max_connections: Option<usize>,
    pub checksum: Option<String>,
    /// Highest picture height for videos.
    pub max_height: Option<u32>,
    /// Take only the sound of a video from a site.
    pub sound_only: bool,
    /// Which of several videos on a page, counted from 1.
    pub item: Option<u32>,
    pub torrent: Option<TorrentState>,
    /// Only some files of a ZIP are wanted.
    pub inside: Option<Wanted>,
    /// Which subtitles to save next to a video, as `Subtitles::key` has it.
    pub subtitles: Option<String>,
    /// Kept apart from the rest and encrypted where the system allows it.
    #[serde(skip)]
    pub secrets: Secrets,
}

impl Default for Download {
    fn default() -> Self {
        Self {
            id: 0,
            urls: Vec::new(),
            kind: Kind::File,
            name: String::new(),
            name_is_chosen: false,
            dir: PathBuf::new(),
            dir_is_chosen: false,
            category: String::new(),
            status: Status::Queued,
            queue: 1,
            position: 0,
            size: None,
            done: 0,
            resumable: false,
            added: 0,
            finished: None,
            error: None,
            referrer: None,
            user_agent: None,
            speed_limit: 0,
            max_connections: None,
            checksum: None,
            max_height: None,
            sound_only: false,
            item: None,
            torrent: None,
            inside: None,
            subtitles: None,
            secrets: Secrets::default(),
        }
    }
}

impl Download {
    pub fn is_waiting_or_active(&self) -> bool {
        matches!(self.status, Status::Queued | Status::Active)
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    /// How much of what is wanted is in `there`.
    pub fn count(&self, there: &RangeSet) -> u64 {
        let skip = self.inside.iter().flat_map(|w| w.skip.iter());
        there.len() - skip.map(|r| there.len_before(r.end) - there.len_before(r.start)).sum::<u64>()
    }

    /// The name, or a guess from the address until the real name is known.
    pub fn title(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        let url = self.urls.first().map_or("", String::as_str);
        if self.kind == Kind::Site {
            return url.trim_start_matches("https://").trim_start_matches("www.").to_string();
        }
        if let Ok(m) = crate::torrent::Magnet::parse(url) {
            return m.name.unwrap_or(m.hash);
        }
        let guess = url::Url::parse(url).ok().and_then(|u| minzal_engine::naming::from_url(&u));
        guess.unwrap_or_else(|| url.to_string())
    }
}

/// Cookies, authorization headers and passwords.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Secrets {
    pub headers: Vec<(String, String)>,
    pub credentials: Option<Credentials>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Start {
    /// At once, even if the queue is stopped or full.
    Now,
    #[default]
    Queue,
    /// Only add it to the list.
    Later,
}

/// A request to add something, from the window, the browser or a terminal.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NewDownload {
    pub url: String,
    pub mirrors: Vec<String>,
    pub name: Option<String>,
    pub dir: Option<PathBuf>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
    pub credentials: Option<Credentials>,
    pub checksum: Option<String>,
    pub queue: Option<Id>,
    pub start: Start,
    pub speed_limit: u64,
    pub max_connections: Option<usize>,
    pub max_height: Option<u32>,
    pub sound_only: bool,
    /// Which of several videos on a page, counted from 1.
    pub item: Option<u32>,
    pub video: bool,
    /// Look for a video on this page, whatever site it is on.
    pub site: bool,
    /// Contents of a `.torrent` file. The address may be empty then.
    #[serde(with = "base64", skip_serializing_if = "Vec::is_empty")]
    pub torrent: Vec<u8>,
    /// Positions of the files to take from a torrent. `None` means all.
    pub only_files: Option<Vec<usize>>,
    /// Take only these files out of a ZIP.
    pub inside: Option<Wanted>,
    /// Which subtitles to save next to a video, as `Subtitles::key` has it.
    pub subtitles: Option<String>,
    /// Size reported by the browser. Only used for display.
    pub size: Option<u64>,
}

impl NewDownload {
    /// From something typed or handed over by the system: an address or the
    /// path of a `.torrent` file.
    pub fn from_text(text: &str) -> crate::Result<Self> {
        let path = std::path::Path::new(text);
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) && path.is_file() {
            return Ok(Self { torrent: crate::torrent::read(path)?, ..Default::default() });
        }
        Ok(Self { url: text.into(), ..Default::default() })
    }
}

/// Bytes as text, for JSON.
pub(crate) mod base64 {
    use base64::prelude::{BASE64_STANDARD, Engine};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        BASE64_STANDARD.decode(String::deserialize(d)?).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AfterQueue {
    #[default]
    Nothing,
    Exit,
    Sleep,
    ShutDown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Queue {
    #[serde(skip)]
    pub id: Id,
    pub name: String,
    pub running: bool,
    pub max_active: usize,
    pub schedule: Option<Schedule>,
    pub after: AfterQueue,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            id: 0,
            name: "Main".into(),
            running: true,
            max_active: 4,
            schedule: None,
            after: AfterQueue::Nothing,
        }
    }
}
