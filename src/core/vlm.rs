//! VLM dispatcher types (foundation).
//!
//! The dispatcher itself — windowing, batching, HTTP calls, retry — lives in
//! a separate chunk and will be added to this module later. For now this
//! file just defines the shared types so per-source `render_for_vlm`
//! functions (under `src/sources/*`) can return them. See `docs/vlm.md`
//! "render_for_vlm" for the design contract.
//!
//! Wiring intent: each enabled source crate exposes
//! `pub fn render_for_vlm(env: &Envelope) -> Option<VlmRender>`. The
//! dispatcher walks a window of envelopes, calls the matching renderer
//! based on `env.source`, and concatenates the resulting text + blobs into
//! the prompt sent to the VLM. Returning `None` means "skip this envelope"
//! (e.g. `meta.session.*`, lifecycle / synthetic events that have nothing
//! visual to render).

use crate::BlobRef;

/// Per-envelope render output. `text` is what the dispatcher splices into
/// the prompt (one snippet per envelope, concatenated in seq order); `blobs`
/// is the list of image references attached to that snippet.
#[derive(Debug, Clone)]
pub struct VlmRender {
    pub text: String,
    pub blobs: Vec<BlobRef>,
}
