use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::sink::Sink;

#[derive(Debug, Clone, Deserialize)]
pub struct BackendSinkConfig {
    #[serde(default)]
    pub id: Option<String>,
    pub url: String,
    #[serde(default)]
    pub auth_bearer: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// If true, base64-encode blob bytes inline. If false, the backend is
    /// expected to read blobs out-of-band (e.g. shared filesystem or follow-up
    /// upload route). Default false; protocol is stubbed.
    #[serde(default)]
    pub inline_blobs: bool,
}

fn default_timeout_secs() -> u64 {
    30
}

pub struct BackendSink {
    id: String,
    url: String,
    auth_bearer: Option<String>,
    client: Client,
    inline_blobs: bool,
}

#[derive(Debug, Serialize)]
struct IngestRequest<'a> {
    envelopes: &'a [Envelope],
    #[serde(skip_serializing_if = "Option::is_none")]
    blobs: Option<Vec<InlineBlob>>,
}

#[derive(Debug, Serialize)]
struct InlineBlob {
    sha256: String,
    mime: String,
    /// base64
    data: String,
}

impl BackendSink {
    pub fn new(cfg: BackendSinkConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .context("backend sink: build http client")?;
        Ok(Self {
            id: cfg.id.unwrap_or_else(|| "backend".into()),
            url: cfg.url,
            auth_bearer: cfg.auth_bearer,
            client,
            inline_blobs: cfg.inline_blobs,
        })
    }
}

#[async_trait]
impl Sink for BackendSink {
    fn id(&self) -> &str {
        &self.id
    }

    async fn deliver(&self, batch: &[Envelope], blobs: &BlobStore) -> Result<()> {
        let blob_payload = if self.inline_blobs {
            let mut out = Vec::new();
            for env in batch {
                for r in &env.blob_refs {
                    let bytes = blobs.read(r).await?;
                    out.push(InlineBlob {
                        sha256: r.sha256_hex(),
                        mime: r.mime.clone(),
                        data: base64_encode(&bytes),
                    });
                }
            }
            Some(out)
        } else {
            None
        };

        let body = IngestRequest {
            envelopes: batch,
            blobs: blob_payload,
        };

        let mut req = self.client.post(&self.url).json(&body);
        if let Some(token) = &self.auth_bearer {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("backend sink: http send")?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            // 4xx is non-retryable in principle, but for v1 we let the uploader
            // retry everything and rely on idempotency. Future: split 4xx → dead-letter.
            bail!("backend sink: {} {}: {}", status.as_u16(), reason(status), truncate(&text, 512));
        }
        Ok(())
    }
}

fn reason(s: StatusCode) -> &'static str {
    s.canonical_reason().unwrap_or("")
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", &s[..max])
    }
}

/// Tiny base64 encoder (RFC 4648, no padding stripping). Avoids pulling another
/// crate for the one place we need it.
fn base64_encode(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    let chunks = input.chunks_exact(3);
    let rem = chunks.remainder();
    for c in chunks {
        let n = (c[0] as u32) << 16 | (c[1] as u32) << 8 | (c[2] as u32);
        out.push(A[((n >> 18) & 0x3F) as usize] as char);
        out.push(A[((n >> 12) & 0x3F) as usize] as char);
        out.push(A[((n >> 6) & 0x3F) as usize] as char);
        out.push(A[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        0 => {}
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(A[((n >> 18) & 0x3F) as usize] as char);
            out.push(A[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (rem[0] as u32) << 16 | (rem[1] as u32) << 8;
            out.push(A[((n >> 18) & 0x3F) as usize] as char);
            out.push(A[((n >> 12) & 0x3F) as usize] as char);
            out.push(A[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => unreachable!(),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
