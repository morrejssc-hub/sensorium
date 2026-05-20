//! Per-process session lifecycle tracking for crash inference.
//!
//! sensoriumd writes a sentinel file at startup with `clean_exit: false`,
//! flips it to `true` during graceful shutdown, and reads the previous
//! value on the next startup. A still-`false` sentinel means the prior
//! process didn't get to write `meta.session.end`, so we backfill one
//! with `reason: crash_inferred`.
//!
//! The sentinel lives next to the spool DB so it shares the same data
//! directory and gets backed up / wiped together.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSentinel {
    pub session_id: String,
    pub started_at: DateTime<Utc>,
    pub clean_exit: bool,
}

pub fn sentinel_path(spool_db: &Path) -> PathBuf {
    spool_db
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("last_session.json")
}

pub async fn read_sentinel(path: &Path) -> Result<Option<SessionSentinel>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let v: SessionSentinel = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse sentinel {}", path.display()))?;
            Ok(Some(v))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub async fn write_sentinel(path: &Path, s: &SessionSentinel) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let bytes = serde_json::to_vec_pretty(s)?;
    // Direct write rather than tmp+rename: `tokio::fs::rename` on Windows
    // fails when the destination already exists, so a tmp+rename "atomic"
    // dance would actually leave the sentinel stuck. The file is <200 bytes;
    // a torn write produces a malformed JSON that `read_sentinel` surfaces
    // as Err, and the caller treats that case as "couldn't determine prior
    // state, skip backfill" — losing one crash-detection opportunity, which
    // we accept.
    tokio::fs::write(path, bytes).await?;
    Ok(())
}
