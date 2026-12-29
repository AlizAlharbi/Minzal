//! Unpacks a finished archive next to it.

use crate::inside::{self, Wanted};
use crate::{Error, Result, files, format_size, process};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zip::result::ZipError;

const ENDINGS: [&str; 12] =
    [".zip", ".7z", ".rar", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz", ".tar.zst", ".cab"];

/// The name without the ending, if this is an archive.
fn stem(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    // The longest wins, so that `a.tar.gz` becomes `a`.
    let ending = ENDINGS.iter().filter(|e| lower.ends_with(*e)).max_by_key(|e| e.len())?;
    Some(&name[..name.len() - ending.len()]).filter(|s| !s.is_empty())
}

pub fn is_archive(name: &str) -> bool {
    stem(name).is_some()
}

/// Unpacks into a new folder named after the archive, and returns that folder.
/// Until everything is there, the folder has the name of an unfinished one.
pub fn unpack(archive: &Path) -> Result<PathBuf> {
    let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stem = stem(&name).ok_or_else(|| Error::Other("This is not an archive that Minzal can unpack".into()))?;
    let dir = archive.parent().unwrap_or(Path::new("."));
    let stem = files::free_name(dir, stem.trim());
    let (work, target) = (files::part_path(dir, &stem), dir.join(&stem));
    std::fs::create_dir(&work)?;
    let result = fill(archive, &work).and_then(|()| {
        files::mark_all_as_downloaded(&work);
        // Many archives hold a single folder. Two inside each other help nobody.
        let inner = only_folder(&work);
        std::fs::rename(inner.as_deref().unwrap_or(&work), &target)?;
        Ok(target)
    });
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Takes the chosen files out of a ZIP of which only their parts are there, and
/// saves them in `dir` as `wanted` says. Returns the name used there, the names
/// of the files in that folder, and their size.
pub(crate) fn take_out(part: &Path, wanted: &Wanted, dir: &Path, name: &str) -> Result<(String, Vec<String>, u64)> {
    let work = files::with_suffix(part);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir(&work)?;
    let single = wanted.files.len() == 1;
    let result = inside::take_out(part, wanted, |name, content| {
        // A single file does not need its folders.
        let name = if single { name.rsplit(['/', '\\']).next().unwrap_or(name) } else { name };
        save(&work, name, false, content)
    })
    .and_then(|()| {
        some_result(&work)?;
        let only = if single { only_entry(&work) } else { only_folder(&work) };
        let from = only.unwrap_or_else(|| work.clone());
        let mut saved = Vec::new();
        let size = list_files(&from, &from, &mut saved)?;
        files::mark_all_as_downloaded(&from);
        Ok((files::finish(&from, dir, name)?, if from.is_file() { Vec::new() } else { saved }, size))
    });
    let _ = std::fs::remove_dir_all(&work);
    if result.is_ok() {
        files::remove_part(part);
    }
    result
}

/// Adds the names of all files below `dir`, relative to `base`, and returns
/// their size.
fn list_files(base: &Path, dir: &Path, all: &mut Vec<String>) -> std::io::Result<u64> {
    if dir.is_file() {
        return Ok(dir.metadata()?.len());
    }
    let mut size = 0;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            size += list_files(base, &path, all)?;
        } else {
            size += path.metadata()?.len();
            all.push(path.strip_prefix(base).unwrap_or(&path).to_string_lossy().into_owned());
        }
    }
    Ok(size)
}

fn fill(archive: &Path, to: &Path) -> Result<()> {
    let name = archive.to_string_lossy().to_ascii_lowercase();
    let ends = |e: &[&str]| e.iter().any(|e| name.ends_with(e));
    let read = if ends(&[".zip"]) {
        unzip(archive, to)
    } else if ends(&[".7z"]) {
        unpack_7z(archive, to)
    } else if ends(&[".tar.gz", ".tgz"]) {
        File::open(archive).map_err(Problem::from).and_then(|f| untar(flate2::read::MultiGzDecoder::new(f), to))
    } else if ends(&[".tar"]) {
        File::open(archive).map_err(Problem::from).and_then(|f| untar(BufReader::new(f), to))
    } else {
        Err(Problem::Unknown)
    };
    match read {
        Err(Problem::Unknown) => clear(to)?,
        Err(Problem::Told(e)) => return Err(e),
        Ok(()) => return some_result(to),
    }
    // Windows has brought this program since 2018. It refuses to write outside
    // of the folder. Older versions cannot read RAR.
    for mut c in programs(archive, to)? {
        process::hide_window(&mut c);
        let done = c.stdout(Stdio::null()).stderr(Stdio::null()).status();
        if done.is_ok_and(|s| s.success()) {
            return some_result(to);
        }
        clear(to)?;
    }
    Err(Error::Other("This archive could not be unpacked. It may need a password or another program, such as 7-Zip".into()))
}

fn some_result(dir: &Path) -> Result<()> {
    match std::fs::read_dir(dir)?.next() {
        Some(_) => Ok(()),
        None => Err(Error::Other("There is nothing in this archive, or it is damaged".into())),
    }
}

fn programs(archive: &Path, to: &Path) -> Result<Vec<Command>> {
    let folder = |variable: &str| std::env::var_os(variable).map(PathBuf::from);
    let tar = match folder("SystemRoot").filter(|_| cfg!(windows)) {
        Some(root) => root.join("System32").join("tar.exe"),
        None => "tar".into(),
    };
    let mut tar = Command::new(tar);
    // Windows' version only understands names in the language of the system, so
    // it gets to see none.
    tar.args(["-xf", "-"]).current_dir(to).stdin(File::open(archive)?);
    let mut all = vec![tar];
    let seven = folder("ProgramFiles").map(|p| p.join("7-Zip").join("7z.exe")).filter(|p| p.exists());
    if let Some(seven) = seven {
        let mut out = std::ffi::OsString::from("-o");
        out.push(to);
        let mut c = Command::new(seven);
        // Without a password it would ask for one and wait.
        c.args(["x", "-y", "-p-"]).arg(out).arg("--").arg(archive).stdin(Stdio::null());
        all.push(c);
    }
    Ok(all)
}

enum Problem {
    /// Another program may know this kind.
    Unknown,
    Told(Error),
}

impl From<ZipError> for Problem {
    fn from(e: ZipError) -> Self {
        match e {
            ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED) => told(NEEDS_PASSWORD),
            ZipError::Io(e) => Problem::Told(e.into()),
            ZipError::UnsupportedArchive(_) => Problem::Unknown,
            e => told(&format!("This archive is damaged: {e}")),
        }
    }
}

impl From<std::io::Error> for Problem {
    fn from(e: std::io::Error) -> Self {
        Problem::Told(e.into())
    }
}

fn told(text: &str) -> Problem {
    Problem::Told(Error::Other(text.into()))
}

const NEEDS_PASSWORD: &str = "This archive needs a password. Open it to enter it";

fn unzip(archive: &Path, to: &Path) -> Result<(), Problem> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(archive)?))?;
    enough_room(zip.decompressed_size().unwrap_or(0), to)?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        if !file.is_symlink() {
            let (name, is_dir) = (file.name().to_string(), file.is_dir());
            save(to, &name, is_dir, &mut file)?;
        }
    }
    Ok(())
}

fn unpack_7z(archive: &Path, to: &Path) -> Result<(), Problem> {
    use sevenz_rust2::Error as Bad;
    let sort = |e: Bad| match e {
        Bad::PasswordRequired | Bad::MaybeBadPassword(_) => told(NEEDS_PASSWORD),
        Bad::Io(e, _) if e.raw_os_error().is_some() => Problem::Told(e.into()),
        Bad::ChecksumVerificationFailed | Bad::NextHeaderCrcMismatch | Bad::BadSignature(_) => told("This archive is damaged"),
        _ => Problem::Unknown,
    };
    let file = BufReader::new(File::open(archive)?);
    let mut reader = sevenz_rust2::ArchiveReader::new(file, sevenz_rust2::Password::empty()).map_err(sort)?;
    enough_room(reader.archive().files.iter().map(|f| u128::from(f.size)).sum(), to)?;
    reader
        .for_each_entries(|entry, content| {
            if !entry.is_anti_item {
                save(to, &entry.name, entry.is_directory, content)?;
            }
            Ok(true)
        })
        .map_err(sort)
}

fn untar(from: impl Read, to: &Path) -> Result<(), Problem> {
    for entry in tar::Archive::new(from).entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_file() || kind.is_dir() || kind.is_contiguous() || kind.is_gnu_sparse() {
            let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            save(to, &name, kind.is_dir(), &mut entry)?;
        }
    }
    Ok(())
}

fn enough_room(needed: u128, to: &Path) -> Result<(), Problem> {
    let free = minzal_engine::free_space(&to.join("x")).unwrap_or(u64::MAX);
    if needed > u128::from(free) {
        return Err(told(&format!("Not enough room: {} are needed", format_size(needed.min(u128::from(u64::MAX)) as u64))));
    }
    Ok(())
}

/// Writes one file or folder of an archive. What would lead out of `to` is left
/// out.
fn save(to: &Path, name: &str, is_dir: bool, content: &mut dyn Read) -> std::io::Result<()> {
    let parts: Vec<&str> = name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.is_empty() || parts.contains(&"..") {
        return Ok(());
    }
    let mut path = to.to_path_buf();
    path.extend(parts.into_iter().map(minzal_engine::naming::sanitize));
    if is_dir {
        return std::fs::create_dir_all(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::io::copy(content, &mut File::create(path)?).map(drop)
}

fn clear(dir: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(dir)?;
    std::fs::create_dir(dir)
}

fn only_folder(dir: &Path) -> Option<PathBuf> {
    only_entry(dir).filter(|p| p.is_dir())
}

fn only_entry(dir: &Path) -> Option<PathBuf> {
    let mut all = std::fs::read_dir(dir).ok()?.flatten();
    let first = all.next()?;
    all.next().is_none().then(|| first.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn archive(path: &Path, files: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, text) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        n.sort();
        n
    }

    #[test]
    fn knows_archives_by_name() {
        assert_eq!(stem("Setup.TAR.gz"), Some("Setup"));
        assert_eq!(stem("a.b.zip"), Some("a.b"));
        assert_eq!((stem("notes.txt"), stem(".zip"), stem("photo.gz")), (None, None, None));
    }

    #[test]
    fn unpacks_into_its_own_folder_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("كتاب.zip");
        archive(&zip, &[("واحد.txt", "1"), ("sub/two.txt", "2")]);
        assert_eq!(unpack(&zip).unwrap(), dir.path().join("كتاب"));
        assert_eq!(std::fs::read_to_string(dir.path().join("كتاب/sub/two.txt")).unwrap(), "2");
        assert_eq!(unpack(&zip).unwrap(), dir.path().join("كتاب (1)"));
        assert_eq!(names(dir.path()), ["كتاب", "كتاب (1)", "كتاب.zip"]);
    }

    #[test]
    fn a_single_folder_is_not_put_into_another() {
        let dir = tempfile::tempdir().unwrap();
        archive(&dir.path().join("app-1.0.zip"), &[("app/a.txt", "a"), ("app/b.txt", "b")]);
        let out = unpack(&dir.path().join("app-1.0.zip")).unwrap();
        assert_eq!(names(&out), ["a.txt", "b.txt"]);
    }

    #[test]
    fn names_cannot_lead_out_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        archive(&dir.path().join("bad.zip"), &[("../out.txt", "x"), ("/abs.txt", "x"), ("good.txt", "x"), ("c:evil", "x")]);
        let out = unpack(&dir.path().join("bad.zip")).unwrap();
        assert_eq!(names(dir.path()), ["bad", "bad.zip"]);
        assert!(out.join("good.txt").exists() && !out.join("c:evil").exists());
    }

    #[test]
    fn a_damaged_archive_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("broken.zip");
        std::fs::write(&zip, b"PK\x03\x04 this is no archive").unwrap();
        assert!(unpack(&zip).is_err());
        assert_eq!(names(dir.path()), ["broken.zip"]);
    }

    fn tar_gz(path: &Path, files: &[(&str, &str)]) {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(File::create(path).unwrap(), Default::default()));
        for (name, text) in files {
            let mut head = tar::Header::new_gnu();
            head.set_size(text.len() as u64);
            head.set_mode(0o644);
            tar.append_data(&mut head, name, text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn other_kinds_keep_arabic_names_too() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}.txt", "درس".repeat(30));
        tar_gz(&dir.path().join("كتاب.tar.gz"), &[("واحد.txt", "1"), (&long, "2")]);
        let out = unpack(&dir.path().join("كتاب.tar.gz")).unwrap();
        assert_eq!(names(&out).len(), 2);
        assert_eq!(std::fs::read_to_string(out.join("واحد.txt")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(out.join(long)).unwrap(), "2");

        std::fs::write(dir.path().join("سبعة.7z"), include_bytes!("../tests/arabic.7z")).unwrap();
        let out = unpack(&dir.path().join("سبعة.7z")).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("مجلد/واحد.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(out.join("two.txt")).unwrap(), "two\n");
    }

    #[test]
    fn the_program_of_the_system_does_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let made = Command::new("tar").current_dir(dir.path()).args(["-cf", "x.tar", "a.txt"]).status();
        assert!(made.unwrap().success());
        // Its name says that it is something else, so Minzal does not read it.
        let archive = dir.path().join("كتاب.tar.xz");
        std::fs::rename(dir.path().join("x.tar"), &archive).unwrap();
        assert_eq!(names(&unpack(&archive).unwrap()), ["a.txt"]);
    }
}
