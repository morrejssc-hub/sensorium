//! afk monitor — framework subsystem (not a `Source`).
//!
//! Polls a per-platform `idle_ms` backend, encodes "is the human at the
//! keyboard" as state intervals in `spool.sqlite::afk_interval`, and lets
//! downstream consumers (segmenter today, VLM dispatcher later) read those
//! intervals directly. No envelopes, no blobs, no outbox involvement.
//!
//! Design lives in `docs/sources.md` "framework 子系统：afk" and
//! `docs/DESIGN.md` "粗处理层". The schema and method surface are pinned in
//! `src/core/spool.rs`.

pub mod backend;
pub mod linux_wayland;
pub mod linux_x11;
pub mod macos;
pub mod windows;

use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use serde::Deserialize;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::Spool;

use self::backend::{IdleBackend, make_backend};

#[derive(Debug, Clone, Deserialize)]
pub struct AfkConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How often to sample `idle_ms`. Cheap; default 1s.
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
    /// `idle_ms` above this counts as `afk`. Default 2 minutes.
    #[serde(default = "default_idle_threshold_ms")]
    pub idle_threshold_ms: u64,
    /// A candidate state must hold for this long before the row flips.
    /// Suppresses single-sample blips. Default 2s.
    #[serde(default = "default_flip_debounce_ms")]
    pub flip_debounce_ms: u64,
    /// While the state holds, push the open row's `end_ms` this often.
    /// Default 30s — gives a "as of T, the user was {active|afk}" signal
    /// that survives a crash.
    #[serde(default = "default_heartbeat_ms")]
    pub heartbeat_ms: u64,
}

impl Default for AfkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_ms: default_poll_ms(),
            idle_threshold_ms: default_idle_threshold_ms(),
            flip_debounce_ms: default_flip_debounce_ms(),
            heartbeat_ms: default_heartbeat_ms(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_poll_ms() -> u64 {
    1_000
}
fn default_idle_threshold_ms() -> u64 {
    120_000
}
fn default_flip_debounce_ms() -> u64 {
    2_000
}
fn default_heartbeat_ms() -> u64 {
    30_000
}

const STATE_ACTIVE: &str = "active";
const STATE_AFK: &str = "afk";

pub struct AfkMonitor;

impl AfkMonitor {
    /// Spawn the afk monitor task. Cancellation triggers a final heartbeat
    /// on the open row, then exit. Persistent spool errors propagate via
    /// `cancel.cancel()` so the daemon shuts down rather than spinning on a
    /// broken DB — matches how `Source` impls handle the same failure mode.
    pub fn spawn(
        spool: Spool,
        host: String,
        session_id: String,
        cfg: AfkConfig,
        cancel: CancellationToken,
    ) -> JoinHandle<Result<()>> {
        let backend = make_backend();
        tokio::spawn(run(spool, host, session_id, cfg, cancel, backend))
    }
}

async fn run(
    spool: Spool,
    host: String,
    session_id: String,
    cfg: AfkConfig,
    cancel: CancellationToken,
    mut backend: Box<dyn IdleBackend>,
) -> Result<()> {
    info!(
        poll_ms = cfg.poll_ms,
        idle_threshold_ms = cfg.idle_threshold_ms,
        "afk monitor starting"
    );

    // Open the first row from the current sample.
    let first_idle = backend.idle_ms().unwrap_or_else(|e| {
        warn!(error = %e, "afk: initial idle_ms sample failed; treating as active");
        0
    });
    let mut current_state = state_for(&cfg, first_idle);
    let mut open_start_ms = now_ms();
    if let Err(e) = spool
        .afk_open_interval(&host, &session_id, current_state, open_start_ms)
        .await
    {
        warn!(error = %e, "afk: failed to open initial interval — shutting down");
        cancel.cancel();
        return Err(e);
    }
    let mut last_heartbeat_ms = open_start_ms;

    // Debounce streak — when `streak_state != current_state` for
    // `flip_debounce_ms`, we flip.
    let mut streak_state = current_state;
    let mut streak_started_ms = open_start_ms;

    let poll = Duration::from_millis(cfg.poll_ms);
    let mut next_tick = Instant::now() + poll;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let end_ms = now_ms();
                if let Err(e) = spool
                    .afk_heartbeat(&host, &session_id, open_start_ms, end_ms)
                    .await
                {
                    warn!(error = %e, "afk: final heartbeat failed");
                }
                info!("afk monitor stopping");
                return Ok(());
            }
            _ = sleep_until(next_tick) => {}
        }
        next_tick += poll;

        let idle = match backend.idle_ms() {
            Ok(v) => v,
            Err(e) => {
                // Treat as 0 (active) so we don't spuriously flip to afk on
                // transient query failures.
                warn!(error = %e, "afk: idle_ms sample failed; treating as 0");
                0
            }
        };
        let candidate = state_for(&cfg, idle);
        let sample_ms = now_ms();

        if candidate == current_state {
            // No flip in progress; reset the streak and consider a heartbeat.
            streak_state = current_state;
            streak_started_ms = sample_ms;
            if sample_ms - last_heartbeat_ms >= cfg.heartbeat_ms as i64 {
                if let Err(e) = spool
                    .afk_heartbeat(&host, &session_id, open_start_ms, sample_ms)
                    .await
                {
                    warn!(error = %e, "afk: heartbeat write failed — shutting down");
                    cancel.cancel();
                    return Err(e);
                }
                last_heartbeat_ms = sample_ms;
            }
            continue;
        }

        // Candidate differs from current.
        if candidate != streak_state {
            // Either we just started disagreeing with current, or the candidate
            // itself flipped during the streak — restart the timer.
            streak_state = candidate;
            streak_started_ms = sample_ms;
            continue;
        }

        // Same candidate as before, still disagreeing with current. Flip if
        // the streak is old enough.
        if sample_ms - streak_started_ms < cfg.flip_debounce_ms as i64 {
            continue;
        }

        // Flip. Pin the old row's end_ms at the flip instant, open the new row.
        let flip_ms = sample_ms;
        if let Err(e) = spool
            .afk_heartbeat(&host, &session_id, open_start_ms, flip_ms)
            .await
        {
            warn!(error = %e, "afk: close-on-flip heartbeat failed — shutting down");
            cancel.cancel();
            return Err(e);
        }
        if let Err(e) = spool
            .afk_open_interval(&host, &session_id, candidate, flip_ms)
            .await
        {
            warn!(error = %e, "afk: open-next-after-flip failed — shutting down");
            cancel.cancel();
            return Err(e);
        }
        info!(prev = current_state, next = candidate, "afk state flipped");
        current_state = candidate;
        open_start_ms = flip_ms;
        last_heartbeat_ms = flip_ms;
        streak_state = candidate;
        streak_started_ms = flip_ms;
    }
}

fn state_for(cfg: &AfkConfig, idle_ms: u64) -> &'static str {
    if idle_ms > cfg.idle_threshold_ms {
        STATE_AFK
    } else {
        STATE_ACTIVE
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Test backend that returns a series of scripted idle_ms values; once the
    /// script is exhausted, returns the final value forever. Each `idle_ms`
    /// call advances the index, so the script position is a function of how
    /// many polls have happened — not wall-clock time.
    struct ScriptedBackend {
        script: Vec<u64>,
        idx: Arc<AtomicU64>,
    }

    impl IdleBackend for ScriptedBackend {
        fn idle_ms(&mut self) -> Result<u64> {
            let i = self.idx.fetch_add(1, Ordering::Relaxed) as usize;
            Ok(*self.script.get(i).unwrap_or(self.script.last().unwrap()))
        }
    }

    /// Real-time tests run with sub-second intervals so they finish quickly
    /// while still exercising the streak / heartbeat code paths against the
    /// real `Utc::now()` clock used in production.
    #[tokio::test(flavor = "current_thread")]
    async fn flip_to_afk_after_debounce() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let cfg = AfkConfig {
            enabled: true,
            poll_ms: 25,
            idle_threshold_ms: 50,
            flip_debounce_ms: 100,
            heartbeat_ms: 60_000, // off the table during this test
        };
        let cancel = CancellationToken::new();
        // Boot sample says "active" (idle 0), subsequent samples are above
        // the threshold so the streak builds and we flip.
        let backend = Box::new(ScriptedBackend {
            script: vec![0, 200],
            idx: Arc::new(AtomicU64::new(0)),
        });
        let handle = tokio::spawn(run(
            spool.clone(),
            "h".into(),
            "s".into(),
            cfg,
            cancel.clone(),
            backend,
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        let rows = spool.afk_intervals_in_range(i64::MIN, i64::MAX).await.unwrap();
        assert!(rows.len() >= 2, "expected at least one flip, got {rows:?}");
        assert_eq!(rows[0].state, STATE_ACTIVE);
        assert!(
            rows.iter().any(|r| r.state == STATE_AFK),
            "no afk row written: {rows:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn heartbeat_advances_end_ms() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let cfg = AfkConfig {
            enabled: true,
            poll_ms: 25,
            idle_threshold_ms: 50,
            flip_debounce_ms: 60_000, // never flips during this test
            heartbeat_ms: 50,
        };
        let cancel = CancellationToken::new();
        let backend = Box::new(ScriptedBackend {
            script: vec![0; 64],
            idx: Arc::new(AtomicU64::new(0)),
        });
        let handle = tokio::spawn(run(
            spool.clone(),
            "h".into(),
            "s".into(),
            cfg,
            cancel.clone(),
            backend,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        let rows = spool.afk_intervals_in_range(i64::MIN, i64::MAX).await.unwrap();
        assert_eq!(rows.len(), 1, "expected exactly one row (no flip): {rows:?}");
        // end_ms must have moved past start_ms via heartbeats.
        assert!(rows[0].end_ms > rows[0].start_ms);
    }
}
