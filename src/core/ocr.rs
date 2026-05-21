//! OCR hook — empty stub.
//!
//! The VLM dispatcher's per-source `render_for_vlm` (see `docs/vlm.md`
//! "render_for_vlm") may want to attach a short OCR snippet alongside the
//! image blob, so the model gets a textual anchor for the screenshot. We
//! don't ship an OCR engine yet — wiring it up is a separate piece — but
//! the call site is already there, talking to this trait. Today everything
//! uses [`NoOpOcr`] which returns an empty string.
//!
//! When a real backend lands (tesseract, paddle, whatever) it implements
//! [`Ocr`] and gets injected into the renderer; nothing else in the
//! pipeline has to change.

/// Pluggable OCR backend. Implementations must be cheap to call from the
/// dispatcher hot path: this is a fanned-out call per screenshot envelope.
pub trait Ocr: Send + Sync {
    /// Extract a short text snippet from an encoded image (PNG / WebP / etc.).
    /// Returning `Ok("")` is the recommended "no text found / unsupported"
    /// behaviour — it lets the render hook stay branch-free.
    fn extract(&self, img_bytes: &[u8]) -> anyhow::Result<String>;
}

/// Stub OCR backend. Always returns `Ok(String::new())`. Used until a real
/// OCR engine is wired in; lets `render_for_vlm` call OCR unconditionally
/// without producing garbage output.
pub struct NoOpOcr;

impl Ocr for NoOpOcr {
    fn extract(&self, _img_bytes: &[u8]) -> anyhow::Result<String> {
        Ok(String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_returns_empty() {
        let ocr = NoOpOcr;
        let out = ocr.extract(b"not an image at all").unwrap();
        assert!(out.is_empty());
    }
}
