//! The app was called Haul up to version 0.5. This takes over what that left:
//! the list, the settings, unfinished files, and its places in Windows. It can
//! go once nobody updates from there any more.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub const NAME: &str = "Haul";
pub const ID: &str = "haul";
/// The extension asks for this until it has loaded its new files.
pub const HOST_NAME: &str = "app.haul.link";
pub const FIREFOX_EXTENSION_ID: &str = "haul@haul.download";
const DATABASE: &str = "haul.db";
const PART_SUFFIX: &str = ".haul-part";

/// The new folder, or the old one as long as it could not be moved.
pub fn data_dir(old: &Path, new: PathBuf) -> PathBuf {
    if !new.exists() && old.join(DATABASE).exists() { old.into() } else { new }
}

/// Moves the folder with the list and the settings to its new name. A Haul that
/// is still running uses it, so that one is asked to quit first.
pub async fn move_data() {
    if std::env::var_os("MINZAL_DATA_DIR").is_some() {
        return;
    }
    let old = crate::data_dir();
    if old.file_name().is_some_and(|n| n == NAME) {
        move_folder(&old, &old.with_file_name(crate::APP_NAME)).await;
    }
}

async fn move_folder(old: &Path, new: &Path) {
    if let Ok(mut running) = crate::ipc::Client::connect_as(ID, old).await {
        let _ = running.call(&crate::ipc::Request::Quit).await;
    }
    for _ in 0..40 {
        match std::fs::rename(old, new) {
            Ok(()) => return,
            // It is saving its list, or a virus scanner looks at the files.
            Err(e) => tracing::info!("the data of Haul cannot be moved yet: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tracing::warn!("the data of Haul stays in {}", old.display());
}

/// Gives the database its new name, with the files that belong to it.
pub fn rename_database(dir: &Path, new: &str) -> std::io::Result<()> {
    if dir.join(new).exists() || !dir.join(DATABASE).exists() {
        return Ok(());
    }
    // What is not in the database yet goes first: it only counts together with
    // a database of the same name.
    for end in ["-wal", "-shm", ""] {
        let old = dir.join(format!("{DATABASE}{end}"));
        if old.exists() {
            std::fs::rename(old, dir.join(format!("{new}{end}")))?;
        }
    }
    Ok(())
}

/// The unfinished file of a download that Haul began.
pub fn part(path: &Path) -> Option<PathBuf> {
    let mut s = path.as_os_str().to_owned();
    s.push(PART_SUFFIX);
    Some(PathBuf::from(s)).filter(|p| p.exists())
}

/// Windows would otherwise offer two apps, and start both.
#[cfg(windows)]
pub fn leave_windows(app: &Path) {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let user = RegKey::predef(HKEY_CURRENT_USER);
    let forget = |path: &str, name: &str| {
        if let Ok(key) = user.open_subkey_with_flags(path, winreg::enums::KEY_SET_VALUE) {
            let _ = key.delete_value(name);
        }
    };
    forget("Software\\Microsoft\\Windows\\CurrentVersion\\Run", NAME);
    forget("Software\\RegisteredApplications", NAME);
    forget("Software\\Classes\\.torrent\\OpenWithProgids", "Haul.Torrent");
    let _ = user.delete_subkey_all("Software\\Haul\\Capabilities");
    let _ = user.delete_subkey_all("Software\\Classes\\AppUserModelId\\Haul.DownloadManager");
    // Who chose Haul for these links or files keeps that choice.
    for id in ["Haul.Magnet", "Haul.Torrent"] {
        let path = format!("Software\\Classes\\{id}\\shell\\open\\command");
        if let Ok(key) = user.open_subkey_with_flags(path, winreg::enums::KEY_SET_VALUE) {
            let _ = key.set_value("", &format!("\"{}\" \"%1\"", app.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_list_of_haul_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join(NAME), dir.path().join("Minzal"));
        assert_eq!(data_dir(&old, new.clone()), new);
        std::fs::create_dir_all(old.join("tools")).unwrap();
        for f in ["haul.db", "haul.db-wal", "tools/yt-dlp"] {
            std::fs::write(old.join(f), f).unwrap();
        }
        assert_eq!(data_dir(&old, new.clone()), old);
        move_folder(&old, &new).await;
        assert!(!old.exists() && new.join("tools/yt-dlp").exists());
        assert_eq!(data_dir(&old, new.clone()), new);
        rename_database(&new, "minzal.db").unwrap();
        assert_eq!(std::fs::read_to_string(new.join("minzal.db-wal")).unwrap(), "haul.db-wal");
        // Once there is a new one, an old one is left alone.
        std::fs::write(new.join("haul.db"), "x").unwrap();
        rename_database(&new, "minzal.db").unwrap();
        assert_eq!(std::fs::read_to_string(new.join("minzal.db")).unwrap(), "haul.db");
    }
}
