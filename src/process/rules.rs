//! Segmentation rules.
//!
//! v1 ruleset (the only one shipped today): cheap, deterministic, no model
//! calls. Acts as the "proposer" in the cheap-proposer / expensive-verifier
//! split sketched in `docs/paradigm-notes.md`. Future variants may live
//! alongside it (e.g. rules that consume embeddings); the consuming
//! [`crate::process::segmenter::Segmenter`] only depends on the trait.
//!
//! Cuts:
//! - `meta.session.start` → hard cut (close prior, open new).
//! - `meta.session.end` → hard cut (close prior, no new opened until next event).
//! - `meta.afk.start` → hard cut (close prior; no new opened — the user is away).
//! - `meta.afk.end` → hard cut (open new on user's return).
//! - idle gap longer than `idle_gap_ms` → hard cut.
//! - `active_window.changed` → soft cut (close prior, open new with hint).
//! - everything else (screenshot frames, quickcapture, focus.lost) → extend.
//!
//! `meta.afk.*` envelopes are not real events on the spool — the segmenter
//! synthesises them in-memory from the `afk_interval` timeseries before
//! invoking the rules. See `Segmenter::run`.

use crate::core::envelope::Envelope;

/// Result of running a rule set across a chronologically-sorted envelope
/// slice. Last segment may have `end_ts = None` when the input ends with an
/// open segment (e.g. the daemon is still running).
#[derive(Debug, Clone, PartialEq)]
pub struct DraftSegment {
    pub start_ts: i64,
    pub end_ts: Option<i64>,
    pub hint: Option<String>,
}

pub trait SegmentationRules: Send + Sync {
    /// Consumes a chronologically-sorted slice of envelopes and emits draft
    /// segments. Implementations must be pure: same input → same output.
    fn segment(&self, envs: &[Envelope]) -> Vec<DraftSegment>;
}

/// Default ruleset for v0. See module docs for the cut rules.
#[derive(Debug, Clone)]
pub struct RulesV1 {
    pub idle_gap_ms: u64,
}

impl Default for RulesV1 {
    fn default() -> Self {
        Self {
            idle_gap_ms: 5 * 60 * 1000,
        }
    }
}

impl SegmentationRules for RulesV1 {
    fn segment(&self, envs: &[Envelope]) -> Vec<DraftSegment> {
        let mut segs: Vec<DraftSegment> = Vec::new();
        let mut current: Option<DraftSegment> = None;
        let mut last_ts: Option<i64> = None;
        // Once `meta.afk.start` fires, the user is away. Real events (frames,
        // focus changes) may still arrive — capture daemons keep running —
        // but they don't represent user activity and must not open a new
        // segment. `in_afk` stays set until either `meta.afk.end` (the
        // segmenter only synthesises that for *closed* afk windows) or a
        // hard cut like `meta.session.start`.
        let mut in_afk = false;

        for env in envs {
            let ts = env.occurred_at.timestamp_millis();
            let kind = env.kind.as_str();

            // Idle gap: close out the current segment at the previous event's
            // timestamp; don't open a new one yet — the next event's rules
            // decide when to open.
            if let (Some(lt), Some(_)) = (last_ts, current.as_ref()) {
                if ts > lt && (ts - lt) as u64 > self.idle_gap_ms {
                    let mut c = current.take().unwrap();
                    c.end_ts = Some(lt);
                    segs.push(c);
                }
            }

            match kind {
                "meta.session.end" => {
                    if let Some(mut c) = current.take() {
                        c.end_ts = Some(ts);
                        segs.push(c);
                    }
                    // A new session is a clean slate — if we were AFK, the
                    // next session.start counts as the user being back.
                    in_afk = false;
                }
                "meta.afk.start" => {
                    if let Some(mut c) = current.take() {
                        c.end_ts = Some(ts);
                        segs.push(c);
                    }
                    in_afk = true;
                }
                "meta.session.start" | "meta.afk.end" => {
                    // session.start: fresh process. afk.end: user came back.
                    // Both open a fresh segment.
                    if let Some(mut c) = current.take() {
                        c.end_ts = Some(ts);
                        segs.push(c);
                    }
                    current = Some(DraftSegment {
                        start_ts: ts,
                        end_ts: None,
                        hint: None,
                    });
                    in_afk = false;
                }
                "active_window.changed" => {
                    if in_afk {
                        // Window focus can still shift while the user is
                        // away (notifications, OS animations). Don't let
                        // that reopen a segment.
                        continue;
                    }
                    if let Some(mut c) = current.take() {
                        c.end_ts = Some(ts);
                        segs.push(c);
                    }
                    current = Some(DraftSegment {
                        start_ts: ts,
                        end_ts: None,
                        hint: extract_app_name(&env.payload),
                    });
                }
                _ => {
                    if in_afk {
                        continue;
                    }
                    if current.is_none() {
                        current = Some(DraftSegment {
                            start_ts: ts,
                            end_ts: None,
                            hint: None,
                        });
                    }
                }
            }

            last_ts = Some(ts);
        }

        if let Some(c) = current {
            segs.push(c);
        }
        segs
    }
}

fn extract_app_name(payload: &serde_json::Value) -> Option<String> {
    payload
        .get("window")?
        .get("app_name")?
        .as_str()
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::envelope::Envelope;
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use uuid::Uuid;

    fn env(secs: i64, kind: &str, payload: serde_json::Value) -> Envelope {
        Envelope {
            event_id: Uuid::now_v7(),
            source: "test".into(),
            kind: kind.into(),
            schema_version: 1,
            occurred_at: Utc.timestamp_opt(secs, 0).unwrap(),
            seq: secs as u64,
            host: "h".into(),
            session_id: "s".into(),
            payload,
            blob_refs: vec![],
        }
    }

    #[test]
    fn session_boundaries_hard_cut() {
        let rules = RulesV1 {
            idle_gap_ms: 10 * 60 * 1000, // big enough to not interfere
        };
        let envs = vec![
            env(100, "meta.session.start", json!({})),
            env(110, "screenshot.frame", json!({})),
            env(120, "meta.session.end", json!({})),
            env(200, "meta.session.start", json!({})),
            env(210, "screenshot.frame", json!({})),
        ];
        let segs = rules.segment(&envs);
        // session.start (100) opens; screenshot extends; session.end (120)
        // closes — segment 1. session.start (200) opens; screenshot extends;
        // input ends with current still open — segment 2 (open-ended).
        assert_eq!(segs.len(), 2, "got {segs:?}");
        assert_eq!(segs[0].start_ts, 100_000);
        assert_eq!(segs[0].end_ts, Some(120_000));
        assert_eq!(segs[1].start_ts, 200_000);
        assert_eq!(segs[1].end_ts, None);
    }

    #[test]
    fn focus_change_soft_cut_with_hint() {
        let rules = RulesV1 {
            idle_gap_ms: 60_000,
        };
        let envs = vec![
            env(100, "meta.session.start", json!({})),
            env(110, "active_window.changed", json!({"window": {"app_name": "code"}})),
            env(120, "active_window.changed", json!({"window": {"app_name": "browser"}})),
        ];
        let segs = rules.segment(&envs);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[1].hint.as_deref(), Some("code"));
        assert_eq!(segs[2].hint.as_deref(), Some("browser"));
        assert_eq!(segs[2].end_ts, None);
    }

    #[test]
    fn afk_start_end_hard_cut() {
        let rules = RulesV1 {
            idle_gap_ms: 10 * 60 * 1000,
        };
        let envs = vec![
            env(100, "meta.session.start", json!({})),
            env(110, "screenshot.frame", json!({})),
            env(120, "meta.afk.start", json!({})),
            // User is gone — no events fire in this gap (their absence is
            // already encoded by afk.start/end).
            env(900, "meta.afk.end", json!({})),
            env(910, "screenshot.frame", json!({})),
        ];
        let segs = rules.segment(&envs);
        assert_eq!(segs.len(), 2, "got {segs:?}");
        // First segment closes at afk.start.
        assert_eq!(segs[0].start_ts, 100_000);
        assert_eq!(segs[0].end_ts, Some(120_000));
        // Second segment opens at afk.end.
        assert_eq!(segs[1].start_ts, 900_000);
        assert_eq!(segs[1].end_ts, None);
    }

    #[test]
    fn events_during_afk_do_not_reopen_segment() {
        // The segmenter only emits `meta.afk.end` when the AFK window has
        // actually closed — for an *open* window we get just `meta.afk.start`.
        // Real events that fire while the user is still away (background
        // screenshots, OS focus changes) must not open a new active segment.
        let rules = RulesV1 {
            idle_gap_ms: 10 * 60 * 1000,
        };
        let envs = vec![
            env(100, "meta.session.start", json!({})),
            env(110, "screenshot.frame", json!({})),
            env(120, "meta.afk.start", json!({})),
            env(200, "screenshot.frame", json!({})), // still away
            env(300, "active_window.changed", json!({"window": {"app_name": "x"}})),
        ];
        let segs = rules.segment(&envs);
        assert_eq!(segs.len(), 1, "got {segs:?}");
        assert_eq!(segs[0].start_ts, 100_000);
        assert_eq!(segs[0].end_ts, Some(120_000));
    }

    #[test]
    fn session_start_clears_afk_state() {
        // session.start always opens a fresh segment, even if we never saw
        // a matching afk.end (e.g. crash / restart mid-AFK).
        let rules = RulesV1 {
            idle_gap_ms: 10 * 60 * 1000,
        };
        let envs = vec![
            env(100, "meta.session.start", json!({})),
            env(110, "meta.afk.start", json!({})),
            env(200, "meta.session.start", json!({})), // restart while away
            env(210, "screenshot.frame", json!({})),
        ];
        let segs = rules.segment(&envs);
        // Segment 1: 100→110 (closed by afk.start). Segment 2: 200→open.
        assert_eq!(segs.len(), 2, "got {segs:?}");
        assert_eq!(segs[0].end_ts, Some(110_000));
        assert_eq!(segs[1].start_ts, 200_000);
        assert_eq!(segs[1].end_ts, None);
    }

    #[test]
    fn idle_gap_closes_segment() {
        // Gap threshold: 5 seconds. Events are 1s apart (no cut) then 99s
        // (cut).
        let rules = RulesV1 { idle_gap_ms: 5_000 };
        let envs = vec![
            env(100, "screenshot.frame", json!({})),
            env(101, "screenshot.frame", json!({})), // small gap, stays
            env(200, "screenshot.frame", json!({})), // big gap, new segment
        ];
        let segs = rules.segment(&envs);
        assert_eq!(segs.len(), 2, "got {segs:?}");
        assert_eq!(segs[0].start_ts, 100_000);
        assert_eq!(segs[0].end_ts, Some(101_000));
        assert_eq!(segs[1].start_ts, 200_000);
        assert_eq!(segs[1].end_ts, None);
    }
}
