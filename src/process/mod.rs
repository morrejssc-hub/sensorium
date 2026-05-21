//! 粗处理 (coarse processing) layer: turn raw envelopes into editable
//! segments, and store user-curated reports built on top of them.
//!
//! Architecture is "library + multiple front-ends": this module owns the
//! storage (`process.sqlite`), the rules-driven [`segmenter`], and the
//! unified [`edit`] semantics. The `sensorium-segment` CLI is the first
//! consumer; the viewer's HTTP API is the planned second.
//!
//! Read the project's `docs/DESIGN.md` ("粗处理层") and the design notes in
//! `docs/paradigm-notes.md` before changing rules — the cheap-proposer /
//! expensive-verifier split is load-bearing.

pub mod edit;
pub mod rules;
pub mod segmenter;
pub mod store;

pub use edit::{Edit, apply as apply_edit};
pub use rules::{RulesV1, SegmentationRules};
pub use segmenter::Segmenter;
pub use store::{
    ReportRow, SegmentFilter, SegmentOrigin, SegmentRow, SegmentStatus, Store,
};

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct ProcessConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    /// Idle gap (in milliseconds) that triggers a hard segment boundary.
    /// Default 5 minutes — long enough that a quick coffee doesn't end a
    /// segment, short enough that "stepped away from the desk" does.
    #[serde(default = "default_idle_gap_ms")]
    pub idle_gap_ms: u64,
    /// Continuous `afk` interval (in milliseconds) that triggers a hard
    /// segment boundary. Drives the synthetic `meta.afk.start` /
    /// `meta.afk.end` envelopes synthesised by the segmenter from the
    /// `afk_interval` timeseries. Default 5 minutes — matches the threshold
    /// suggested in `docs/sources.md`.
    #[serde(default = "default_afk_hard_cut_ms")]
    pub afk_hard_cut_ms: u64,
}

fn default_true() -> bool {
    true
}

fn default_db_path() -> PathBuf {
    PathBuf::from("~/.local/share/sensorium/process.sqlite")
}

fn default_idle_gap_ms() -> u64 {
    5 * 60 * 1000
}

fn default_afk_hard_cut_ms() -> u64 {
    5 * 60 * 1000
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            db_path: default_db_path(),
            idle_gap_ms: default_idle_gap_ms(),
            afk_hard_cut_ms: default_afk_hard_cut_ms(),
        }
    }
}
