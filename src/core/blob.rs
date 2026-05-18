use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;

/// Content-addressed blob reference. `path` is relative to the [`BlobStore`] root.
///
/// Layout: `<sha256[0..2]>/<sha256-hex>.<ext>` where `ext` is derived from `mime`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlobRef {
    pub path: PathBuf,
    #[serde(with = "hex_sha256")]
    pub sha256: [u8; 32],
    pub size: u64,
    pub mime: String,
}

impl BlobRef {
    pub fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }
}

mod hex_sha256 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        let v = hex::decode(&s).map_err(serde::de::Error::custom)?;
        v.as_slice()
            .try_into()
            .map_err(|_| serde::de::Error::custom("sha256 must be 32 bytes"))
    }
}

/// Filesystem-backed, content-addressed blob store.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)
            .await
            .with_context(|| format!("create blob root {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a [`BlobRef`]'s relative path against the store root.
    pub fn absolute(&self, r: &BlobRef) -> PathBuf {
        self.root.join(&r.path)
    }

    /// Write `bytes` if not already present. Returns the resulting [`BlobRef`].
    pub async fn put(&self, bytes: Vec<u8>, mime: &str) -> Result<BlobRef> {
        let size = bytes.len() as u64;
        let hash = {
            let mut h = Sha256::new();
            h.update(&bytes);
            let out = h.finalize();
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&out);
            arr
        };
        let hex = hex::encode(hash);
        let ext = ext_for_mime(mime);
        let rel: PathBuf = [&hex[0..2], &format!("{hex}.{ext}")].iter().collect();
        let abs = self.root.join(&rel);

        if !fs::try_exists(&abs).await.unwrap_or(false) {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent).await?;
            }
            let tmp = abs.with_extension(format!("{ext}.tmp"));
            fs::write(&tmp, &bytes).await?;
            fs::rename(&tmp, &abs).await?;
        }

        Ok(BlobRef {
            path: rel,
            sha256: hash,
            size,
            mime: mime.to_string(),
        })
    }

    pub async fn read(&self, r: &BlobRef) -> Result<Vec<u8>> {
        let abs = self.absolute(r);
        let bytes = fs::read(&abs)
            .await
            .with_context(|| format!("read blob {}", abs.display()))?;
        Ok(bytes)
    }

    pub async fn exists(&self, r: &BlobRef) -> bool {
        fs::try_exists(self.absolute(r)).await.unwrap_or(false)
    }

    /// Best-effort deletion. No error if the blob is already missing.
    pub async fn remove(&self, r: &BlobRef) -> Result<()> {
        let abs = self.absolute(r);
        match fs::remove_file(&abs).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context(format!("remove blob {}", abs.display())),
        }
    }
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/webp" => "webp",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "application/json" => "json",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).await.unwrap();
        let r = store.put(b"hello world".to_vec(), "image/webp").await.unwrap();
        assert_eq!(r.size, 11);
        assert!(store.exists(&r).await);
        let bytes = store.read(&r).await.unwrap();
        assert_eq!(bytes, b"hello world");
    }

    #[tokio::test]
    async fn dedup_by_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path()).await.unwrap();
        let a = store.put(b"x".to_vec(), "image/webp").await.unwrap();
        let b = store.put(b"x".to_vec(), "image/webp").await.unwrap();
        assert_eq!(a.path, b.path);
        assert_eq!(a.sha256, b.sha256);
    }

    #[test]
    fn blobref_json_roundtrip() {
        let r = BlobRef {
            path: PathBuf::from("ab/abcd.webp"),
            sha256: [0xAB; 32],
            size: 7,
            mime: "image/webp".into(),
        };
        let s = serde_json::to_string(&r).unwrap();
        let r2: BlobRef = serde_json::from_str(&s).unwrap();
        assert_eq!(r, r2);
    }
}
