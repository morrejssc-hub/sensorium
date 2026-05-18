use anyhow::{Context, Result};
use async_trait::async_trait;
use s3::creds::Credentials;
use s3::{Bucket, Region};
use serde::Deserialize;

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::sink::Sink;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum S3Mode {
    #[default]
    BlobOnly,
    Full,
}

#[derive(Debug, Clone, Deserialize)]
pub struct S3SinkConfig {
    #[serde(default)]
    pub id: Option<String>,
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default = "default_blob_prefix")]
    pub blob_prefix: String,
    #[serde(default = "default_envelope_prefix")]
    pub envelope_prefix: String,
    #[serde(default)]
    pub mode: S3Mode,
}

fn default_region() -> String {
    "auto".into()
}
fn default_blob_prefix() -> String {
    "blobs/".into()
}
fn default_envelope_prefix() -> String {
    "envelopes/".into()
}

pub struct S3Sink {
    id: String,
    bucket: Box<Bucket>,
    blob_prefix: String,
    envelope_prefix: String,
    mode: S3Mode,
}

impl S3Sink {
    pub fn new(cfg: S3SinkConfig) -> Result<Self> {
        let region = Region::Custom {
            region: cfg.region,
            endpoint: cfg.endpoint,
        };
        let creds = Credentials::new(
            Some(&cfg.access_key),
            Some(&cfg.secret_key),
            None,
            None,
            None,
        )
        .context("s3 sink: build credentials")?;
        let bucket = Bucket::new(&cfg.bucket, region, creds)
            .context("s3 sink: build bucket")?
            .with_path_style();

        Ok(Self {
            id: cfg.id.unwrap_or_else(|| "s3".into()),
            bucket,
            blob_prefix: cfg.blob_prefix,
            envelope_prefix: cfg.envelope_prefix,
            mode: cfg.mode,
        })
    }
}

#[async_trait]
impl Sink for S3Sink {
    fn id(&self) -> &str {
        &self.id
    }

    async fn deliver(&self, batch: &[Envelope], blobs: &BlobStore) -> Result<()> {
        for env in batch {
            for r in &env.blob_refs {
                let key = format!(
                    "{}{}",
                    self.blob_prefix,
                    r.path.to_string_lossy().replace('\\', "/")
                );
                // Idempotent: PUT with the same content-addressed key is a no-op.
                let bytes = blobs.read(r).await?;
                self.bucket
                    .put_object_with_content_type(&key, &bytes, &r.mime)
                    .await
                    .with_context(|| format!("s3 sink: put blob {key}"))?;
            }
            if self.mode == S3Mode::Full {
                let key = format!("{}{}.json", self.envelope_prefix, env.event_id);
                let body = serde_json::to_vec(env)?;
                self.bucket
                    .put_object_with_content_type(&key, &body, "application/json")
                    .await
                    .with_context(|| format!("s3 sink: put envelope {key}"))?;
            }
        }
        Ok(())
    }
}
