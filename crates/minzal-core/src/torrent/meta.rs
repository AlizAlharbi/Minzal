//! What a torrent contains, with names made safe for this computer.

use crate::{Error, Result};
use minzal_engine::naming;
use librqbit::{ByteBuf, ValidatedTorrentMetaV1Info};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use url::Url;

/// Larger torrent files than this do not exist in practice.
pub const MAX_FILE: usize = 32 * 1024 * 1024;

pub struct Torrent {
    /// 40 hex digits. Names the torrent all over the world.
    pub hash: String,
    pub name: String,
    pub files: Vec<TorrentFile>,
    /// One plain file, not a folder.
    pub single: bool,
    /// Only the torrent's own trackers may be asked for other people.
    pub private: bool,
    pub trackers: Vec<String>,
    pub bytes: Vec<u8>,
    info: Range<usize>,
    piece: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentFile {
    /// Inside the torrent's folder.
    pub path: PathBuf,
    pub size: u64,
    /// Where the file begins if all files are laid end to end.
    pub offset: u64,
    /// Filler that only aligns the next file. Never written to disk.
    pub padding: bool,
}

/// The pieces that a choice of files needs.
pub struct Selection {
    pieces: Vec<Range<u64>>,
    piece: u64,
    total: u64,
    pub size: u64,
}

impl Torrent {
    pub fn parse(bytes: Vec<u8>) -> Result<Self> {
        let bad = |why: String| Error::Other(format!("This torrent file cannot be read: {why}"));
        let (hash, info, trackers, name, files, single, private, piece) = {
            let t = librqbit::torrent_from_bytes(&bytes).map_err(|e| bad(e.to_string()))?;
            let raw = t.info.raw_bytes.as_ref();
            let start = raw.as_ptr() as usize - bytes.as_ptr() as usize;
            let mut seen = HashSet::new();
            let trackers: Vec<String> = t
                .iter_announce()
                .filter_map(|a| std::str::from_utf8(a.as_ref()).ok())
                .filter(|a| Url::parse(a).is_ok() && seen.insert(a.to_string()))
                .map(Into::into)
                .collect();
            let hash = t.info_hash.as_string();
            let info = t.info.data.validate().map_err(|e| bad(e.to_string()))?;
            let raw_info = info.info();
            let (single, private, piece) = (raw_info.length.is_some(), raw_info.private, raw_info.piece_length);
            let name = naming::sanitize(&info.name_or_else(|| hash.as_str()));
            (hash.clone(), start..start + raw.len(), trackers, name, list(&info), single, private, u64::from(piece))
        };
        Ok(Self { hash, name, files, single, private, trackers, bytes, info, piece })
    }

    pub fn size(&self) -> u64 {
        self.files.last().map_or(0, |f| f.offset + f.size)
    }

    /// The bytes of the chosen files.
    pub fn size_of(&self, only: Option<&[usize]>) -> u64 {
        self.wanted(only).map(|(_, f)| f.size).sum()
    }

    /// The chosen files, without padding.
    pub fn wanted<'a>(&'a self, only: Option<&'a [usize]>) -> impl Iterator<Item = (usize, &'a TorrentFile)> {
        self.files.iter().enumerate().filter(move |(i, f)| !f.padding && only.is_none_or(|o| o.contains(i)))
    }

    /// An address that finds this torrent again.
    pub fn magnet(&self) -> String {
        // The trackers of private torrents contain the user's own key.
        let trackers: &[String] = if self.private { &[] } else { &self.trackers };
        magnet(&self.hash, &self.name, trackers)
    }

    /// The same torrent with only those trackers that a proxy can reach.
    pub fn for_proxy(&self) -> Vec<u8> {
        let mut out = b"d13:announce-listl".to_vec();
        for t in self.trackers.iter().filter(|t| t.starts_with("http")) {
            out.extend(format!("l{}:{t}e", t.len()).bytes());
        }
        out.extend(b"e4:info");
        out.extend(&self.bytes[self.info.clone()]);
        out.push(b'e');
        out
    }

    pub fn select(&self, only: Option<&[usize]>) -> Selection {
        let total = self.size();
        let mut pieces: Vec<Range<u64>> = Vec::new();
        for (_, f) in self.wanted(only).filter(|(_, f)| f.size > 0) {
            let (first, end) = (f.offset / self.piece, (f.offset + f.size).div_ceil(self.piece));
            match pieces.last_mut() {
                Some(last) if first <= last.end => last.end = last.end.max(end),
                _ => pieces.push(first..end),
            }
        }
        let mut s = Selection { pieces, piece: self.piece, total, size: 0 };
        s.size = s.pieces.iter().map(|r| s.at(r.end) - s.at(r.start)).sum();
        s
    }
}

impl Selection {
    /// Where a piece begins in the torrent.
    fn at(&self, piece: u64) -> u64 {
        (piece * self.piece).min(self.total)
    }

    /// Finished stretches, measured in chosen bytes only. `have` has one bit
    /// per piece, highest bit first.
    pub fn done(&self, have: &[u8]) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut pos = 0;
        for piece in self.pieces.iter().cloned().flatten() {
            let len = self.at(piece + 1) - self.at(piece);
            if have.get(piece as usize / 8).is_some_and(|b| b & (0x80 >> (piece % 8)) != 0) {
                match out.last_mut() {
                    Some(last) if last.1 == pos => last.1 += len,
                    _ => out.push((pos, pos + len)),
                }
            }
            pos += len;
        }
        out
    }
}

fn list(info: &ValidatedTorrentMetaV1Info<ByteBuf<'_>>) -> Vec<TorrentFile> {
    let mut taken = HashSet::new();
    let mut offset = 0;
    info.iter_file_details()
        .map(|f| {
            let padding = f.attrs().padding;
            let parts: Vec<String> = f.filename.iter_components().map(|c| naming::sanitize(&c)).collect();
            let mut path: PathBuf = parts.iter().collect();
            // Two names may become one here, for example "A?" and "A*", or "a"
            // and "A" on Windows.
            let mut n = 1;
            while !padding && !taken.insert(path.to_string_lossy().to_lowercase()) {
                let last = parts.last().map_or("", String::as_str);
                path.set_file_name(crate::files::numbered(last, n));
                n += 1;
            }
            let file = TorrentFile { path, size: f.len, offset, padding };
            offset += f.len;
            file
        })
        .collect()
}

pub fn is_magnet(url: &str) -> bool {
    url.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
}

/// What a magnet link says: the hash, a name if it has one, trackers, and
/// people to ask first.
pub struct Magnet {
    pub hash: String,
    pub name: Option<String>,
    pub trackers: Vec<String>,
    pub peers: Vec<std::net::SocketAddr>,
}

impl Magnet {
    pub fn parse(link: &str) -> Result<Self> {
        let bad = |why: &str| Error::Other(format!("This magnet link cannot be used: {why}"));
        let url = Url::parse(link.trim()).map_err(|_| bad("it is not complete"))?;
        // Some sites number the parts, as in "tr.1".
        let values = |key: &'static str| {
            url.query_pairs().filter(move |(k, _)| k.split('.').next() == Some(key)).map(|(_, v)| v.into_owned())
        };
        let hash = values("xt").find_map(|x| {
            let h = x.get(..9).filter(|p| p.eq_ignore_ascii_case("urn:btih:")).and(x.get(9..))?;
            librqbit::dht::Id20::from_str(&h.to_ascii_uppercase()).ok()
        });
        let hash = match hash {
            Some(h) => h.as_string(),
            None if values("xt").any(|x| x.starts_with("urn:btmh:")) => {
                return Err(bad("it is for the newer BitTorrent v2 only, which is not supported"));
            }
            None => return Err(bad("it does not name a torrent")),
        };
        Ok(Self {
            hash,
            name: values("dn").find(|n| !n.trim().is_empty()).map(|n| naming::sanitize(&n)),
            trackers: values("tr").filter(|t| Url::parse(t).is_ok()).collect(),
            peers: url.query_pairs().filter(|(k, _)| k == "x.pe").filter_map(|(_, v)| v.parse().ok()).collect(),
        })
    }

    /// Rebuilt from its parts, without trackers that a proxy cannot reach.
    pub fn link(&self, through_proxy: bool) -> String {
        let trackers: Vec<String> =
            self.trackers.iter().filter(|t| !through_proxy || t.starts_with("http")).cloned().collect();
        magnet(&self.hash, self.name.as_deref().unwrap_or(""), &trackers)
    }
}

fn magnet(hash: &str, name: &str, trackers: &[String]) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    if !name.is_empty() {
        q.append_pair("dn", name);
    }
    q.extend_pairs(trackers.iter().map(|t| ("tr", t)));
    let rest = q.finish().replace('+', "%20");
    format!("magnet:?xt=urn:btih:{hash}{}{rest}", if rest.is_empty() { "" } else { "&" })
}

/// Reads a `.torrent` file from this computer.
pub fn read(path: &Path) -> Result<Vec<u8>> {
    let size = std::fs::metadata(path)?.len();
    if size > MAX_FILE as u64 {
        return Err(Error::Other("This file is too large to be a torrent file".into()));
    }
    Ok(std::fs::read(path)?)
}

use std::str::FromStr;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn text(s: &str) -> String {
        format!("{}:{s}", s.len())
    }

    /// A torrent with these files and pieces of 16 KB.
    pub fn sample(files: &[(&str, u64)]) -> Vec<u8> {
        let total: u64 = files.iter().map(|f| f.1).sum();
        let list: String = files
            .iter()
            .map(|(p, n)| format!("d6:lengthi{n}e4:pathl{}ee", p.split('|').map(text).collect::<String>()))
            .collect();
        let hashes = "x".repeat(20 * total.div_ceil(16384) as usize);
        let trackers = ["http://t/a", "udp://t:1/a"].map(|t| format!("l{}e", text(t))).concat();
        format!(
            "d13:announce-listl{trackers}e4:infod5:filesl{list}e4:name{}12:piece lengthi16384e6:pieces{}ee",
            text("My: files"),
            text(&hashes)
        )
        .into_bytes()
    }

    #[test]
    fn names_cannot_leave_the_folder() {
        let t = Torrent::parse(sample(&[("C:|Windows|a.txt", 5), ("dir|b?.txt", 5), ("dir|b*.txt", 5), ("CON", 1)])).unwrap();
        let paths: Vec<_> = t.files.iter().map(|f| f.path.to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(paths, ["C_/Windows/a.txt", "dir/b_.txt", "dir/b_ (1).txt", "_CON"]);
        assert_eq!(t.name, "My_ files");
        assert!(Torrent::parse(sample(&[("..|a.txt", 5)])).is_err());
        assert!(Torrent::parse(b"<html>".to_vec()).is_err());
    }

    #[test]
    fn progress_counts_only_chosen_files() {
        let k = 16384;
        // Pieces: a has 0 and half of 1, b the rest of 1 to 3, c has 4.
        let t = Torrent::parse(sample(&[("a", k + k / 2), ("b", 2 * k + k / 2), ("c", 100)])).unwrap();
        let all = t.select(None);
        assert_eq!(all.size, 4 * k + 100);
        assert_eq!(all.done(&[0b1100_1000]), [(0, 2 * k), (4 * k, 4 * k + 100)]);
        let some = t.select(Some(&[0, 2]));
        assert_eq!(some.size, 2 * k + 100);
        assert_eq!(some.done(&[0b0101_1000]), [(k, 2 * k + 100)]);
        assert_eq!(t.size_of(Some(&[0, 2])), k + k / 2 + 100);
    }

    #[test]
    fn a_proxy_gets_only_web_trackers() {
        let t = Torrent::parse(sample(&[("a", 5)])).unwrap();
        let p = Torrent::parse(t.for_proxy()).unwrap();
        assert_eq!((p.hash, p.trackers), (t.hash, vec!["http://t/a".to_string()]));
    }

    #[test]
    fn magnets() {
        let hex = "08ada5a7a6183aae1e09d831df6748d566095a10";
        let m = Magnet::parse(&format!(
            "MAGNET:?xt=urn:btih:{}&dn=Big+Film%3f&tr.1=http%3A%2F%2Ft%2Fa&tr=udp%3A%2F%2Ft%3A1&x.pe=1.2.3.4:5",
            hex.to_uppercase()
        ))
        .unwrap();
        assert_eq!((m.hash.as_str(), m.name.as_deref()), (hex, Some("Big Film_")));
        assert_eq!((m.trackers.len(), m.peers.len()), (2, 1));
        assert_eq!(m.link(true), format!("magnet:?xt=urn:btih:{hex}&dn=Big%20Film_&tr=http%3A%2F%2Ft%2Fa"));
        assert!(Magnet::parse("magnet:?xt=urn:btih:BCW2LJ5GDA5K4HQJ3AY56Z2I2VTASWQQ").is_ok(), "base 32");
        assert!(Magnet::parse("magnet:?dn=x").is_err());
    }
}
