//! Optional verification against a checksum published by the site.

use crate::error::{Error, Result};
use sha2::Digest;
use std::io::Read;
use std::path::Path;

/// Verifies a file. The algorithm follows from the length of the hex text:
/// 32 for MD5, 40 for SHA-1, 64 for SHA-256 and 128 for SHA-512.
pub fn verify(path: &Path, expected: &str) -> Result<()> {
    let expected = normalize(expected).ok_or_else(|| Error::Protocol("not a checksum".into()))?;
    let actual = match expected.len() {
        32 => hash::<md5::Md5>(path)?,
        40 => hash::<sha1::Sha1>(path)?,
        64 => hash::<sha2::Sha256>(path)?,
        _ => hash::<sha2::Sha512>(path)?,
    };
    if actual == expected { Ok(()) } else { Err(Error::Checksum { expected, actual }) }
}

/// Returns the checksum in lower case if it has a supported form.
pub fn normalize(text: &str) -> Option<String> {
    let t = text.trim().to_ascii_lowercase();
    let t = t.rsplit(':').next().unwrap_or_default().trim().to_string();
    (matches!(t.len(), 32 | 40 | 64 | 128) && t.bytes().all(|b| b.is_ascii_hexdigit())).then_some(t)
}

fn hash<D: Digest>(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(Error::disk)?;
    let mut hasher = D::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        match file.read(&mut buf).map_err(Error::disk)? {
            0 => break,
            n => hasher.update(&buf[..n]),
        }
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, "abc").unwrap();
        verify(&p, "900150983cd24fb0d6963f7d28e17f72").unwrap();
        verify(&p, "A9993E364706816ABA3E25717850C26C9CD0D89D").unwrap();
        verify(&p, "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").unwrap();
        assert!(matches!(verify(&p, &"0".repeat(32)), Err(Error::Checksum { .. })));
        assert!(normalize("hello").is_none());
    }
}
