use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use tokio::task::JoinHandle;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::core::blob::BlobStore;
use crate::core::sink::DynSink;
use crate::core::spool::Spool;

/// Tunables for the fan-out [`Uploader`].
#[derive(Debug, Clone)]
pub struct UploaderConfig {
    pub batch: u32,
    pub flush: Duration,
    pub max_retries: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub gc_after: Duration,
    pub gc_interval: Duration,
}

impl Default for UploaderConfig {
    fn default() -> Self {
        Self {
            batch: 32,
            flush: Duration::from_millis(500),
            max_retries: 10,
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(300),
            gc_after: Duration::from_secs(24 * 3600),
            gc_interval: Duration::from_secs(60),
        }
    }
}

/// Fan-out worker. Spawns one task per sink (independent retry / backoff) plus a
/// blob GC task. All tasks observe a shared [`CancellationToken`].
pub struct Uploader {
    spool: Spool,
    blobs: BlobStore,
    sinks: Vec<DynSink>,
    cfg: UploaderConfig,
}

impl Uploader {
    pub fn new(spool: Spool, blobs: BlobStore, sinks: Vec<DynSink>, cfg: UploaderConfig) -> Self {
        Self {
            spool,
            blobs,
            sinks,
            cfg,
        }
    }

    pub fn spawn(self, cancel: CancellationToken) -> Vec<JoinHandle<Result<()>>> {
        let mut handles = Vec::new();
        let cfg = Arc::new(self.cfg);
        for sink in &self.sinks {
            let h = spawn_per_sink(
                sink.clone(),
                self.spool.clone(),
                self.blobs.clone(),
                cfg.clone(),
                cancel.clone(),
            );
            handles.push(h);
        }
        handles.push(spawn_gc(self.spool.clone(), self.blobs.clone(), cfg, cancel));
        handles
    }
}

fn spawn_per_sink(
    sink: DynSink,
    spool: Spool,
    blobs: BlobStore,
    cfg: Arc<UploaderConfig>,
    cancel: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let sink_id = sink.id().to_string();
        info!(sink = %sink_id, "uploader: sink worker started");
        let mut ticker = time::interval(cfg.flush);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!(sink = %sink_id, "uploader: cancelled");
                    break;
                }
                _ = ticker.tick() => {
                    if let Err(e) = drain_once(&sink, &spool, &blobs, &cfg).await {
                        error!(sink = %sink_id, error = %e, "uploader: drain loop error");
                    }
                }
            }
        }
        Ok(())
    })
}

async fn drain_once(
    sink: &DynSink,
    spool: &Spool,
    blobs: &BlobStore,
    cfg: &UploaderConfig,
) -> Result<()> {
    loop {
        let now_ms = Utc::now().timestamp_millis();
        let batch = spool.pending(sink.id(), cfg.batch, now_ms).await?;
        if batch.is_empty() {
            return Ok(());
        }

        let envelopes: Vec<_> = batch.iter().map(|p| p.envelope.clone()).collect();
        let ids: Vec<_> = batch.iter().map(|p| p.event_id).collect();
        let max_attempts = batch.iter().map(|p| p.attempts).max().unwrap_or(0);

        match sink.deliver(&envelopes, blobs).await {
            Ok(()) => {
                let now_ms = Utc::now().timestamp_millis();
                spool.mark_delivered(sink.id(), &ids, now_ms).await?;
                debug!(sink = %sink.id(), count = ids.len(), "uploader: delivered");
            }
            Err(e) => {
                let attempts = max_attempts + 1;
                let backoff = backoff_for(attempts, cfg);
                let next = Utc::now().timestamp_millis() + backoff.as_millis() as i64;
                let msg = format!("{e:#}");
                if attempts >= cfg.max_retries {
                    warn!(
                        sink = %sink.id(),
                        attempts,
                        error = %msg,
                        "uploader: max retries reached, will keep retrying with capped backoff",
                    );
                }
                spool.record_failure(sink.id(), &ids, &msg, next).await?;
                // Don't spin on the same batch in this tick.
                return Ok(());
            }
        }
    }
}

fn backoff_for(attempts: u32, cfg: &UploaderConfig) -> Duration {
    let exp = attempts.saturating_sub(1).min(20);
    let raw = cfg.base_backoff.saturating_mul(1u32 << exp);
    raw.min(cfg.max_backoff)
}

fn spawn_gc(
    spool: Spool,
    blobs: BlobStore,
    cfg: Arc<UploaderConfig>,
    cancel: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let mut ticker = time::interval(cfg.gc_interval);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("uploader: gc cancelled");
                    break;
                }
                _ = ticker.tick() => {
                    if let Err(e) = gc_once(&spool, &blobs, &cfg).await {
                        warn!(error = %e, "uploader: gc error");
                    }
                }
            }
        }
        Ok(())
    })
}

async fn gc_once(spool: &Spool, _blobs: &BlobStore, _cfg: &UploaderConfig) -> Result<()> {
    // v1 GC purges only outbox rows. Blob files are content-addressed and may
    // be shared across events; a refcount-aware blob sweep is a follow-up.
    let done = spool.fully_delivered(256).await?;
    if done.is_empty() {
        return Ok(());
    }
    spool.delete_events(&done).await?;
    debug!(count = done.len(), "uploader: gc'd delivered events");
    Ok(())
}
