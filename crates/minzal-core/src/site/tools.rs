//! Fetches and updates the programs that videos on sites need.
//!
//! yt-dlp says where the video is. Deno runs the scripts some sites make it
//! run, shut off from the computer. ffmpeg joins picture and sound, and is only
//! fetched when that is first needed. All come from their makers' pages on
//! GitHub and are compared with the checksums published there.

use crate::{Error, Result, process};
use minzal_engine::{Control, Job, Limiter, Meta, Net, Observer, RequestOptions, ResumeState, checksum};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use url::Url;

const YT_DLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";
const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/";
const FFMPEG: &str = "https://github.com/yt-dlp/FFmpeg-Builds/releases/latest/download/";

/// yt-dlp is asked for a newer version after this long, or when it fails and
/// the last question was not just now.
const UPDATE_AFTER: Duration = Duration::from_secs(4 * 24 * 3600);
const NOT_BEFORE: Duration = Duration::from_secs(3600);

const YT_DLP_FILE: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("yt-dlp.exe")
} else if cfg!(all(windows, target_arch = "aarch64")) {
    Some("yt-dlp_arm64.exe")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("yt-dlp_linux")
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    Some("yt-dlp_linux_aarch64")
} else if cfg!(target_os = "macos") {
    Some("yt-dlp_macos")
} else {
    None
};

const SYSTEM: &str = if cfg!(windows) {
    "pc-windows-msvc"
} else if cfg!(target_os = "macos") {
    "apple-darwin"
} else {
    "unknown-linux-gnu"
};

/// Other systems have ffmpeg among their own packages.
const FFMPEG_FILE: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("ffmpeg-master-latest-win64-gpl-shared.zip")
} else {
    None
};

pub(crate) struct Tools {
    dir: PathBuf,
    /// Only one at a time fetches something.
    fetching: tokio::sync::Mutex<()>,
}

impl Tools {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, fetching: Default::default() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn program(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    }

    pub fn yt_dlp(&self) -> PathBuf {
        self.program("yt-dlp")
    }

    pub fn deno(&self) -> PathBuf {
        self.program("deno")
    }

    /// Our own copy, or else the one on this computer, which may not exist.
    pub fn ffmpeg(&self) -> PathBuf {
        let own = self.dir.join("ffmpeg").join(format!("ffmpeg{}", std::env::consts::EXE_SUFFIX));
        if own.exists() { own } else { "ffmpeg".into() }
    }

    pub fn ready(&self) -> bool {
        self.yt_dlp().exists() && self.deno().exists()
    }

    /// Holds the checksum of the installed yt-dlp. Its date says when a newer
    /// version was last asked for.
    fn stamp(&self) -> PathBuf {
        self.dir.join("yt-dlp.sha256")
    }

    fn last_asked(&self) -> Option<Duration> {
        let at = std::fs::metadata(self.stamp()).ok()?.modified().ok()?;
        // A clock that was set back must not stop updates.
        SystemTime::now().duration_since(at).ok()
    }

    /// Makes sure everything for looking up a video is there.
    pub async fn prepare(&self, net: &Net) -> Result<()> {
        let _turn = self.fetching.lock().await;
        std::fs::create_dir_all(&self.dir)?;
        let deno = async {
            if self.deno().exists() {
                return Ok(());
            }
            let archive = format!("deno-{}-{SYSTEM}.zip", std::env::consts::ARCH);
            let sum = fetch_text(net, &format!("{DENO}{archive}.sha256sum")).await?;
            let zip = self.fetch(net, &format!("{DENO}{archive}"), sum_of(&sum, None)).await?;
            let to = self.deno();
            unpack(zip, move |name| (Path::new(name).file_name() == to.file_name()).then(|| to.clone())).await
        };
        let yt_dlp = async {
            if !self.yt_dlp().exists() {
                return self.renew(net).await.map(drop);
            }
            if self.last_asked().is_none_or(|t| t > UPDATE_AFTER)
                && let Err(e) = self.renew(net).await
            {
                // The one that is there will usually do.
                tracing::info!("could not update yt-dlp: {e}");
            }
            Ok(())
        };
        tokio::try_join!(deno, yt_dlp)?;
        Ok(())
    }

    /// Gets a newer yt-dlp after a failure. Returns whether there was one.
    pub async fn update(&self, net: &Net) -> Result<bool> {
        let _turn = self.fetching.lock().await;
        if self.last_asked().is_some_and(|t| t < NOT_BEFORE) {
            return Ok(false);
        }
        Ok(self.renew(net).await.unwrap_or(false))
    }

    async fn renew(&self, net: &Net) -> Result<bool> {
        let name = YT_DLP_FILE.ok_or_else(|| Error::Other("Videos from this site do not work on this system".into()))?;
        let sums = fetch_text(net, &format!("{YT_DLP}SHA2-256SUMS")).await?;
        let sum = sum_of(&sums, Some(name));
        let installed = std::fs::read_to_string(self.stamp()).ok();
        let same = self.yt_dlp().exists() && sum.is_some() && installed == sum;
        if !same {
            let new = self.fetch(net, &format!("{YT_DLP}{name}"), sum.clone()).await?;
            make_executable(&new)?;
            replace(&new, &self.yt_dlp())?;
        }
        std::fs::write(self.stamp(), sum.unwrap_or_default())?;
        Ok(!same)
    }

    /// Makes sure picture and sound can be joined.
    pub async fn prepare_ffmpeg(&self, net: &Net) -> Result<()> {
        let _turn = self.fetching.lock().await;
        let mut c = std::process::Command::new(self.ffmpeg());
        c.arg("-version").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        process::hide_window(&mut c);
        if c.status().is_ok_and(|s| s.success()) {
            return Ok(());
        }
        let Some(name) = FFMPEG_FILE else {
            return Err(Error::Other("Install ffmpeg to join the picture and the sound of this video".into()));
        };
        let sums = fetch_text(net, &format!("{FFMPEG}checksums.sha256")).await?;
        let zip = self.fetch(net, &format!("{FFMPEG}{name}"), sum_of(&sums, Some(name))).await?;
        // Unpacked beside its place, so that half of it is never used.
        let (place, new) = (self.dir.join("ffmpeg"), self.dir.join("ffmpeg.new"));
        let _ = std::fs::remove_dir_all(&new);
        std::fs::create_dir_all(&new)?;
        let to = new.clone();
        unpack(zip, move |name| {
            let file = Path::new(name).file_name()?.to_str()?;
            (file == "ffmpeg.exe" || file.ends_with(".dll")).then(|| to.join(file))
        })
        .await?;
        let _ = std::fs::remove_dir_all(&place);
        Ok(std::fs::rename(new, place)?)
    }

    /// Downloads to a file in our folder. Without a checksum it is not used.
    async fn fetch(&self, net: &Net, url: &str, sum: Option<String>) -> Result<PathBuf> {
        let sum = sum.ok_or_else(|| Error::Other("The checksum of a program for videos is missing".into()))?;
        let url: Url = url.parse().map_err(|_| Error::Other("not an address".into()))?;
        let to = self.dir.join(format!("{}.new", url.path_segments().and_then(|mut p| p.next_back()).unwrap_or("file")));
        let job = Job {
            urls: vec![url],
            options: RequestOptions::default(),
            max_connections: 8,
            max_retries: 5,
            max_request: None,
            skip: Default::default(),
            resume: None,
        };
        // Ends the transfer if whoever waits for this gives up.
        let control = Control::new(Limiter::unlimited(), 0);
        let _guard = control.cancel.clone().drop_guard();
        minzal_engine::run(net, job, Arc::new(To(to.clone())), control).await?;
        let file = to.clone();
        let checked = tokio::task::spawn_blocking(move || checksum::verify(&file, &sum)).await;
        if let Err(e) = checked.map_err(|e| Error::Other(e.to_string()))? {
            let _ = std::fs::remove_file(&to);
            return Err(e.into());
        }
        Ok(to)
    }
}

struct To(PathBuf);

impl Observer for To {
    fn identified(&self, _: &Meta) -> minzal_engine::Result<PathBuf> {
        Ok(self.0.clone())
    }

    fn checkpoint(&self, _: &ResumeState) {}
}

async fn fetch_text(net: &Net, url: &str) -> Result<String> {
    let url = url.parse().map_err(|_| Error::Other("not an address".into()))?;
    let bytes = minzal_engine::fetch(net, &url, &RequestOptions::default(), 1 << 20).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Finds a SHA-256 sum in a list, in the line for `name` if one is given.
fn sum_of(text: &str, name: Option<&str>) -> Option<String> {
    let is_sum = |w: &&str| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit());
    text.lines()
        .filter(|l| name.is_none_or(|n| l.split_whitespace().next_back().is_some_and(|w| w.trim_start_matches('*') == n)))
        .find_map(|l| l.split_whitespace().find(is_sum))
        .map(str::to_ascii_lowercase)
}

/// Unpacks the files `place` names a place for, and deletes the archive.
async fn unpack(archive: PathBuf, place: impl Fn(&str) -> Option<PathBuf> + Send + 'static) -> Result<()> {
    let work = move || -> Result<()> {
        let bad = |e: zip::result::ZipError| Error::Other(format!("A downloaded program could not be unpacked: {e}"));
        let mut zip = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(&archive)?)).map_err(bad)?;
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).map_err(bad)?;
            if let Some(to) = place(file.name()).filter(|_| file.is_file()) {
                let new = to.with_extension("new");
                std::io::copy(&mut file, &mut std::fs::File::create(&new)?)?;
                make_executable(&new)?;
                replace(&new, &to)?;
            }
        }
        drop(zip);
        Ok(std::fs::remove_file(archive)?)
    };
    tokio::task::spawn_blocking(work).await.map_err(|e| Error::Other(e.to_string()))?
}

/// Windows does not let go of a program while it runs, but it can be renamed.
fn replace(new: &Path, old: &Path) -> std::io::Result<()> {
    if std::fs::rename(new, old).is_ok() {
        return Ok(());
    }
    let aside = old.with_extension("old");
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(old, aside)?;
    std::fs::rename(new, old)
}

fn make_executable(_file: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_file, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_found() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let list = format!("{a}  yt-dlp\n{b}  yt-dlp.exe\n");
        assert_eq!(sum_of(&list, Some("yt-dlp.exe")), Some(b.clone()));
        assert_eq!(sum_of(&list, Some("other")), None);
        // Deno writes this on Windows.
        let table = format!("\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : D:\\a\\deno.zip\r\n", b.to_uppercase());
        assert_eq!(sum_of(&table, None), Some(b));
    }
}
