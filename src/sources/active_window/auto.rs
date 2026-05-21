use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use image::DynamicImage;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};
use webp::Encoder;

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::source::{Source, SpoolWriter};
use crate::core::vlm::VlmRender;
use crate::sources::active_window::exe_path;
use crate::sources::active_window::probe::{self, ActiveWindow};

#[derive(Debug, Clone, Deserialize)]
pub struct ActiveWindowConfig {
    /// How often (in milliseconds) to poll xcap for the focused window.
    /// Active-window probe is cheap — sub-second is fine — and the source
    /// only emits an envelope when the focused window's *identity* changes
    /// (window id / pid / app / monitor). Title and geometry differences
    /// are deliberately ignored to avoid the firehose of browser-tab,
    /// terminal-prompt, and TUI-spinner title churn: those signals belong
    /// in dedicated plugins (browser extension, terminal log), not here.
    /// The current title is still recorded inside the emitted envelope as
    /// context — just not used to decide whether to emit.
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,

    /// Minimum dwell time before a new focus identity is committed. Probes
    /// observing the same new identity for shorter than this are treated as
    /// transient (e.g. window snapped focus while the user moved the mouse)
    /// and discarded — the previously emitted identity remains current. Set
    /// to 0 to disable debouncing (emit on first observation).
    #[serde(default = "default_min_hold_ms")]
    pub min_hold_ms: u64,

    /// If true (default), focus events whose owning process is sensoriumd
    /// itself (`std::process::id()`) are dropped. This filters the noise
    /// produced when this daemon's own UI (e.g. the Tauri quickcapture
    /// popup) briefly grabs focus.
    #[serde(default = "default_true")]
    pub exclude_self: bool,

    /// Drop focus events whose owning process's exe path starts with any of
    /// these prefixes. Matched verbatim against `exe_path::exe_for_pid` on
    /// each platform (`/proc/<pid>/exe` on Linux, `QueryFullProcessImageNameW`
    /// on Windows). Useful for third-party screenshot tools / overlays whose
    /// focus flicker would otherwise pollute the segmentation stream.
    #[serde(default)]
    pub exclude_exes: Vec<PathBuf>,

    /// Whether each committed `active_window.changed` envelope should carry
    /// a WebP-encoded screenshot of the focused window in its `blob_refs`.
    /// Cheap because focus changes are sparse (`min_hold_ms` already gates),
    /// and gives downstream OCR a tightly-bounded target without breaking
    /// the screenshot source's "monitor pixels only" rule (see
    /// `docs/capture-signal.md`). Failure to capture (xcap error, window
    /// gone between probe and capture) degrades to "no blob" rather than
    /// dropping the envelope.
    #[serde(default = "default_true")]
    pub capture_pixels: bool,

    /// WebP quality for the focused-window image. `>= 100` selects lossless.
    /// Default 80 — windows usually contain text and UI, so a touch higher
    /// than the monitor-stream default.
    #[serde(default = "default_webp_quality")]
    pub webp_quality: f32,
}

fn default_poll_ms() -> u64 {
    500
}

fn default_min_hold_ms() -> u64 {
    1500
}

fn default_true() -> bool {
    true
}

fn default_webp_quality() -> f32 {
    80.0
}

impl Default for ActiveWindowConfig {
    fn default() -> Self {
        Self {
            poll_ms: default_poll_ms(),
            min_hold_ms: default_min_hold_ms(),
            exclude_self: default_true(),
            exclude_exes: Vec::new(),
            capture_pixels: default_true(),
            webp_quality: default_webp_quality(),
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
    blobs: BlobStore,
}

impl ActiveWindowSource {
    pub fn new(cfg: ActiveWindowConfig, blobs: BlobStore) -> Self {
        Self { cfg, blobs }
    }
}

#[async_trait]
impl Source for ActiveWindowSource {
    fn id(&self) -> &str {
        "active_window"
    }

    fn run(self: Box<Self>, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<Result<()>> {
        let cfg = self.cfg.clone();
        let blobs = self.blobs.clone();
        tokio::spawn(async move {
            info!(
                poll_ms = cfg.poll_ms,
                min_hold_ms = cfg.min_hold_ms,
                exclude_self = cfg.exclude_self,
                excludes = cfg.exclude_exes.len(),
                "active_window source: starting"
            );
            let mut ticker = time::interval(Duration::from_millis(cfg.poll_ms.max(50)));
            ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

            let self_pid = std::process::id();
            let min_hold = Duration::from_millis(cfg.min_hold_ms);

            // Tracks the identity of the last *emitted* focused window so we
            // can decide whether the next poll represents a real focus change.
            // Outer `None` = "haven't observed yet" (so the very first poll
            // always emits, even if focus is absent); inner `None` = "observed,
            // no focused window"; inner `Some(...)` = identity of that window.
            //
            // Identity intentionally excludes `title` and geometry — see
            // `ActiveWindowConfig::poll_ms` for the rationale.
            let mut last_identity: Option<Option<FocusIdentity>> = None;

            // Candidate identity awaiting min_hold confirmation. `None` =
            // nothing pending; `Some((id, seen_since, sample))` = observed
            // this identity at `seen_since` and have not yet hit min_hold.
            // `sample` is the most recent full ActiveWindow observed for the
            // candidate, so we can carry the latest title/geometry into the
            // emit when the hold time clears.
            let mut pending: Option<(Option<FocusIdentity>, Instant, Option<ActiveWindow>)> = None;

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
                        let raw = match poll_once().await {
                            Ok(v) => v,
                            Err(e) => {
                                error!(error = %e, "active_window source: probe failed");
                                continue;
                            }
                        };

                        // Apply exclusion BEFORE deriving identity / committing
                        // anything: an excluded probe must look exactly like
                        // "no observation happened this tick" so the previously
                        // emitted identity stays the current one — no pending
                        // gets started, no last_identity flips to None.
                        if is_excluded(&raw, self_pid, &cfg) {
                            trace!("active_window source: excluded focus (self/exe match)");
                            continue;
                        }

                        let curr_identity = raw.as_ref().map(FocusIdentity::of);

                        // Same identity we've already emitted? Nothing to do.
                        if last_identity.as_ref() == Some(&curr_identity) {
                            pending = None;
                            continue;
                        }

                        // Decide whether this observation should commit now.
                        let should_commit = if min_hold.is_zero() {
                            true
                        } else {
                            match &mut pending {
                                Some((pid_id, seen_since, sample)) if *pid_id == curr_identity => {
                                    // Refresh the most-recent sample but keep seen_since.
                                    *sample = raw.clone();
                                    seen_since.elapsed() >= min_hold
                                }
                                _ => {
                                    pending = Some((curr_identity.clone(), Instant::now(), raw.clone()));
                                    false
                                }
                            }
                        };

                        if !should_commit {
                            continue;
                        }

                        // Carry forward the latest sample observed during the hold window
                        // (it has the freshest title / geometry, though identity is unchanged).
                        let to_emit = match &pending {
                            Some((_, _, sample)) => sample.clone(),
                            None => raw,
                        };

                        match emit(&out, &blobs, &cfg, &to_emit).await {
                            Ok(()) => {
                                debug!(
                                    app = to_emit.as_ref().map(|w| w.app_name.as_str()).unwrap_or("<none>"),
                                    "active_window source: change emitted"
                                );
                                last_identity = Some(curr_identity);
                                pending = None;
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
                                // Leave `pending` intact so the next tick can
                                // re-attempt the same identity without restarting
                                // its hold timer.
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

/// The slice of `ActiveWindow` state we treat as "this is the same focused
/// window". Title, position, and size are excluded on purpose; see
/// `ActiveWindowConfig::poll_ms` for why.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusIdentity {
    id: u32,
    pid: Option<u32>,
    app_name: String,
    monitor_id: Option<u32>,
}

impl FocusIdentity {
    fn of(w: &ActiveWindow) -> Self {
        Self {
            id: w.id,
            pid: w.pid,
            app_name: w.app_name.clone(),
            monitor_id: w.monitor_id,
        }
    }
}

/// Apply `exclude_self` (pid match against our own) and `exclude_exes` (exe
/// path prefix match). Returns true if this observation should be treated as
/// "didn't happen". `None` (no focused window) is never excluded — it's a
/// real observation that the user has nothing focused.
fn is_excluded(raw: &Option<ActiveWindow>, self_pid: u32, cfg: &ActiveWindowConfig) -> bool {
    let Some(w) = raw else {
        return false;
    };
    let Some(pid) = w.pid else {
        return false;
    };
    if cfg.exclude_self && pid == self_pid {
        return true;
    }
    if !cfg.exclude_exes.is_empty() {
        if let Some(exe) = exe_path::exe_for_pid(pid) {
            for prefix in &cfg.exclude_exes {
                if exe.starts_with(prefix) || exe == *prefix {
                    return true;
                }
            }
        }
    }
    false
}

async fn poll_once() -> Result<Option<ActiveWindow>> {
    let res = tokio::task::spawn_blocking(probe::probe)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(res)
}

async fn emit(
    out: &SpoolWriter,
    blobs: &BlobStore,
    cfg: &ActiveWindowConfig,
    current: &Option<ActiveWindow>,
) -> Result<()> {
    let now = Utc::now();
    let mut built = match current {
        Some(w) => Envelope::builder("active_window", "active_window.changed")
            .occurred_at(now)
            .payload(&ChangedPayload { window: w.clone() })?,
        None => Envelope::builder("active_window", "active_window.lost")
            .occurred_at(now)
            .payload(&LostPayload {})?,
    };

    // Attach a WebP of the focused window's pixels for `.changed` events
    // when configured. `.lost` carries no pixels by definition.
    if cfg.capture_pixels {
        if let Some(w) = current {
            match capture_window_webp(w.id, cfg.webp_quality).await {
                Ok(Some(bytes)) => match blobs.put(bytes, "image/webp").await {
                    Ok(blob) => {
                        built = built.blob(blob);
                    }
                    Err(e) => warn!(
                        error = %e,
                        "active_window source: blob put failed; emitting envelope without image"
                    ),
                },
                Ok(None) => {
                    debug!(
                        window_id = w.id,
                        "active_window source: window gone before pixel capture"
                    );
                }
                Err(e) => warn!(
                    error = %e,
                    "active_window source: pixel capture failed; emitting envelope without image"
                ),
            }
        }
    }

    out.write(built).await?;
    Ok(())
}

/// Re-enumerate windows in a `spawn_blocking` context, locate the one whose
/// xcap id matches `target_id`, capture its pixels, encode as WebP, and
/// return the bytes. Returns `Ok(None)` if the window is gone between probe
/// and capture (a normal race we should swallow, not error on).
async fn capture_window_webp(target_id: u32, quality: f32) -> Result<Option<Vec<u8>>> {
    tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>> {
        let Some(img) = capture_window_pixels_blocking(target_id)? else {
            return Ok(None);
        };
        let bytes = encode_webp(&img, quality)?;
        Ok(Some(bytes))
    })
    .await
    .map_err(|e| anyhow::anyhow!(e))?
}

fn capture_window_pixels_blocking(target_id: u32) -> Result<Option<DynamicImage>> {
    use xcap::Window;
    let windows = Window::all()?;
    for w in windows {
        if w.id().ok() == Some(target_id) {
            let img = w.capture_image()?;
            return Ok(Some(DynamicImage::ImageRgba8(img)));
        }
    }
    Ok(None)
}

fn encode_webp(img: &DynamicImage, quality: f32) -> Result<Vec<u8>> {
    let enc = Encoder::from_image(img).map_err(|e| anyhow::anyhow!("webp encoder: {e}"))?;
    let data = if quality >= 100.0 {
        enc.encode_lossless()
    } else {
        enc.encode(quality)
    };
    Ok(data.to_vec())
}

/// Render an `active_window.changed` envelope into a VLM prompt snippet.
/// Returns `None` for `active_window.lost` and unrelated kinds — losing
/// focus carries no visual information the model can use.
///
/// Title preference order: `title` (most informative) → `app_name` →
/// `<unknown>`. Empty strings are treated as missing.
pub fn render_for_vlm(env: &Envelope) -> Option<VlmRender> {
    if env.source != "active_window" || env.kind != "active_window.changed" {
        return None;
    }

    let window = env.payload.get("window")?;
    let title = window
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let app = window
        .get("app_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let label = title.or(app).unwrap_or("<unknown>");
    let text = format!("Focused: \"{label}\"");
    let blobs = env.blob_refs.clone();
    Some(VlmRender { text, blobs })
}
