//! Segmenter: drive a [`SegmentationRules`] against fs-sink envelopes and
//! persist the resulting auto segments.
//!
//! v0 strategy is "rebuild from scratch every run": delete every
//! `origin='auto' AND status='active'` segment, re-run rules over all
//! envelopes, then **subtract user-active segment ranges** from the drafts
//! before inserting. This preserves the core edit semantics — a user's
//! split/merge/relabel sticks even after a rerun — and is O(N) per
//! invocation, which is fine until N actually hurts.

use std::collections::HashMap;

use anyhow::Result;
use chrono::{TimeZone, Utc};
use uuid::Uuid;

use crate::Spool;
use crate::core::envelope::Envelope;
use crate::core::fs_reader::{FsReader, cursor_from_last};
use crate::process::rules::{DraftSegment, SegmentationRules};
use crate::process::store::{
    SegmentFilter, SegmentOrigin, SegmentRow, SegmentStatus, Store,
};

pub struct Segmenter {
    store: Store,
    reader: FsReader,
    rules: Box<dyn SegmentationRules + 'static>,
    /// Optional spool handle for reading the `afk_interval` timeseries. When
    /// `None`, the segmenter runs without afk hard-cut awareness — useful in
    /// tests and back-compat for call sites that haven't been wired up yet.
    afk: Option<AfkInput>,
}

#[derive(Clone)]
struct AfkInput {
    spool: Spool,
    hard_cut_ms: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct SegmenterReport {
    pub envelopes_read: usize,
    pub segments_emitted: usize,
}

impl Segmenter {
    pub fn new(
        store: Store,
        reader: FsReader,
        rules: impl SegmentationRules + 'static,
    ) -> Self {
        Self {
            store,
            reader,
            rules: Box::new(rules),
            afk: None,
        }
    }

    /// Attach a spool handle so the segmenter can read `afk_interval` rows
    /// and inject synthetic `meta.afk.start` / `meta.afk.end` envelopes for
    /// any continuous `afk` stretch longer than `hard_cut_ms`.
    pub fn with_afk(mut self, spool: Spool, hard_cut_ms: u64) -> Self {
        self.afk = Some(AfkInput { spool, hard_cut_ms });
        self
    }

    /// Read every envelope, regenerate auto-active segments around user
    /// edits. Updates the ingest cursor as a "I processed up to here"
    /// marker (currently only for observability; the rebuild is full each
    /// time).
    pub async fn run(&self) -> Result<SegmenterReport> {
        let real_envs = self.reader.read_since(None).await?;
        let cursor = cursor_from_last(&real_envs);
        let envs = self.merge_afk(real_envs).await?;
        let drafts = self.rules.segment(&envs);

        // Pull every user-decided range and subtract from the drafts:
        //   - active rows with origin='user' cover split/merge/relabel/move,
        //   - suspended rows cover pure Suspend (which inserts no replacement)
        //     and the originals of every other edit (those are redundant with
        //     the active user row but harmless to include).
        // Without this, a rerun would happily reinsert auto rows over ranges
        // the user already decided on — undoing the edit in the active view.
        let everything = self
            .store
            .list_segments(SegmentFilter {
                include_suspended: true,
                ..SegmentFilter::default()
            })
            .await?;
        let user_ranges: Vec<(i64, Option<i64>)> = everything
            .iter()
            .filter(|s| {
                s.origin == SegmentOrigin::User || s.status == SegmentStatus::Suspended
            })
            .map(|s| (s.start_ts, s.end_ts))
            .collect();
        let drafts = subtract_user_ranges(drafts, &user_ranges);

        self.store.delete_auto_segments_from(0).await?;
        let now = Utc::now().timestamp_millis();
        for d in &drafts {
            let row = SegmentRow {
                id: Uuid::now_v7().to_string(),
                start_ts: d.start_ts,
                end_ts: d.end_ts,
                origin: SegmentOrigin::Auto,
                replaces: vec![],
                hint: d.hint.clone(),
                status: SegmentStatus::Active,
                created_at: now,
                user_description: None,
            };
            self.store.insert_segment(&row).await?;
        }

        if let Some(c) = cursor {
            self.store.set_cursor(&c).await?;
        }

        Ok(SegmenterReport {
            envelopes_read: envs.len(),
            segments_emitted: drafts.len(),
        })
    }
}

impl Segmenter {
    /// Read afk intervals overlapping the envelope window and splice in
    /// synthetic `meta.afk.start` / `meta.afk.end` envelopes for any
    /// continuous `afk` stretch longer than the configured threshold.
    ///
    /// Synthetic envelopes carry `source = "afk"` and their own fresh
    /// `event_id`; they exist only in this in-memory slice and are never
    /// written back to the outbox.
    async fn merge_afk(&self, envs: Vec<Envelope>) -> Result<Vec<Envelope>> {
        let afk = match self.afk.as_ref() {
            Some(a) => a,
            None => return Ok(envs),
        };
        if envs.is_empty() {
            return Ok(envs);
        }
        let from_ms = envs.first().map(|e| e.occurred_at.timestamp_millis()).unwrap_or(i64::MIN);
        let to_ms = envs.last().map(|e| e.occurred_at.timestamp_millis()).unwrap_or(i64::MAX);
        let rows = afk
            .spool
            .afk_intervals_in_range(from_ms, to_ms.saturating_add(1))
            .await?;
        let synth = synthesize_afk_envelopes(&rows, afk.hard_cut_ms as i64);
        if synth.is_empty() {
            return Ok(envs);
        }
        let mut merged = Vec::with_capacity(envs.len() + synth.len());
        merged.extend(envs);
        merged.extend(synth);
        merged.sort_by(|a, b| a.occurred_at.cmp(&b.occurred_at));
        Ok(merged)
    }
}

/// Project AFK interval rows into in-memory `meta.afk.start` / `meta.afk.end`
/// envelopes for the rules. Skips rows whose duration is at or below
/// `hard_cut_ms`. For each (host, session_id) the *latest* row by
/// `start_ms` is treated as still-open — we emit `meta.afk.start` but
/// suppress `meta.afk.end`, because that row's `end_ms` is just the last
/// heartbeat and the user hasn't actually returned.
fn synthesize_afk_envelopes(rows: &[crate::AfkIntervalRow], hard_cut_ms: i64) -> Vec<Envelope> {
    let mut latest_start: HashMap<(&str, &str), i64> = HashMap::new();
    for row in rows {
        let key = (row.host.as_str(), row.session_id.as_str());
        latest_start
            .entry(key)
            .and_modify(|s| {
                if row.start_ms > *s {
                    *s = row.start_ms;
                }
            })
            .or_insert(row.start_ms);
    }
    let mut synth: Vec<Envelope> = Vec::new();
    for row in rows {
        if row.state != "afk" {
            continue;
        }
        if row.end_ms.saturating_sub(row.start_ms) <= hard_cut_ms {
            continue;
        }
        synth.push(make_synth(row, "meta.afk.start", row.start_ms));
        let is_open = latest_start
            .get(&(row.host.as_str(), row.session_id.as_str()))
            .copied()
            == Some(row.start_ms);
        if !is_open {
            synth.push(make_synth(row, "meta.afk.end", row.end_ms));
        }
    }
    synth
}

fn make_synth(row: &crate::AfkIntervalRow, kind: &str, ts_ms: i64) -> Envelope {
    let occurred_at = Utc.timestamp_millis_opt(ts_ms).single().unwrap_or_else(Utc::now);
    Envelope {
        event_id: Uuid::now_v7(),
        source: "afk".into(),
        kind: kind.into(),
        schema_version: 1,
        occurred_at,
        seq: 0,
        host: row.host.clone(),
        session_id: row.session_id.clone(),
        payload: serde_json::json!({
            "start_ms": row.start_ms,
            "end_ms": row.end_ms,
            "state": row.state,
        }),
        blob_refs: vec![],
    }
}

/// For each draft, remove any portion that overlaps a user range. A draft
/// may be dropped entirely, trimmed at one end, or split in two if a user
/// range sits in its middle. `(start, None)` means open-ended.
fn subtract_user_ranges(
    drafts: Vec<DraftSegment>,
    user_ranges: &[(i64, Option<i64>)],
) -> Vec<DraftSegment> {
    let mut out: Vec<DraftSegment> = Vec::new();
    for d in drafts {
        let mut pieces = vec![d];
        for &(us, ue) in user_ranges {
            let mut next: Vec<DraftSegment> = Vec::new();
            for p in pieces.drain(..) {
                next.extend(subtract_one(p, us, ue));
            }
            pieces = next;
            if pieces.is_empty() {
                break;
            }
        }
        out.extend(
            pieces
                .into_iter()
                .filter(|d| d.end_ts.map_or(true, |e| e > d.start_ts)),
        );
    }
    out
}

fn subtract_one(p: DraftSegment, us: i64, ue: Option<i64>) -> Vec<DraftSegment> {
    // Treat open-ended as +inf for comparison; preserve None on output.
    let p_end_cmp = p.end_ts.unwrap_or(i64::MAX);
    let u_end_cmp = ue.unwrap_or(i64::MAX);
    // No overlap?
    if p_end_cmp <= us || p.start_ts >= u_end_cmp {
        return vec![p];
    }
    let mut out = Vec::new();
    if p.start_ts < us {
        out.push(DraftSegment {
            start_ts: p.start_ts,
            end_ts: Some(us),
            hint: p.hint.clone(),
        });
    }
    if p_end_cmp > u_end_cmp {
        // Right tail keeps the original open-endedness if u_end_cmp was
        // i64::MAX we wouldn't be here (ue must be Some), so ue.unwrap()
        // is safe — but we threaded the comparison so just rebuild.
        let end_ts = p.end_ts;
        out.push(DraftSegment {
            start_ts: ue.expect("if u_end_cmp < p_end_cmp, ue must be Some"),
            end_ts,
            hint: p.hint,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(start: i64, end: Option<i64>) -> DraftSegment {
        DraftSegment {
            start_ts: start,
            end_ts: end,
            hint: None,
        }
    }

    #[test]
    fn subtract_no_overlap() {
        let drafts = vec![d(100, Some(200))];
        let out = subtract_user_ranges(drafts, &[(300, Some(400))]);
        assert_eq!(out, vec![d(100, Some(200))]);
    }

    #[test]
    fn subtract_fully_inside_drops() {
        let drafts = vec![d(100, Some(200))];
        let out = subtract_user_ranges(drafts, &[(50, Some(250))]);
        assert!(out.is_empty());
    }

    #[test]
    fn subtract_user_in_middle_splits() {
        let drafts = vec![d(0, Some(1000))];
        let out = subtract_user_ranges(drafts, &[(400, Some(600))]);
        assert_eq!(out, vec![d(0, Some(400)), d(600, Some(1000))]);
    }

    #[test]
    fn subtract_trims_left() {
        let drafts = vec![d(100, Some(500))];
        let out = subtract_user_ranges(drafts, &[(0, Some(200))]);
        assert_eq!(out, vec![d(200, Some(500))]);
    }

    #[test]
    fn subtract_trims_right_open() {
        // Open-ended draft trimmed by user range with end.
        let drafts = vec![d(100, None)];
        let out = subtract_user_ranges(drafts, &[(200, Some(300))]);
        assert_eq!(out, vec![d(100, Some(200)), d(300, None)]);
    }

    #[test]
    fn subtract_open_user_truncates_open_draft() {
        // Open-ended user range eats open-ended draft tail.
        let drafts = vec![d(100, None)];
        let out = subtract_user_ranges(drafts, &[(500, None)]);
        assert_eq!(out, vec![d(100, Some(500))]);
    }

    fn afk_row(state: &str, start_ms: i64, end_ms: i64) -> crate::AfkIntervalRow {
        crate::AfkIntervalRow {
            host: "h".into(),
            session_id: "s".into(),
            state: state.into(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn synth_open_afk_emits_start_but_not_end() {
        // The latest AFK row is "still open" — its end_ms is just the most
        // recent heartbeat. Emitting meta.afk.end there would falsely tell
        // the rules the user came back and create a bogus active segment.
        let rows = vec![
            afk_row("active", 0, 1_000),
            afk_row("afk", 1_000, 5_000), // open: latest row, user still away
        ];
        let synth = synthesize_afk_envelopes(&rows, 100);
        assert_eq!(synth.len(), 1);
        assert_eq!(synth[0].kind, "meta.afk.start");
        assert_eq!(synth[0].occurred_at.timestamp_millis(), 1_000);
    }

    #[test]
    fn synth_closed_afk_emits_start_and_end() {
        // A closed AFK row (followed by another row for the same session)
        // gets both start and end — the rules then re-open an active segment
        // at end_ms.
        let rows = vec![
            afk_row("active", 0, 1_000),
            afk_row("afk", 1_000, 5_000),
            afk_row("active", 5_000, 6_000),
        ];
        let synth = synthesize_afk_envelopes(&rows, 100);
        assert_eq!(synth.len(), 2);
        assert_eq!(synth[0].kind, "meta.afk.start");
        assert_eq!(synth[0].occurred_at.timestamp_millis(), 1_000);
        assert_eq!(synth[1].kind, "meta.afk.end");
        assert_eq!(synth[1].occurred_at.timestamp_millis(), 5_000);
    }

    #[test]
    fn synth_skips_rows_at_or_under_hard_cut() {
        let rows = vec![
            afk_row("afk", 0, 100), // duration == hard_cut → skip
            afk_row("active", 100, 200),
            afk_row("afk", 200, 500), // duration > hard_cut → keep
            afk_row("active", 500, 600),
        ];
        let synth = synthesize_afk_envelopes(&rows, 100);
        // Only the long AFK contributes start+end; the short one is dropped.
        assert_eq!(synth.len(), 2);
        assert_eq!(synth[0].occurred_at.timestamp_millis(), 200);
        assert_eq!(synth[1].occurred_at.timestamp_millis(), 500);
    }
}
