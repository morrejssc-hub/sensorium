use std::path::PathBuf;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use tokio::fs;

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::sink::Sink;

/// Local filesystem sink. Useful for testing fan-out without external services.
///
/// Layout:
/// - `<root>/envelopes/<event_id>.json`
/// - `<root>/blobs/<sha256[0..2]>/<sha256>.<ext>`
pub struct FsSink {
    id: String,
    root: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FsSinkConfig {
    pub path: PathBuf,
    #[serde(default)]
    pub id: Option<String>,
}

impl FsSink {
    pub async fn open(cfg: FsSinkConfig) -> Result<Self> {
        fs::create_dir_all(cfg.path.join("envelopes")).await?;
        fs::create_dir_all(cfg.path.join("blobs")).await?;
        Ok(Self {
            id: cfg.id.unwrap_or_else(|| "fs".into()),
            root: cfg.path,
        })
    }
}

#[async_trait]
impl Sink for FsSink {
    fn id(&self) -> &str {
        &self.id
    }

    async fn deliver(&self, batch: &[Envelope], blobs: &BlobStore) -> Result<()> {
        for env in batch {
            // Idempotent: writing the same JSON over itself is fine.
            let json = serde_json::to_vec_pretty(env)?;
            let env_path = self.root.join("envelopes").join(format!("{}.json", env.event_id));
            tokio::fs::write(&env_path, &json)
                .await
                .with_context(|| format!("fs sink: write {}", env_path.display()))?;

            for r in &env.blob_refs {
                let dst = self.root.join("blobs").join(&r.path);
                if fs::try_exists(&dst).await.unwrap_or(false) {
                    continue;
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).await?;
                }
                let bytes = blobs.read(r).await?;
                let tmp = dst.with_extension("tmp");
                fs::write(&tmp, &bytes).await?;
                fs::rename(&tmp, &dst).await?;
            }
        }
        Ok(())
    }
}
