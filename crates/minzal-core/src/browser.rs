//! Introduces the browser link (`minzal-host`) to the installed browsers.

use crate::Result;
use serde_json::json;
use std::path::{Path, PathBuf};

/// Follows from the public key in `extension/manifest.json`.
pub const CHROME_EXTENSION_ID: &str = "jbfgimecpiamkhppclogbnidnjopdbfl";
pub const FIREFOX_EXTENSION_ID: &str = "minzal@minzal.download";
const HOST_NAME: &str = "app.minzal.link";

/// Registers the link for the current user. Safe to repeat, and done at every
/// start so that moving the app does not break it.
pub fn register(host: &Path, data_dir: &Path) -> Result<()> {
    let manifest = |name: &str, browser: &str| {
        let mut m = json!({
            "name": name,
            "description": "Connects the browser with Minzal",
            "path": host,
            "type": "stdio",
        });
        if browser == "firefox" {
            m["allowed_extensions"] = json!([FIREFOX_EXTENSION_ID, crate::haul::FIREFOX_EXTENSION_ID]);
        } else {
            m["allowed_origins"] = json!([format!("chrome-extension://{CHROME_EXTENSION_ID}/")]);
        }
        serde_json::to_vec_pretty(&m).expect("plain data")
    };
    for (browser, dir) in places(data_dir) {
        std::fs::create_dir_all(&dir)?;
        for name in [HOST_NAME, crate::haul::HOST_NAME] {
            let file = dir.join(if cfg!(windows) { format!("{name}-{browser}.json") } else { format!("{name}.json") });
            std::fs::write(&file, manifest(name, browser))?;
            #[cfg(windows)]
            register_windows(name, browser, &file)?;
        }
    }
    Ok(())
}

/// On Windows the registry points at the files, so they can live with our data.
#[cfg(windows)]
fn places(data_dir: &Path) -> Vec<(&'static str, PathBuf)> {
    ["chromium", "firefox"].map(|b| (b, data_dir.to_path_buf())).into()
}

#[cfg(windows)]
fn register_windows(name: &str, browser: &str, file: &Path) -> Result<()> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let vendors: &[&str] = match browser {
        "firefox" => &["Mozilla"],
        // Vivaldi and Opera read Chrome's entry.
        _ => &["Google\\Chrome", "Microsoft\\Edge", "Chromium", "BraveSoftware\\Brave-Browser"],
    };
    for v in vendors {
        let path = format!("Software\\{v}\\NativeMessagingHosts\\{name}");
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(path)?;
        key.set_value("", &file.as_os_str())?;
    }
    Ok(())
}

/// Elsewhere every browser looks in its own folder. Only browsers that have
/// been used on this computer are listed.
#[cfg(not(windows))]
fn places(_: &Path) -> Vec<(&'static str, PathBuf)> {
    let (Some(home), Some(config)) = (dirs::home_dir(), dirs::config_dir()) else { return Vec::new() };
    let mac = cfg!(target_os = "macos");
    let chromium: &[&str] = if mac {
        &["Google/Chrome", "Microsoft Edge", "Chromium", "BraveSoftware/Brave-Browser"]
    } else {
        &["google-chrome", "microsoft-edge", "chromium", "BraveSoftware/Brave-Browser", "vivaldi"]
    };
    let mut list: Vec<_> = chromium
        .iter()
        .map(|b| config.join(b))
        .filter(|p| p.is_dir())
        .map(|p| ("chromium", p.join("NativeMessagingHosts")))
        .collect();
    let (firefox, folder) = if mac {
        (config.join("Mozilla"), "NativeMessagingHosts")
    } else {
        (home.join(".mozilla"), "native-messaging-hosts")
    };
    if firefox.is_dir() {
        list.push(("firefox", firefox.join(folder)));
    }
    list
}

/// Starts the app with the system, hidden, or stops doing so.
pub fn set_autostart(app: &Path, on: bool) -> Result<()> {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        let (run, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")?;
        if on {
            run.set_value(crate::APP_NAME, &format!("\"{}\" --hidden", app.display()))?;
        } else {
            let _ = run.delete_value(crate::APP_NAME);
        }
    }
    #[cfg(not(windows))]
    if let Some(dir) = dirs::config_dir().map(|c| c.join("autostart")) {
        let file = dir.join("minzal.desktop");
        if on {
            std::fs::create_dir_all(&dir)?;
            let text = format!("[Desktop Entry]\nType=Application\nName={}\nIcon=minzal\nExec=\"{}\" --hidden\n", crate::APP_NAME, app.display());
            std::fs::write(file, text)?;
        } else {
            let _ = std::fs::remove_file(file);
        }
    }
    Ok(())
}
