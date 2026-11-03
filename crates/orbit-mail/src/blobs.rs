//! Content-addressed raw message archive: `blobs/<aa>/<sha256>.eml.zst` (zstd level 3).
//! The same message seen in several folders or accounts is stored once.

use sha2::Digest;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(BlobStore {
            dir: dir.to_path_buf(),
        })
    }

    pub fn hash(raw: &[u8]) -> String {
        hex::encode(sha2::Sha256::digest(raw))
    }

    fn path(&self, sha: &str) -> PathBuf {
        let prefix = sha.get(..2).unwrap_or("00");
        self.dir.join(prefix).join(format!("{sha}.eml.zst"))
    }

    pub fn exists(&self, sha: &str) -> bool {
        self.path(sha).exists()
    }

    /// Store `raw`; returns its sha256 and whether it was newly written.
    pub fn put(&self, raw: &[u8]) -> std::io::Result<(String, bool)> {
        let sha = Self::hash(raw);
        let path = self.path(&sha);
        if path.exists() {
            return Ok((sha, false));
        }
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        let compressed = zstd::stream::encode_all(raw, 3)?;
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&compressed)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok((sha, true))
    }

    pub fn get(&self, sha: &str) -> std::io::Result<Vec<u8>> {
        if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad blob id",
            ));
        }
        let data = std::fs::read(self.path(sha))?;
        zstd::stream::decode_all(&data[..])
    }

    /// (number of blobs, bytes on disk)
    pub fn usage(&self) -> (u64, u64) {
        let mut n = 0;
        let mut bytes = 0;
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for sub in rd.flatten() {
                if let Ok(files) = std::fs::read_dir(sub.path()) {
                    for f in files.flatten() {
                        if f.file_name().to_string_lossy().ends_with(".eml.zst") {
                            n += 1;
                            bytes += f.metadata().map(|m| m.len()).unwrap_or(0);
                        }
                    }
                }
            }
        }
        (n, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let s = BlobStore::open(dir.path()).unwrap();
        let raw = b"Subject: hi\r\n\r\nhello hello hello hello hello\r\n".repeat(20);
        let (a, new_a) = s.put(&raw).unwrap();
        let (b, new_b) = s.put(&raw).unwrap();
        assert_eq!(a, b);
        assert!(new_a && !new_b);
        assert_eq!(s.get(&a).unwrap(), raw);
        let (n, bytes) = s.usage();
        assert_eq!(n, 1);
        assert!(bytes < raw.len() as u64, "compressed");
        let (c, _) = s.put(b"other").unwrap();
        assert_ne!(a, c);
        assert_eq!(s.usage().0, 2);
        assert!(s.get("../etc/passwd").is_err());
    }
}
