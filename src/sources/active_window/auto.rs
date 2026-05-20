use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::core::envelope::Envelope;
use crate::core::source::{Source, SpoolWriter};
use crate::sources::active_window::probe::{self, ActiveWindow};

#[derive(Debug, Clone, Deserialize)]
pub struct ActiveWindowConfig {
    /// How often (in milliseconds) to poll xcap for the focused window.
    /// Active-window probe is cheap — sub-second is fine — and the source
    /// only writes an envelope when the focused window actually changes.
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
}

fn default_poll_ms() -> u64 {
    500
}

impl Default for ActiveWindowConfig {
    fn default() -> Self {
        Self {
            poll_ms: default_poll_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ChangedPayload {
    window: ActiveWindow,
}

#[derive(Debug, Clone, Serialize)]
struct LostPayload {}

pub struct ActiveWindowSource {
    cfg: ActiveWindowConfig,
}

impl ActiveWindowSource {
    pub fn new(cfg: ActiveWindowConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl Source for ActiveWindowSource {
    fn id(&self) -> &str {
        "active_window"
    }

    fn run(self: Box<Self>, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<Result<()>> {
        let cfg = self.cfg.clone();
        tokio::spawn(async move {
            info!("active_window source: starting (poll={}ms)", cfg.poll_ms);
            let mut ticker = time::interval(Duration::from_millis(cfg.poll_ms.max(50)));
            ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

            // None = "haven't observed yet"; Some(None) = "observed, no window";
            // Some(Some(w)) = "observed, this window was focused".
            let mut last: Option<Option<ActiveWindow>> = None;
            // Consecutive emit failures. The polling loop will retry on the
            // next tick (the change isn't recorded into `last` until emit
            // succeeds), but a persistently failing spool is not something we
            // can recover from — bail out and bring the daemon down with us.
            let mut emit_failures: u32 = 0;
            const EMIT_FAILURE_LIMIT: u32 = MAX_CONSECUTIVE_EMIT_FAILURES;

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("active_window source: cancelled");
                        break;
                    }
                    _ = ticker.tick() => {
                        match poll_once().await {
                            Ok(current) => {
                                if last.as_ref() != Some(&current) {
                                    match emit(&out, &current).await {
                                        Ok(()) => {
                                            debug!(
                                                app = current.as_ref().map(|w| w.app_name.as_str()).unwrap_or("<none>"),
                                                "active_window source: change emitted"
                                            );
                                            last = Some(current);
                                            emit_failures = 0;
                                        }
                                        Err(e) => {
                                            emit_failures += 1;
                                            warn!(
                                                error = %e,
                                                consecutive_failures = emit_failures,
                                                "active_window source: emit failed; will retry next tick"
                                            );
                                            if emit_failures >= EMIT_FAILURE_LIMIT {
                                                error!(
                                                    consecutive_failures = emit_failures,
                                                    "active_window source: spool writes failing persistently — aborting"
                                                );
                                                cancel.cancel();
                                                return Err(anyhow::anyhow!(
                                                    "active_window source: {emit_failures} consecutive spool write failures: {e}"
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                error!(error = %e, "active_window source: probe failed");
                            }
                        }
                    }
                }
            }
            info!("active_window source: finished");
            Ok(())
        })
    }
}

const MAX_CONSECUTIVE_EMIT_FAILURES: u32 = 10;

async fn poll_once() -> Result<Option<ActiveWindow>> {
    let res = tokio::task::spawn_blocking(probe::probe)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(res)
}

async fn emit(out: &SpoolWriter, current: &Option<ActiveWindow>) -> Result<()> {
    let now = Utc::now();
    let built = match current {
        Some(w) => Envelope::builder("active_window", "active_window.changed")
            .occurred_at(now)
            .payload(&ChangedPayload { window: w.clone() })?,
        None => Envelope::builder("active_window", "active_window.lost")
            .occurred_at(now)
            .payload(&LostPayload {})?,
    };
    out.write(built).await?;
    Ok(())
}
