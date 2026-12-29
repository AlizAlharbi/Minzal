//! Placing finished files.

use minzal_engine::RangeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const PART_SUFFIX: &str = ".minzal-part";

pub fn part_path(dir: &Path, name: &str) -> PathBuf {
    with_suffix(&dir.join(name))
}

pub fn with_suffix(path: &Path) -> PathBuf {
    crate::haul::part(path).unwrap_or_else(|| {
        let mut s = path.as_os_str().to_owned();
        s.push(PART_SUFFIX);
        s.into()
    })
}

/// `a.tar.gz` becomes `a (1).tar.gz`.
pub fn numbered(name: &str, n: usize) -> String {
    let (stem, ext) = split_name(name);
    format!("{stem} ({n}){ext}")
}

/// Adds " (1)", " (2)" and so on until neither the file nor its part exists.
pub fn free_name(dir: &Path, name: &str) -> String {
    let taken = |n: &str| dir.join(n).exists() || part_path(dir, n).exists();
    if !taken(name) {
        return name.to_string();
    }
    (1..).map(|i| numbered(name, i)).find(|n| !taken(n)).expect("endless")
}

/// Shortens a name so that many programs on Windows can still open the file.
/// Their longest path has 259 characters.
pub fn fit(dir: &Path, name: &str) -> String {
    // Room for the suffix of the part and a number.
    const ROOM: usize = 259 - 1 - PART_SUFFIX.len() - 5;
    if !cfg!(windows) {
        return name.to_string();
    }
    shorten(name, ROOM.saturating_sub(dir.to_string_lossy().encode_utf16().count()).max(40))
}

fn shorten(name: &str, most: usize) -> String {
    let length = |s: &str| s.encode_utf16().count();
    if length(name) <= most {
        return name.to_string();
    }
    let (stem, ending) = split_name(name);
    let mut short = stem.to_string();
    while length(&short) + length(ending) > most && short.pop().is_some() {}
    format!("{}{ending}", short.trim_end())
}

/// Keeps double extensions such as `.tar.gz` together.
fn split_name(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.').filter(|&d| d > 0) else { return (name, "") };
    let dot = name[..dot].rfind('.').filter(|&d| d > 0 && &name[d..dot] == ".tar").unwrap_or(dot);
    name.split_at(dot)
}

/// Moves a finished part to its real name without replacing anything.
pub fn finish(part: &Path, dir: &Path, name: &str) -> std::io::Result<String> {
    let mut name = name.to_string();
    if dir.join(&name).exists() {
        name = (1..).map(|i| numbered(&name, i)).find(|n| !dir.join(n).exists()).expect("endless");
    }
    let target = dir.join(&name);
    // Virus scanners open new files for a moment, which blocks a rename on
    // Windows. Trying again shortly after succeeds.
    let mut tries = 0;
    loop {
        match std::fs::rename(part, &target) {
            Ok(()) => break,
            // The folder of a category can be on another drive.
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                let near = part_path(dir, &name);
                std::fs::copy(part, &near).inspect_err(|_| remove_part(&near))?;
                std::fs::rename(&near, &target)?;
                remove_part(part);
                break;
            }
            Err(_) if tries < 20 && cfg!(windows) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
    mark_as_downloaded(&target);
    Ok(name)
}

/// Lets Windows know that the file came from the internet, as browsers do. This
/// is what makes SmartScreen and Office's protected view work.
fn mark_as_downloaded(path: &Path) {
    if cfg!(windows) {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(PathBuf::from(stream), "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
}

/// The same for everything that came out of an archive.
pub fn mark_all_as_downloaded(dir: &Path) {
    if !cfg!(windows) {
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(t) if t.is_dir() => mark_all_as_downloaded(&entry.path()),
            Ok(t) if t.is_file() => mark_as_downloaded(&entry.path()),
            _ => {}
        }
    }
}

/// Moves a part to another folder. To another drive, only the bytes in `done`
/// are copied. If that fails, nothing is left in either place.
pub fn move_part(from: &Path, to: &Path, size: u64, done: &RangeSet) -> bool {
    if std::fs::rename(from, to).is_ok() {
        return true;
    }
    let copied = copy_pieces(from, to, size, done);
    if let Err(e) = &copied {
        tracing::warn!("could not move a started download: {e}");
        remove_part(to);
    }
    remove_part(from);
    copied.is_ok()
}

fn copy_pieces(from: &Path, to: &Path, size: u64, done: &RangeSet) -> std::io::Result<()> {
    let mut old = File::open(from)?;
    let mut new = File::create_new(to)?;
    minzal_engine::make_sparse(&new);
    new.set_len(size)?;
    for piece in done.iter() {
        old.seek(SeekFrom::Start(piece.start))?;
        new.seek(SeekFrom::Start(piece.start))?;
        let len = piece.end - piece.start;
        if std::io::copy(&mut (&mut old).take(len), &mut new)? != len {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    new.sync_all()
}

/// Removes a part, which is a folder for videos.
pub fn remove_part(path: &Path) {
    let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
}

/// Deletes these files, and the folders that are empty then.
pub fn remove_from_folder(dir: &Path, names: &[String]) {
    let mut folders = std::collections::BTreeSet::from([dir.to_path_buf()]);
    for name in names {
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        folders.extend(path.ancestors().skip(1).take_while(|p| p.starts_with(dir)).map(Path::to_path_buf));
    }
    // The inner ones come later in the order.
    folders.iter().rev().for_each(|f| drop(std::fs::remove_dir(f)));
}

/// Moves files to the Recycle Bin. Windows deletes what does not fit, and what
/// is on a drive without one.
#[cfg(windows)]
pub fn throw_away(paths: &[PathBuf]) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    let there: Vec<&PathBuf> = paths.iter().filter(|p| p.is_absolute() && p.is_file()).collect();
    if there.is_empty() {
        return;
    }
    // Each path ends with a zero, and so does the list. Forward slashes are
    // not understood here.
    let mut list: Vec<u16> = there
        .iter()
        .flat_map(|p| p.as_os_str().encode_wide().map(|c| if c == u16::from(b'/') { u16::from(b'\\') } else { c }).chain([0]))
        .collect();
    list.push(0);
    // SAFETY: a structure of numbers and pointers, for which zero is valid.
    let mut what: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    what.wFunc = FO_DELETE;
    what.pFrom = list.as_ptr();
    what.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16;
    // SAFETY: the list outlives the call.
    let code = unsafe { SHFileOperationW(&mut what) };
    if code != 0 {
        tracing::warn!("could not move files to the bin: {code:#x}");
    }
}

/// Moves files to the trash of the desktop, or deletes them where there is none.
#[cfg(not(windows))]
pub fn throw_away(paths: &[PathBuf]) {
    for path in paths.iter().filter(|p| p.is_absolute() && p.is_file()) {
        if let Err(e) = trash::delete(path) {
            tracing::info!("{} cannot go to the trash and is deleted: {e}", path.display());
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_files_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(free_name(d, "a.tar.gz"), "a.tar.gz");
        std::fs::write(d.join("a.tar.gz"), "old").unwrap();
        std::fs::write(part_path(d, "a (1).tar.gz"), "").unwrap();
        assert_eq!(free_name(d, "a.tar.gz"), "a (2).tar.gz");
        std::fs::write(d.join("p"), "new").unwrap();
        assert_eq!(finish(&d.join("p"), d, "a.tar.gz").unwrap(), "a (1).tar.gz");
        assert_eq!(std::fs::read(d.join("a.tar.gz")).unwrap(), b"old");
    }

    #[test]
    fn long_names_keep_their_ending() {
        assert_eq!(shorten("short.txt", 40), "short.txt");
        assert_eq!(shorten("a very long name.tar.gz", 14), "a very.tar.gz");
        assert_eq!(shorten(&"كتاب".repeat(20), 41).chars().count(), 41);
    }

    #[test]
    fn started_downloads_can_go_to_another_drive() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&from, b"0123456789").unwrap();
        let mut done = RangeSet::from_range(0..2);
        done.insert(6..9);
        copy_pieces(&from, &to, 10, &done).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"01\0\0\0\x00678\0");
    }
}
