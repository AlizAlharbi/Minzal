use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    /// Lower case, without the dot.
    pub extensions: Vec<String>,
    /// Relative folders are inside the main download folder.
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    System,
    English,
    Arabic,
}

impl Language {
    pub fn is_arabic(self) -> bool {
        match self {
            Language::System => system_is_arabic(),
            Language::English => false,
            Language::Arabic => true,
        }
    }
}

/// Whether Windows shows its own texts in Arabic.
#[cfg(windows)]
fn system_is_arabic() -> bool {
    // SAFETY: takes nothing and returns a number. Its lower ten bits are the
    // language without the country.
    let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
    u32::from(id & 0x3ff) == windows_sys::Win32::System::SystemServices::LANG_ARABIC
}

#[cfg(not(windows))]
fn system_is_arabic() -> bool {
    let set = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|k| std::env::var(k).ok());
    set.into_iter().find(|v| !v.is_empty()).is_some_and(|v| v.starts_with("ar"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    #[default]
    System,
    None,
    Custom,
}

/// At most this much data per period, for connections with a fair-use limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    pub megabytes: u64,
    pub hours: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub categories: Vec<Category>,
    pub sort_into_folders: bool,
    pub max_connections: usize,
    /// Bytes per second. Only applied while `limit_speed` is on.
    pub speed_limit: u64,
    pub limit_speed: bool,
    pub quota: Option<Quota>,
    pub proxy_mode: ProxyMode,
    pub proxy_url: String,
    pub user_agent: String,
    pub theme: Theme,
    pub language: Language,
    /// Ask where to save before each download from the browser.
    pub confirm: bool,
    pub notify: bool,
    /// Offer to download a link as soon as it is copied.
    pub watch_clipboard: bool,
    /// Download while the user still chooses a name and folder.
    pub start_early: bool,
    /// Follow downloads in a small window.
    pub show_progress: bool,
    /// Open that window for each finished download.
    pub show_finished: bool,
    /// Which subtitles were wanted for the last video, empty for none.
    pub subtitles: String,
    pub start_with_system: bool,
    /// Keep the computer awake while something is downloading.
    pub keep_awake: bool,
    pub close_to_tray: bool,
    /// Whether the user was told that closing the window does not end the app.
    pub tray_explained: bool,
    /// Run after each finished download. `{file}` stands for the file.
    pub finished_command: String,
    pub capture: Capture,
    pub torrents: Torrents,
}

/// Other people can only download from a torrent if somebody uploads.
/// While a torrent downloads, it therefore always uploads a little as well.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Torrents {
    /// Bytes per second for all torrents together, 0 for no limit.
    pub upload_limit: u64,
    /// Keep sharing a finished torrent until this many times its size was sent.
    /// 0 stops at once.
    pub share_ratio: f64,
    pub port: u16,
    /// Ask the router to let others connect.
    pub open_port: bool,
    /// Also look for people without a tracker.
    pub discover: bool,
}

impl Default for Torrents {
    fn default() -> Self {
        Self { upload_limit: 1024 * 1024, share_ratio: 0.0, port: 49_160, open_port: true, discover: true }
    }
}

/// Which browser downloads to take over. The browser extension reads this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capture {
    pub enabled: bool,
    /// Smaller files stay in the browser.
    pub min_kilobytes: u64,
    /// File types that are taken over however small they are.
    pub always_extensions: Vec<String>,
    /// File types that are never taken over.
    pub ignored_extensions: Vec<String>,
    pub ignored_sites: Vec<String>,
}

impl Default for Capture {
    fn default() -> Self {
        let always = "zip rar 7z gz tgz bz2 xz tar iso img exe msi msix apk jar pdf doc docx xls xlsx ppt pptx epub \
                      mp3 m4a flac wav ogg opus wma mp4 mkv webm avi mov wmv m4v";
        Self {
            enabled: true,
            min_kilobytes: 1024,
            always_extensions: always.split_whitespace().map(Into::into).collect(),
            ignored_extensions: Vec::new(),
            ignored_sites: Vec::new(),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        let category = |name: &str, ext: &str| Category {
            name: name.into(),
            extensions: ext.split(' ').map(Into::into).collect(),
            dir: name.into(),
        };
        Self {
            download_dir: dirs::download_dir()
                .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
                .unwrap_or_else(|| ".".into()),
            categories: vec![
                category("Compressed", "zip rar 7z gz tgz bz2 xz zst tar lz4 cab"),
                category("Programs", "exe msi msix apk dmg pkg deb rpm appimage iso img jar"),
                category("Video", "mp4 mkv webm avi mov wmv flv m4v mpg mpeg ts 3gp"),
                category("Music", "mp3 m4a flac wav ogg opus aac wma"),
                category("Documents", "pdf doc docx xls xlsx ppt pptx odt epub txt csv rtf"),
                category("Images", "jpg jpeg png gif webp bmp svg tif tiff psd"),
            ],
            sort_into_folders: true,
            max_connections: 32,
            speed_limit: 1024 * 1024,
            limit_speed: false,
            quota: None,
            proxy_mode: ProxyMode::System,
            proxy_url: String::new(),
            user_agent: String::new(),
            theme: Theme::System,
            language: Language::System,
            confirm: true,
            notify: true,
            watch_clipboard: false,
            start_early: true,
            show_progress: true,
            show_finished: true,
            subtitles: String::new(),
            start_with_system: false,
            keep_awake: true,
            close_to_tray: true,
            tray_explained: false,
            finished_command: String::new(),
            capture: Capture::default(),
            torrents: Torrents::default(),
        }
    }
}

impl Settings {
    /// The category for a file name and the folder it belongs in.
    pub fn categorize(&self, name: &str) -> (String, PathBuf) {
        let ext = Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase());
        let found = ext.and_then(|e| self.categories.iter().find(|c| c.extensions.contains(&e)));
        match found {
            Some(c) if self.sort_into_folders => (c.name.clone(), self.download_dir.join(&c.dir)),
            Some(c) => (c.name.clone(), self.download_dir.clone()),
            None => (String::new(), self.download_dir.clone()),
        }
    }

    pub fn effective_limit(&self) -> u64 {
        if self.limit_speed { self.speed_limit } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_follow_the_extension() {
        let s = Settings { download_dir: "/d".into(), ..Default::default() };
        assert_eq!(s.categorize("a.tar.GZ"), ("Compressed".into(), "/d/Compressed".into()));
        assert_eq!(s.categorize("noext"), (String::new(), "/d".into()));
    }

    #[test]
    fn old_settings_files_still_load() {
        let s: Settings = serde_json::from_str(r#"{"max_connections": 8}"#).unwrap();
        assert_eq!(s.max_connections, 8);
        assert!(!s.categories.is_empty());
    }
}
