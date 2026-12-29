//! Looks into a ZIP on a server and takes only some of its files.
//!
//! The list of files is at the end of a ZIP, so a small request shows it. The
//! engine then downloads only the parts that hold the chosen files, into a file
//! that is as long as the whole archive, and `unpack` takes them out of it.

use crate::{Error, Result};
use flate2::Crc;
use flate2::read::DeflateDecoder;
use minzal_engine::{Net, RangeSet, RequestOptions, fetch_part};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;

/// The end record, the longest comment, and the records of large archives.
const TAIL: u64 = 22 + 0xFFFF + 20 + 56;
const LONGEST_LIST: u64 = 64 * 1024 * 1024;
/// Smaller gaps between wanted files are downloaded too. A request of their own
/// for what follows would take longer.
const SMALL_GAP: u64 = 128 * 1024;

/// What is in a ZIP.
#[derive(Debug, Clone, PartialEq)]
pub struct Contents {
    pub files: Vec<Entry>,
    /// Of the archive.
    pub size: u64,
    /// Where the list of files begins.
    list: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// With its folders, separated by `/`.
    pub name: String,
    /// Unpacked.
    pub size: u64,
    packed: u64,
    start: u64,
    crc: u32,
    method: u16,
}

/// The files of a ZIP that are wanted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wanted {
    /// Positions in `Contents::files`.
    pub files: Vec<usize>,
    /// Of the archive.
    pub size: u64,
    /// Parts of the archive that are not needed.
    pub skip: RangeSet,
    /// The file, or the folder for several.
    pub name: String,
    /// What was saved in that folder, to delete it again if asked.
    pub saved: Vec<String>,
}

pub fn is_zip(name: &str) -> bool {
    name.len() > 4 && name.to_ascii_lowercase().ends_with(".zip")
}

impl Wanted {
    /// How much is downloaded.
    pub fn amount(&self) -> u64 {
        self.size - self.skip.len()
    }

    /// The name to save under, and one whose ending tells what it is.
    pub fn names(&self, chosen: Option<&str>) -> (String, String) {
        let single = self.files.len() == 1;
        let mut name = match chosen {
            Some(c) if is_zip(c) => c[..c.len() - 4].trim_end().to_string(),
            Some(c) => c.to_string(),
            None => self.name.clone(),
        };
        if !single {
            return (name, "a.zip".into());
        }
        let ending = Path::new(&self.name).extension().map(|e| e.to_string_lossy().into_owned());
        if let Some(e) = ending.filter(|_| Path::new(&name).extension().is_none()) {
            name = format!("{name}.{e}");
        }
        (name.clone(), name)
    }
}

impl Contents {
    /// Asks the server for the list of files.
    pub(crate) async fn ask(net: &Net, url: &Url, options: &RequestOptions, size: u64) -> Result<Self> {
        let tail_start = size.saturating_sub(TAIL);
        let tail = fetch_part(net, url, options, tail_start..size).await?;
        let place = Place::find(&tail, tail_start).ok_or_else(unreadable)?;
        let list = if place.start >= tail_start {
            tail[(place.start - tail_start) as usize..][..place.len as usize].to_vec()
        } else {
            fetch_part(net, url, options, place.start..place.start + place.len).await?
        };
        Self::parse(&list, &place, size)
    }

    fn of_file(file: &mut File) -> Result<Self> {
        let size = file.metadata()?.len();
        let mut read = |from: u64, len: u64| -> Result<Vec<u8>> {
            let mut data = vec![0; len as usize];
            file.seek(SeekFrom::Start(from))?;
            file.read_exact(&mut data)?;
            Ok(data)
        };
        let tail_start = size.saturating_sub(TAIL);
        let place = Place::find(&read(tail_start, size - tail_start)?, tail_start).ok_or_else(unreadable)?;
        Self::parse(&read(place.start, place.len)?, &place, size)
    }

    fn parse(list: &[u8], place: &Place, size: u64) -> Result<Self> {
        let mut files = Vec::new();
        let mut rest = list;
        while rest.len() >= 46 && rest.starts_with(b"PK\x01\x02") {
            let (name_len, extra_len, comment_len) = (u16_at(rest, 28), u16_at(rest, 30), u16_at(rest, 32));
            let end = 46 + name_len as usize + extra_len as usize + comment_len as usize;
            if rest.len() < end {
                return Err(unreadable());
            }
            let name = &rest[46..46 + name_len as usize];
            let extra = &rest[46 + name_len as usize..][..extra_len as usize];
            let (flags, method) = (u16_at(rest, 8), u16_at(rest, 10));
            let mut entry = Entry {
                name: String::new(),
                size: u32_at(rest, 24).into(),
                packed: u32_at(rest, 20).into(),
                start: u32_at(rest, 42).into(),
                crc: u32_at(rest, 16),
                method,
            };
            entry.enlarge(extra);
            entry.name = name_of(name, flags & 0x800 != 0, extra);
            entry.start = entry.start.checked_add(place.shift).filter(|s| *s < place.start).ok_or_else(unreadable)?;
            rest = &rest[end..];
            if entry.name.ends_with(['/', '\\']) {
                continue;
            }
            if flags & 1 != 0 {
                return Err(Error::Other("This ZIP has a password, so only all of it can be downloaded".into()));
            }
            if !matches!(method, 0 | 8) {
                return Err(Error::Other("This ZIP is packed in a rare way, so only all of it can be downloaded".into()));
            }
            files.push(entry);
        }
        if files.is_empty() {
            return Err(Error::Other("There are no files in this ZIP".into()));
        }
        Ok(Self { files, size, list: place.start })
    }

    /// Works out what has to be downloaded for some of the files. `archive` is
    /// the name of the ZIP.
    pub fn choose(&self, files: Vec<usize>, archive: &str) -> Wanted {
        let mut starts: Vec<u64> = self.files.iter().map(|f| f.start).collect();
        starts.push(self.list);
        starts.sort_unstable();
        let mut needed = RangeSet::from_range(self.list..self.size);
        needed.insert(self.size.saturating_sub(TAIL)..self.size);
        for f in files.iter().filter_map(|i| self.files.get(*i)) {
            // Up to where the next one begins. How long the part before the
            // contents is, only the archive itself says.
            let next = starts[starts.partition_point(|s| *s <= f.start)];
            needed.insert(f.start..next);
        }
        let mut skip = RangeSet::new();
        needed.complement(self.size).iter().filter(|r| r.end - r.start > SMALL_GAP).for_each(|r| skip.insert(r));
        let name = match files[..] {
            [only] => self.files.get(only).map_or("", |f| f.base_name()).to_string(),
            _ if is_zip(archive) => archive[..archive.len() - 4].trim_end().to_string(),
            _ => archive.to_string(),
        };
        Wanted { files, size: self.size, skip, name: minzal_engine::naming::sanitize(&name), saved: Vec::new() }
    }
}

impl Entry {
    pub fn base_name(&self) -> &str {
        self.name.rsplit(['/', '\\']).next().unwrap_or(&self.name)
    }

    /// Reads the larger numbers of large archives.
    fn enlarge(&mut self, extra: &[u8]) {
        let Some(mut more) = extra_field(extra, 1) else { return };
        for field in [&mut self.size, &mut self.packed, &mut self.start] {
            if *field == u64::from(u32::MAX) && more.len() >= 8 {
                *field = u64_at(more, 0);
                more = &more[8..];
            }
        }
    }
}

/// Opens the chosen files in an archive of which only their parts are there.
/// `save` gets the name, the size and the contents of each.
pub(crate) fn take_out(archive: &Path, wanted: &Wanted, mut save: impl FnMut(&str, &mut dyn Read) -> std::io::Result<()>) -> Result<()> {
    let mut file = File::open(archive)?;
    let contents = Contents::of_file(&mut file)?;
    let entries: Vec<&Entry> = wanted.files.iter().filter_map(|i| contents.files.get(*i)).collect();
    let needed: u64 = entries.iter().fold(0, |sum, e| sum.saturating_add(e.size));
    let free = minzal_engine::free_space(archive).unwrap_or(u64::MAX);
    if needed > free {
        return Err(minzal_engine::Error::DiskFull { needed, free }.into());
    }
    for e in entries {
        let mut head = [0; 30];
        file.seek(SeekFrom::Start(e.start))?;
        file.read_exact(&mut head)?;
        if !head.starts_with(b"PK\x03\x04") {
            return Err(damaged(&e.name));
        }
        file.seek(SeekFrom::Current(i64::from(u16_at(&head, 26)) + i64::from(u16_at(&head, 28))))?;
        let packed = BufReader::with_capacity(128 * 1024, (&mut file).take(e.packed));
        let unpacked: Box<dyn Read> = if e.method == 8 { Box::new(DeflateDecoder::new(packed)) } else { Box::new(packed) };
        // One byte more shows that there is more than there should be.
        let mut checked = Checked { from: unpacked.take(e.size.saturating_add(1)), crc: Crc::new(), len: 0 };
        save(&e.name, &mut checked)?;
        if (checked.len, checked.crc.sum()) != (e.size, e.crc) {
            return Err(damaged(&e.name));
        }
    }
    Ok(())
}

struct Checked<R> {
    from: R,
    crc: Crc,
    len: u64,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(buf)?;
        self.crc.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

fn unreadable() -> Error {
    Error::Other("The list of files in this ZIP cannot be read".into())
}

fn damaged(name: &str) -> Error {
    Error::Other(format!("{name} is damaged in this ZIP"))
}

/// Where the list of files is.
#[derive(Debug, PartialEq)]
struct Place {
    start: u64,
    len: u64,
    /// Something was put in front of the archive after it was made, so all its
    /// positions are too small by this much.
    shift: u64,
}

impl Place {
    /// `tail` is the end of the archive, from `tail_start` on.
    fn find(tail: &[u8], tail_start: u64) -> Option<Self> {
        let is_end = |i: &usize| tail[*i..].starts_with(b"PK\x05\x06") && u16_at(tail, i + 20) as usize == tail.len() - i - 22;
        let end = (0..=tail.len().checked_sub(22)?).rev().find(is_end)?;
        let (mut len, mut start) = (u64::from(u32_at(tail, end + 12)), u64::from(u32_at(tail, end + 16)));
        let mut after = end;
        // Large archives have another record, and one that says where that is.
        if let Some(pointer) = end.checked_sub(20).filter(|p| tail[*p..].starts_with(b"PK\x06\x07")) {
            let found = (0..=pointer.checked_sub(56)?).rev().find(|i| tail[*i..].starts_with(b"PK\x06\x06"))?;
            (len, start) = (u64_at(tail, found + 40), u64_at(tail, found + 48));
            after = found;
        }
        let real = (tail_start + after as u64).checked_sub(len)?;
        let shift = real.checked_sub(start)?;
        (len <= LONGEST_LIST).then_some(Self { start: real, len, shift })
    }
}

/// The contents of one of the additional fields of an entry.
fn extra_field(mut extra: &[u8], wanted: u16) -> Option<&[u8]> {
    while extra.len() >= 4 {
        let (id, len) = (u16_at(extra, 0), u16_at(extra, 2) as usize);
        let field = extra.get(4..4 + len)?;
        if id == wanted {
            return Some(field);
        }
        extra = &extra[4 + len..];
    }
    None
}

fn name_of(raw: &[u8], is_utf8: bool, extra: &[u8]) -> String {
    // The name again in Unicode, for programs that know about it.
    if let Some(f) = extra_field(extra, 0x7075).filter(|f| f.len() > 5 && f[0] == 1) {
        let mut crc = Crc::new();
        crc.update(raw);
        if crc.sum() == u32_at(f, 1)
            && let Ok(name) = std::str::from_utf8(&f[5..])
        {
            return name.to_string();
        }
    }
    match std::str::from_utf8(raw) {
        Ok(name) => name.to_string(),
        Err(_) if is_utf8 => String::from_utf8_lossy(raw).into_owned(),
        Err(_) => raw.iter().map(|b| if *b < 128 { *b as char } else { HIGH.chars().nth(*b as usize - 128).unwrap_or('_') }).collect(),
    }
}

/// The upper half of code page 437, which ZIP uses without the mark for UTF-8.
const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("four bytes"))
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("eight bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    fn noise(len: usize, seed: u8) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(seed);
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn make(files: &[(&str, &[u8])], large: bool) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (i, (name, data)) in files.iter().enumerate() {
            let how = if i % 2 == 0 { CompressionMethod::Deflated } else { CompressionMethod::Stored };
            let options = SimpleFileOptions::default().compression_method(how).large_file(large);
            if name.ends_with('/') {
                zip.add_directory(*name, options).unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        let _ = zip.set_comment("PK\x05\x06 is in this comment");
        zip.finish().unwrap().into_inner()
    }

    fn contents(zip: &[u8]) -> Result<(tempfile::TempDir, Contents)> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.zip"), zip).unwrap();
        let c = Contents::of_file(&mut File::open(dir.path().join("a.zip")).unwrap())?;
        Ok((dir, c))
    }

    #[test]
    fn some_files_need_only_their_part() {
        let (a, b, c) = (noise(900_000, 1), noise(700_000, 2), b"text ".repeat(1000));
        let zip = make(&[("course/", b""), ("course/واحد.bin", &a), ("course/two.bin", &b), ("three.txt", &c)], false);
        // Something in front of it does not matter.
        let mut shifted = b"a program in front".repeat(1000);
        shifted.extend(&zip);
        for zip in [zip, shifted, make(&[("x/", b""), ("course/واحد.bin", &a), ("course/two.bin", &b), ("three.txt", &c)], true)] {
            let (dir, all) = contents(&zip).unwrap();
            let names: Vec<_> = all.files.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["course/واحد.bin", "course/two.bin", "three.txt"]);
            assert_eq!(all.files[1].size, 700_000);

            let wanted = all.choose(vec![1, 2], "My course.zip");
            assert_eq!(wanted.name, "My course");
            assert!((700_000..780_000).contains(&wanted.amount()), "{}", wanted.amount());
            // What is skipped is zero in the real download.
            let mut partial = zip.clone();
            wanted.skip.iter().for_each(|r| partial[r.start as usize..r.end as usize].fill(0));
            let part = dir.path().join("part");
            std::fs::write(&part, partial).unwrap();
            let mut got = Vec::new();
            let mut save = |name: &str, r: &mut dyn Read| {
                let mut data = Vec::new();
                r.read_to_end(&mut data)?;
                got.push((name.to_string(), data));
                Ok(())
            };
            take_out(&part, &wanted, &mut save).unwrap();
            assert!(got == [("course/two.bin".to_string(), b.clone()), ("three.txt".into(), c.clone())]);
            let other = Wanted { files: vec![0], ..wanted };
            assert!(take_out(&part, &other, |_, r| std::io::copy(r, &mut std::io::sink()).map(drop)).is_err());
        }
    }

    #[test]
    fn names_to_save_under() {
        let zip = make(&[("a/film.mp4", b"1"), ("b.txt", b"2")], false);
        let (_dir, all) = contents(&zip).unwrap();
        let one = all.choose(vec![0], "x.zip");
        assert_eq!(one.names(None), ("film.mp4".into(), "film.mp4".into()));
        assert_eq!(one.names(Some("mine.zip")).0, "mine.mp4");
        assert_eq!(one.names(Some("mine.mkv")).0, "mine.mkv");
        let two = all.choose(vec![0, 1], "x.zip");
        assert_eq!(two.names(None), ("x".into(), "a.zip".into()));
        assert_eq!(two.names(Some("Films.zip")).0, "Films");
    }

    #[test]
    fn what_is_no_zip_is_refused() {
        assert!(contents(b"").is_err());
        assert!(contents(&noise(100_000, 3)).is_err());
        assert!(contents(&make(&[], false)).is_err());
        let mut zip = make(&[("a.txt", b"hello")], false);
        // Positions outside of the archive.
        let list = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        zip[list + 42..list + 46].copy_from_slice(&[0xF0, 0xFF, 0xFF, 0x00]);
        assert!(contents(&zip).is_err());
    }

    #[test]
    fn old_names_are_readable() {
        assert_eq!(name_of(&[b'M', 0x81, b'l'], false, &[]), "Mül");
        assert_eq!(HIGH.chars().count(), 128);
    }
}
