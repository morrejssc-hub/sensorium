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
    /// Framework subsystem (not a source). Top-level by design — its output
    /// is consumed by multiple downstream components (segmenter, future VLM
    /// dispatcher), so it doesn't belong under `[sources.*]`.
    #[serde(default)]
    pub afk: crate::afk::AfkConfig,
    #[cfg(feature = "process")]
    #[serde(default)]
    pub process: crate::process::ProcessConfig,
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
    #[cfg(feature = "source-quickcapture")]
    #[serde(default)]
    pub quickcapture: Option<SourceToggle<crate::sources::quickcapture::QuickCaptureConfig>>,
    #[cfg(feature = "source-active-window")]
    #[serde(default)]
    pub active_window:
        Option<SourceToggle<crate::sources::active_window::ActiveWindowConfig>>,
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
    cfg.spool.db_path = expand_user_path(&cfg.spool.db_path);
    cfg.spool.blob_root = expand_user_path(&cfg.spool.blob_root);
    if let Some(toggle) = cfg.sinks.fs.as_mut() {
        toggle.inner.path = expand_user_path(&toggle.inner.path);
    }
    #[cfg(feature = "process")]
    {
        cfg.process.db_path = expand_user_path(&cfg.process.db_path);
    }
}

/// Expand a user-supplied path's leading `~` / `~/` to the current user's
/// home directory. Resolved via `dirs::home_dir()`, which reads `$HOME` on
/// Unix and `%USERPROFILE%` on Windows.
///
/// TODO(cross-platform): `~` expansion is only one piece of the puzzle. The
/// example config still hard-codes `~/.local/share/sensorium`, which is a
/// Linux/XDG convention — on Windows this lands in `C:\Users\<x>\.local\…`,
/// not `%LOCALAPPDATA%`. A proper pass should switch defaults to derive from
/// `dirs::data_local_dir()` (XDG_DATA_HOME on Linux, %LOCALAPPDATA% on
/// Windows, ~/Library/Application Support on macOS) so the example config
/// can drop the hard-coded path. Until then, document per-OS overrides in
/// the example.
fn expand_user_path(p: &Path) -> PathBuf {
    let s = match p.to_str() {
        Some(s) => s,
        None => return p.to_path_buf(),
    };
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| p.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    p.to_path_buf()
}
