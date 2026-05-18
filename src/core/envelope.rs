use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::blob::BlobRef;

/// Unified event envelope. Sources emit these into the spool; sinks deliver them.
///
/// `event_id` (UUIDv7) is the idempotency key — every sink must treat duplicate
/// deliveries of the same `event_id` as a no-op on its end.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub event_id: Uuid,
    pub source: String,
    pub kind: String,
    pub schema_version: u16,
    pub occurred_at: DateTime<Utc>,
    pub seq: u64,
    pub host: String,
    pub session_id: String,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub blob_refs: Vec<BlobRef>,
}

impl Envelope {
    pub fn builder(source: impl Into<String>, kind: impl Into<String>) -> EnvelopeBuilder {
        EnvelopeBuilder {
            source: source.into(),
            kind: kind.into(),
            schema_version: 1,
            occurred_at: Utc::now(),
            payload: serde_json::Value::Null,
            blob_refs: Vec::new(),
        }
    }
}

/// Builder; `seq`, `host`, `session_id` and `event_id` are filled in by [`SpoolWriter`].
pub struct EnvelopeBuilder {
    pub source: String,
    pub kind: String,
    pub schema_version: u16,
    pub occurred_at: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub blob_refs: Vec<BlobRef>,
}

impl EnvelopeBuilder {
    pub fn schema_version(mut self, v: u16) -> Self {
        self.schema_version = v;
        self
    }

    pub fn occurred_at(mut self, t: DateTime<Utc>) -> Self {
        self.occurred_at = t;
        self
    }

    pub fn payload<T: Serialize>(mut self, p: &T) -> anyhow::Result<Self> {
        self.payload = serde_json::to_value(p)?;
        Ok(self)
    }

    pub fn payload_value(mut self, v: serde_json::Value) -> Self {
        self.payload = v;
        self
    }

    pub fn blob(mut self, b: BlobRef) -> Self {
        self.blob_refs.push(b);
        self
    }

    pub fn blobs(mut self, bs: impl IntoIterator<Item = BlobRef>) -> Self {
        self.blob_refs.extend(bs);
        self
    }
}

