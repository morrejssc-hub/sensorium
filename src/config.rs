use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub envelope: EnvelopeConfig,
    pub spool: SpoolConfig,
    #[serde(default)]
    pub uploader: UploaderConfigToml,
    #[serde(default)]
    pub sources: Sources,
    #[serde(default)]
    pub sinks: Sinks,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct EnvelopeConfig {
    /// "auto" or an explicit hostname.
    #[serde(default = "auto")]
    pub host: String,
    /// "auto" generates a fresh uuid per process; otherwise the literal value is used.
    #[serde(default = "auto")]
    pub session_id: String,
}

fn auto() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpoolConfig {
    pub db_path: PathBuf,
    pub blob_root: PathBuf,
    #[serde(default = "default_spool_max_mb")]
    pub max_size_mb: u64,
    #[serde(default = "default_purge_hours")]
    pub purge_after_delivered_hours: u64,
}

fn default_spool_max_mb() -> u64 {
    2048
}
fn default_purge_hours() -> u64 {
    24
}

#[derive(Debug, Clone, Deserialize)]
pub struct UploaderConfigToml {
    #[serde(default = "default_batch")]
    pub batch: u32,
    #[serde(default = "default_flush_ms")]
    pub flush_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_base_backoff_ms")]
    pub base_backoff_ms: u64,
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,
}

impl Default for UploaderConfigToml {
    fn default() -> Self {
        Self {
            batch: default_batch(),
            flush_ms: default_flush_ms(),
            max_retries: default_max_retries(),
            base_backoff_ms: default_base_backoff_ms(),
            max_backoff_ms: default_max_backoff_ms(),
        }
    }
}

fn default_batch() -> u32 {
    32
}
fn default_flush_ms() -> u64 {
    500
}
fn default_max_retries() -> u32 {
    10
}
fn default_base_backoff_ms() -> u64 {
    1000
}
fn default_max_backoff_ms() -> u64 {
    300_000
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Sources {
    #[cfg(feature = "source-screenshot")]
    #[serde(default)]
    pub screenshot: Option<SourceToggle<crate::sources::screenshot::ScreenshotConfig>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SourceToggle<T> {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub inner: T,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Sinks {
    #[cfg(feature = "sink-fs")]
    #[serde(default)]
    pub fs: Option<SinkToggle<crate::sinks::fs::FsSinkConfig>>,
    #[cfg(feature = "sink-s3")]
    #[serde(default)]
    pub s3: Option<SinkToggle<crate::sinks::s3::S3SinkConfig>>,
    #[cfg(feature = "sink-backend")]
    #[serde(default)]
    pub backend: Option<SinkToggle<crate::sinks::backend::BackendSinkConfig>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SinkToggle<T> {
    #[serde(default)]
    pub enabled: bool,
    #[serde(flatten)]
    pub inner: T,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).context("parse config")?;
        expand_paths(&mut cfg);
        Ok(cfg)
    }
}

fn expand_paths(cfg: &mut Config) {
    cfg.spool.db_path = expand_tilde(&cfg.spool.db_path);
    cfg.spool.blob_root = expand_tilde(&cfg.spool.blob_root);
}

fn expand_tilde(p: &Path) -> PathBuf {
    if let Ok(stripped) = p.strip_prefix("~") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(stripped);
        }
    }
    p.to_path_buf()
}
