use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use async_trait::async_trait;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::core::envelope::{Envelope, EnvelopeBuilder};
use crate::core::spool::Spool;

/// Per-source identity injected into every [`Envelope`] this source emits.
#[derive(Debug, Clone)]
pub struct SourceIdentity {
    pub source: String,
    pub host: String,
    pub session_id: String,
}

/// Handle a [`Source`] uses to append envelopes to the spool. Owns the per-source
/// monotonic `seq` counter and stamps identity fields onto each event.
#[derive(Clone)]
pub struct SpoolWriter {
    spool: Spool,
    identity: SourceIdentity,
    seq: Arc<AtomicU64>,
    sink_ids: Arc<Vec<String>>,
}

impl SpoolWriter {
    pub fn new(
        spool: Spool,
        identity: SourceIdentity,
        start_seq: u64,
        sink_ids: Arc<Vec<String>>,
    ) -> Self {
        Self {
            spool,
            identity,
            seq: Arc::new(AtomicU64::new(start_seq)),
            sink_ids,
        }
    }

    /// Build an envelope from `b`, stamp identity/seq, persist it to the spool,
    /// and register pending-delivery rows for every enabled sink.
    pub async fn write(&self, b: EnvelopeBuilder) -> Result<Uuid> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let envelope = Envelope {
            event_id: Uuid::now_v7(),
            source: self.identity.source.clone(),
            kind: b.kind,
            schema_version: b.schema_version,
            occurred_at: b.occurred_at,
            seq,
            host: self.identity.host.clone(),
            session_id: self.identity.session_id.clone(),
            payload: b.payload,
            blob_refs: b.blob_refs,
        };
        // Note: build-time `source` from b is ignored — identity wins.
        let id = envelope.event_id;
        self.spool.append(&envelope, &self.sink_ids).await?;
        Ok(id)
    }
}

/// A horizontally-extensible signal collector. Each source owns its own
/// preprocessing (capture, dedup, encoding, privacy filter) and writes finished
/// [`Envelope`]s into the spool. Sources never wait on remote sinks.
#[async_trait]
pub trait Source: Send + 'static {
    fn id(&self) -> &str;

    /// Take ownership of the source and spawn its background task. The returned
    /// handle is owned by the daemon. Implementations MUST listen on `cancel`
    /// for graceful shutdown.
    fn run(self: Box<Self>, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<Result<()>>;
}
