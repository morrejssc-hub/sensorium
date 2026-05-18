use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;

pub type DynSink = Arc<dyn Sink>;

/// A remote (or local-test) delivery target for envelopes.
///
/// Implementations MUST be idempotent on `Envelope::event_id` — the uploader
/// will retry until [`deliver`] returns `Ok(())`, and may redeliver a batch
/// across process restarts.
#[async_trait]
pub trait Sink: Send + Sync + 'static {
    fn id(&self) -> &str;

    async fn deliver(&self, batch: &[Envelope], blobs: &BlobStore) -> Result<()>;
}
