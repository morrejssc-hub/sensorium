//! Shared reader for an fs-sink directory.
//!
//! Walks `<root>/envelopes/*.json`, parses each file as an [`Envelope`], and
//! returns them sorted ascending by `(occurred_at, event_id)`. Malformed or
//! unreadable files are logged and skipped — the reader never aborts on a
//! single bad entry.
//!
//! Used by the embedded viewer (newest-first listing) and by the粗处理
//! Segmenter (incremental tail). Both consume the same ascending stream;
//! the viewer reverses for its own ordering needs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::fs;
use tracing::warn;

use crate::core::envelope::Envelope;

/// Reader anchored on an fs-sink root directory.
#[derive(Debug, Clone)]
pub struct FsReader {
    root: PathBuf,
}

/// Marker for "where the consumer left off" in the envelope stream.
///
/// Ordering uses `(occurred_at, event_id)` lexicographically — `occurred_at`
/// breaks most ties; `event_id` is the secondary key for envelopes minted in
/// the same millisecond (UUIDv7 carries time so it's still meaningful, but the
/// reader doesn't rely on that).
#[derive(Debug, Clone)]
pub struct Cursor {
    pub last_event_id: String,
    pub last_occurred_at: DateTime<Utc>,
}

impl FsReader {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return every envelope under `<root>/envelopes/` strictly after `cursor`
    /// (or every envelope if `cursor` is `None`), sorted ascending by
    /// `(occurred_at, event_id)`.
    pub async fn read_since(&self, cursor: Option<&Cursor>) -> Result<Vec<Envelope>> {
        let dir = self.root.join("envelopes");
        let mut entries = fs::read_dir(&dir)
            .await
            .with_context(|| format!("read envelopes dir {}", dir.display()))?;

        let mut out: Vec<Envelope> = Vec::new();
        while let Some(ent) = entries.next_entry().await? {
            let name = ent.file_name();
            let name = name.to_string_lossy();
            if !name.ends_with(".json") {
                continue;
            }
            let path = ent.path();
            let bytes = match fs::read(&path).await {
                Ok(b) => b,
                Err(e) => {
                    warn!(error = %e, path = %path.display(), "fs_reader: skip unreadable envelope");
                    continue;
                }
            };
            let env: Envelope = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %e, path = %path.display(), "fs_reader: skip malformed envelope");
                    continue;
                }
            };
            if let Some(c) = cursor {
                if !is_after_cursor(&env, c) {
                    continue;
                }
            }
            out.push(env);
        }

        out.sort_by(|a, b| {
            a.occurred_at
                .cmp(&b.occurred_at)
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        Ok(out)
    }
}

fn is_after_cursor(env: &Envelope, cursor: &Cursor) -> bool {
    match env.occurred_at.cmp(&cursor.last_occurred_at) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => env.event_id.to_string() > cursor.last_event_id,
    }
}

/// Build a cursor pointing at the most recent envelope in `envs` (the caller's
/// "I've processed up to here" mark). Returns `None` for an empty slice.
pub fn cursor_from_last(envs: &[Envelope]) -> Option<Cursor> {
    envs.last().map(|e| Cursor {
        last_event_id: e.event_id.to_string(),
        last_occurred_at: e.occurred_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;
    use uuid::Uuid;

    async fn write_env(root: &Path, e: &Envelope) {
        let dir = root.join("envelopes");
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{}.json", e.event_id));
        fs::write(path, serde_json::to_vec_pretty(e).unwrap())
            .await
            .unwrap();
    }

    fn env_at(secs: i64) -> Envelope {
        Envelope {
            event_id: Uuid::now_v7(),
            source: "test".into(),
            kind: "test.x".into(),
            schema_version: 1,
            occurred_at: Utc.timestamp_opt(secs, 0).unwrap(),
            seq: secs as u64,
            host: "h".into(),
            session_id: "s".into(),
            payload: json!({}),
            blob_refs: vec![],
        }
    }

    #[tokio::test]
    async fn read_all_sorts_ascending() {
        let dir = tempfile::tempdir().unwrap();
        let e1 = env_at(100);
        let e2 = env_at(200);
        let e3 = env_at(150);
        write_env(dir.path(), &e1).await;
        write_env(dir.path(), &e2).await;
        write_env(dir.path(), &e3).await;

        let reader = FsReader::new(dir.path().to_path_buf());
        let envs = reader.read_since(None).await.unwrap();
        let ts: Vec<_> = envs.iter().map(|e| e.occurred_at.timestamp()).collect();
        assert_eq!(ts, vec![100, 150, 200]);
    }

    #[tokio::test]
    async fn read_since_skips_at_or_before_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let e1 = env_at(100);
        let e2 = env_at(200);
        let e3 = env_at(300);
        write_env(dir.path(), &e1).await;
        write_env(dir.path(), &e2).await;
        write_env(dir.path(), &e3).await;

        let cursor = Cursor {
            last_event_id: e2.event_id.to_string(),
            last_occurred_at: e2.occurred_at,
        };
        let reader = FsReader::new(dir.path().to_path_buf());
        let envs = reader.read_since(Some(&cursor)).await.unwrap();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].event_id, e3.event_id);
    }

    #[tokio::test]
    async fn malformed_files_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let good = env_at(100);
        write_env(dir.path(), &good).await;
        fs::write(
            dir.path().join("envelopes").join("garbage.json"),
            b"not json at all",
        )
        .await
        .unwrap();
        // Non-json filenames also ignored.
        fs::write(dir.path().join("envelopes").join("README"), b"x")
            .await
            .unwrap();

        let reader = FsReader::new(dir.path().to_path_buf());
        let envs = reader.read_since(None).await.unwrap();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].event_id, good.event_id);
    }
}
