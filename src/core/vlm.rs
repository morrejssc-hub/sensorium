//! VLM dispatcher — windowing, priority queue, worker, retry, recovery.
//!
//! Design lives in `docs/vlm.md`. This module owns the implementation; the
//! per-source `render_for_vlm` functions (see `docs/sources.md` "VLM ——
//! source 侧契约") are plain functions registered into a [`RendererRegistry`]
//! at startup.
//!
//! ```text
//! sources ──emit──► SpoolWriter.write ──┐
//!                                       ▼
//!                                  envelope_tx (mpsc)
//!                                       │
//!                                       ▼
//!                                    Watcher (renders + windowing)
//!                                       │
//!                                       ▼ closed window
//!                                  PriorityQueue (User > Normal > Backfill)
//!                                       │
//!                                       ▼
//!                                    Worker(s) (HTTP → emit vlm.window.described)
//! ```
//!
//! The dispatcher is owned by `sensoriumd` (single-writer invariant). It
//! lives entirely in-process; `vlm_cursor` is the only on-disk surface, and
//! only the watcher writes to it after a window has been fully emitted.
//!
//! ## What's stubbed
//!
//! * `Priority::Backfill` exists in the queue but there is no producer yet.
//!   Adding a background scanner that scans the outbox for uncovered ranges
//!   and pushes `Backfill` windows is future work (see vlm.md "## 演进路径").

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use chrono::Utc;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::BlobRef;
use crate::afk::AfkState;
use crate::config::{VlmConfig, VlmRetryConfig, VlmWindowConfig};
use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::source::{SourceIdentity, SpoolWriter};
use crate::core::spool::Spool;

/// Per-envelope render output. `text` is what the dispatcher splices into
/// the prompt (one snippet per envelope, concatenated in seq order); `blobs`
/// is the list of image references attached to that snippet.
#[derive(Debug, Clone)]
pub struct VlmRender {
    pub text: String,
    pub blobs: Vec<BlobRef>,
}

/// Signature of a per-source render function. Returning `None` means
/// "ignore this envelope" — the watcher won't include it in any window.
pub type RendererFn = fn(&Envelope) -> Option<VlmRender>;

/// Mapping from `Envelope.source` to its renderer. Built at startup by the
/// daemon and treated as immutable for the dispatcher's lifetime.
#[derive(Default, Clone)]
pub struct RendererRegistry {
    inner: HashMap<String, RendererFn>,
}

impl RendererRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(mut self, source: impl Into<String>, render: RendererFn) -> Self {
        self.inner.insert(source.into(), render);
        self
    }

    pub fn get(&self, source: &str) -> Option<RendererFn> {
        self.inner.get(source).copied()
    }
}

/// Window priority. User edits jump the line; normal capture flow is
/// `Normal`; future backfill scanners use `Backfill`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    User,
    Normal,
    Backfill,
}

/// A closed window heading for a worker.
#[derive(Debug, Clone)]
pub struct ClosedWindow {
    pub events: Vec<Envelope>,
    pub priority: Priority,
}

/// Three-level priority queue. Pops `User > Normal > Backfill`, FIFO within
/// each level. v1 has no aging / fairness — see vlm.md "永远饿不死低优先级"
/// note (the assumption is User load is bursty, not sustained).
#[derive(Default)]
struct PriorityQueue {
    user: VecDeque<ClosedWindow>,
    normal: VecDeque<ClosedWindow>,
    backfill: VecDeque<ClosedWindow>,
}

impl PriorityQueue {
    fn push(&mut self, w: ClosedWindow) {
        match w.priority {
            Priority::User => self.user.push_back(w),
            Priority::Normal => self.normal.push_back(w),
            Priority::Backfill => self.backfill.push_back(w),
        }
    }

    fn pop(&mut self) -> Option<ClosedWindow> {
        self.user
            .pop_front()
            .or_else(|| self.normal.pop_front())
            .or_else(|| self.backfill.pop_front())
    }
}

/// User-priority entry point. Either pass an explicit `event_ids` list (the
/// dispatcher pulls envelopes from the spool) or a `(start_ms, end_ms)`
/// range (the dispatcher pulls envelopes whose `occurred_at` lands inside).
///
/// Used by the viewer's `POST /api/segments/:id/redescribe` route.
#[derive(Debug, Clone)]
pub enum UserRedescribeReq {
    EventIds(Vec<String>),
    Range { start_ms: i64, end_ms: i64 },
}

/// Façade returned by [`VlmDispatcher::spawn`]. Drop to detach.
pub struct VlmHandle {
    pub join_handles: Vec<JoinHandle<Result<()>>>,
    /// Fanout channel. Hand a clone to every [`SpoolWriter`] so it can mirror
    /// successful writes into the dispatcher. See `SpoolWriter::with_event_tx`.
    pub envelope_tx: mpsc::Sender<Envelope>,
    /// User-priority entry point. Send a request here to queue a window with
    /// `Priority::User`. Returns `Err` only if the dispatcher has shut down.
    pub redescribe_tx: mpsc::Sender<UserRedescribeReq>,
    /// Inner state shared with workers; held here so callers can build helpers
    /// (e.g. the viewer's `RedescribeHandle`) that observe state without going
    /// back through the channel.
    inner: Arc<DispatcherShared>,
}

impl VlmHandle {
    /// True once any worker has hit the retry ceiling and tripped the
    /// dispatcher-wide kill switch (see vlm.md "### 错误处理").
    pub fn disabled(&self) -> bool {
        self.inner.disabled.load(Ordering::Relaxed)
    }
}

/// Builder for the dispatcher. Mostly here so the call site reads as
/// `VlmDispatcher::builder().register(...).register(...).spawn(...)`.
pub struct VlmDispatcher;

impl VlmDispatcher {
    pub fn builder() -> VlmDispatcherBuilder {
        VlmDispatcherBuilder {
            registry: RendererRegistry::new(),
        }
    }
}

pub struct VlmDispatcherBuilder {
    registry: RendererRegistry,
}

impl VlmDispatcherBuilder {
    pub fn register(mut self, source: impl Into<String>, render: RendererFn) -> Self {
        self.registry = self.registry.register(source, render);
        self
    }

    /// Replace the registry wholesale. Useful when sensoriumd builds a
    /// feature-gated registry separately and just hands it in.
    pub fn with_registry(mut self, registry: RendererRegistry) -> Self {
        self.registry = registry;
        self
    }

    /// Spawn the dispatcher and return its handle. The recovery replay
    /// (outbox tail since the cursor, filtered by previously-described
    /// event ids) happens here, synchronously, before the returned channel
    /// accepts live events.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        self,
        cfg: VlmConfig,
        spool: Spool,
        blobs: BlobStore,
        sink_ids: Arc<Vec<String>>,
        host: String,
        session_id: String,
        afk_state: Option<watch::Receiver<AfkState>>,
        cancel: CancellationToken,
    ) -> Result<VlmHandle> {
        // Channel sizing: pick something generous. Sources write at most a
        // few events / sec each; the dispatcher only blocks on the HTTP
        // call, so the backlog should stay short. 1024 lets us tolerate a
        // brief stall without dropping anything.
        let (envelope_tx, envelope_rx) = mpsc::channel::<Envelope>(1024);
        let (redescribe_tx, redescribe_rx) = mpsc::channel::<UserRedescribeReq>(64);

        let registry = Arc::new(self.registry);
        let queue: Arc<Mutex<PriorityQueue>> = Arc::new(Mutex::new(PriorityQueue::default()));
        let notify = Arc::new(Notify::new());
        let disabled = Arc::new(AtomicBool::new(false));

        // Dispatcher-owned SpoolWriter. We do NOT attach a fanout channel
        // here — vlm-emitted envelopes loop back through `SpoolWriter.write`'s
        // `if env.source != "vlm"` gate as a belt-and-braces second line of
        // defence, but skipping it at the source removes the need entirely.
        let start_seq = spool.max_seq(VLM_SOURCE).await?;
        let writer = SpoolWriter::new(
            spool.clone(),
            SourceIdentity {
                source: VLM_SOURCE.into(),
                host: host.clone(),
                session_id: session_id.clone(),
            },
            start_seq,
            sink_ids.clone(),
        );

        let shared = Arc::new(DispatcherShared {
            cfg: cfg.clone(),
            spool: spool.clone(),
            blobs,
            writer,
            queue: queue.clone(),
            notify: notify.clone(),
            disabled: disabled.clone(),
            // Atomic for cross-task lock-free reads from any worker that
            // wants to honour the latest broadcast value.
            current_afk: Arc::new(AtomicI64::new(afk_to_int(
                afk_state
                    .as_ref()
                    .map(|r| *r.borrow())
                    .unwrap_or(AfkState::Active),
            ))),
        });

        // Recovery: replay outbox tail. We have to do this before the live
        // channel sees anything so the dispatcher's first observation is
        // historically consistent.
        let cursor = spool.vlm_cursor_get(CURSOR_NAME).await?;
        let after = cursor.as_ref().map(|(id, _)| id.as_str());
        let to_replay = spool.outbox_after(after).await.unwrap_or_else(|e| {
            warn!(error = %e, "vlm: outbox_after on startup failed; skipping replay");
            Vec::new()
        });
        let skip_set = spool
            .outbox_vlm_described_ref_ids()
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "vlm: failed to load described ref-id set; replaying all");
                HashSet::new()
            });
        info!(
            replay_count = to_replay.len(),
            skip_set_size = skip_set.len(),
            "vlm dispatcher: starting recovery replay"
        );

        // Spawn watcher.
        let watcher_handle = spawn_watcher(
            shared.clone(),
            registry.clone(),
            envelope_rx,
            afk_state,
            cancel.clone(),
            to_replay,
            skip_set,
        );

        // Spawn user-priority intake. Uses spool for envelope lookup, then
        // builds a ClosedWindow with `Priority::User`.
        let user_handle = spawn_user_intake(shared.clone(), redescribe_rx, cancel.clone());

        // Spawn workers.
        let worker_count = cfg.worker_count.max(1);
        let http_client = build_http_client(&cfg)?;
        let mut worker_handles = Vec::with_capacity(worker_count as usize);
        for i in 0..worker_count {
            let h = spawn_worker(i, shared.clone(), http_client.clone(), cancel.clone());
            worker_handles.push(h);
        }

        let mut join_handles = Vec::with_capacity(2 + worker_handles.len());
        join_handles.push(watcher_handle);
        join_handles.push(user_handle);
        join_handles.extend(worker_handles);

        Ok(VlmHandle {
            join_handles,
            envelope_tx,
            redescribe_tx,
            inner: shared,
        })
    }
}

const VLM_SOURCE: &str = "vlm";
const VLM_KIND_DESCRIBED: &str = "window.described";
const CURSOR_NAME: &str = "dispatcher";

/// State shared across watcher / worker / user-intake tasks.
struct DispatcherShared {
    cfg: VlmConfig,
    spool: Spool,
    blobs: BlobStore,
    writer: SpoolWriter,
    queue: Arc<Mutex<PriorityQueue>>,
    notify: Arc<Notify>,
    disabled: Arc<AtomicBool>,
    /// Latest broadcast afk state, encoded as `0 = Active`, `1 = Afk`.
    current_afk: Arc<AtomicI64>,
}

fn afk_to_int(s: AfkState) -> i64 {
    match s {
        AfkState::Active => 0,
        AfkState::Afk => 1,
    }
}

fn build_http_client(cfg: &VlmConfig) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(cfg.request_timeout_ms))
        .build()
        .context("vlm: build http client")
}

// ── Watcher ───────────────────────────────────────────────────────────────

/// Internal mutable state held by the watcher task.
struct WindowState {
    events: Vec<Envelope>,
    first_ms: i64,
    last_ms: i64,
}

impl WindowState {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            first_ms: 0,
            last_ms: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    fn push(&mut self, env: Envelope) {
        let ts = env.occurred_at.timestamp_millis();
        if self.events.is_empty() {
            self.first_ms = ts;
        }
        self.last_ms = ts;
        self.events.push(env);
    }

    fn take(&mut self) -> Vec<Envelope> {
        self.first_ms = 0;
        self.last_ms = 0;
        std::mem::take(&mut self.events)
    }
}

/// Compute the `target_ms` for the current window using the density curve
/// from vlm.md "### 密度→时长曲线". Density = events / second over the
/// trailing 60s of the in-memory window; zero density returns `max_ms`.
pub fn target_ms_for_window(cfg: &VlmWindowConfig, events: &[Envelope]) -> u64 {
    if events.is_empty() {
        return cfg.max_ms;
    }
    let last_ms = events
        .iter()
        .map(|e| e.occurred_at.timestamp_millis())
        .max()
        .unwrap_or(0);
    let lookback_start = last_ms - 60_000;
    let n = events
        .iter()
        .filter(|e| e.occurred_at.timestamp_millis() >= lookback_start)
        .count() as f64;
    if n <= 0.0 {
        return cfg.max_ms;
    }
    let density = n / 60.0; // events / sec
    if density <= 0.0 {
        return cfg.max_ms;
    }
    let raw = (cfg.target_events as f64 / density) * 1000.0;
    raw.clamp(cfg.min_ms as f64, cfg.max_ms as f64) as u64
}

fn spawn_watcher(
    shared: Arc<DispatcherShared>,
    registry: Arc<RendererRegistry>,
    mut rx: mpsc::Receiver<Envelope>,
    mut afk_rx: Option<watch::Receiver<AfkState>>,
    cancel: CancellationToken,
    replay: Vec<Envelope>,
    mut skip_set: HashSet<String>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let mut state = WindowState::new();

        // Phase 1: drain replay synchronously. Filter through the skip-set;
        // no idle-gap timer here — replay is a tight loop.
        for env in replay {
            if skip_set.contains(&env.event_id.to_string()) {
                continue;
            }
            handle_event(&shared, &registry, &mut state, env, &mut skip_set);
            if let Some(reason) = close_check(&shared.cfg, &state) {
                flush_window(&shared, &mut state, Priority::Normal, reason).await;
            }
        }
        // After recovery, the skip set isn't needed anymore. Drop it so we
        // don't grow it as new vlm envelopes get emitted at runtime.
        drop(skip_set);
        debug!("vlm watcher: recovery replay drained");

        // Phase 2: tail. Periodic idle-gap tick + new event + afk flip.
        let mut idle_tick = tokio::time::interval(Duration::from_millis(1_000));
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    // Flush any in-flight window so the next start doesn't
                    // re-read everything (cursor still advances on emit).
                    if !state.is_empty() {
                        flush_window(&shared, &mut state, Priority::Normal, "shutdown").await;
                    }
                    info!("vlm watcher: shutting down");
                    return Ok(());
                }
                maybe = rx.recv() => {
                    match maybe {
                        Some(env) => {
                            handle_event(&shared, &registry, &mut state, env, &mut HashSet::new());
                            if let Some(reason) = close_check(&shared.cfg, &state) {
                                flush_window(&shared, &mut state, Priority::Normal, reason).await;
                            }
                        }
                        None => {
                            // All senders dropped. Flush and exit.
                            if !state.is_empty() {
                                flush_window(&shared, &mut state, Priority::Normal, "channel_closed").await;
                            }
                            return Ok(());
                        }
                    }
                }
                _ = afk_changed(afk_rx.as_mut()) => {
                    // Update shared atomic so workers see the latest value.
                    if let Some(rx) = afk_rx.as_ref() {
                        let s = *rx.borrow();
                        shared.current_afk.store(afk_to_int(s), Ordering::Relaxed);
                        if matches!(s, AfkState::Afk) && !state.is_empty() {
                            // Natural break — user just left.
                            flush_window(&shared, &mut state, Priority::Normal, "afk_flip").await;
                        }
                    }
                }
                _ = idle_tick.tick() => {
                    if !state.is_empty() {
                        let now = Utc::now().timestamp_millis();
                        if (now - state.last_ms) as u64 >= shared.cfg.window.idle_gap_ms {
                            flush_window(&shared, &mut state, Priority::Normal, "idle_gap").await;
                        }
                    }
                }
            }
        }
    })
}

/// `watch::Receiver::changed` future that resolves to `()` and is safe to
/// race in a `select!`. Returns a never-resolving future when the receiver
/// is `None` so the select arm is effectively disabled.
async fn afk_changed(rx: Option<&mut watch::Receiver<AfkState>>) {
    match rx {
        Some(r) => {
            // `changed()` returns Err when the sender is gone — fall through
            // to a never-resolving future in that case so we don't busy-loop.
            if r.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// Push `env` into `state` if its source has a registered renderer. Renderer
/// failures (None / panic-equivalent) are silently skipped — see vlm.md
/// "### Render 失败".
fn handle_event(
    shared: &DispatcherShared,
    registry: &RendererRegistry,
    state: &mut WindowState,
    env: Envelope,
    _skip_set: &mut HashSet<String>,
) {
    // vlm-emitted envelopes never re-enter the watcher; defensive double-check.
    if env.source == VLM_SOURCE {
        return;
    }
    let Some(render) = registry.get(&env.source) else {
        return;
    };
    // Wrap in `catch_unwind` to honour vlm.md "render panic" line. Since
    // these renderers are fn pointers without UnwindSafe guarantees, we use
    // `AssertUnwindSafe` — they don't capture state.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render(&env)));
    let render_out = match result {
        Ok(Some(r)) => Some(r),
        Ok(None) => None,
        Err(_) => {
            warn!(source = %env.source, kind = %env.kind, "vlm: render_for_vlm panicked");
            None
        }
    };
    if render_out.is_none() {
        return;
    }
    // We keep the envelope (not the rendered output) because the worker
    // re-renders at prompt-assembly time. Stashing both would double the
    // memory cost; the renderer is cheap.
    state.push(env);
    // Mention shared briefly so the borrow checker accepts the lint quietly.
    let _ = shared;
}

fn close_check(cfg: &VlmConfig, state: &WindowState) -> Option<&'static str> {
    if state.is_empty() {
        return None;
    }
    if state.events.len() as u32 >= cfg.window.hard_max_events {
        return Some("hard_max_events");
    }
    let target = target_ms_for_window(&cfg.window, &state.events);
    let span_ms = (state.last_ms - state.first_ms).max(0) as u64;
    if span_ms >= target {
        return Some("target_ms");
    }
    None
}

async fn flush_window(
    shared: &DispatcherShared,
    state: &mut WindowState,
    priority: Priority,
    reason: &str,
) {
    let events = state.take();
    if events.is_empty() {
        return;
    }
    debug!(
        reason,
        count = events.len(),
        priority = ?priority,
        "vlm watcher: closing window"
    );
    let window = ClosedWindow { events, priority };
    let mut q = shared.queue.lock().await;
    q.push(window);
    shared.notify.notify_one();
}

// ── User intake ────────────────────────────────────────────────────────────

fn spawn_user_intake(
    shared: Arc<DispatcherShared>,
    mut rx: mpsc::Receiver<UserRedescribeReq>,
    cancel: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("vlm user intake: shutting down");
                    return Ok(());
                }
                maybe = rx.recv() => {
                    let Some(req) = maybe else { return Ok(()); };
                    if let Err(e) = ingest_user_request(&shared, req).await {
                        warn!(error = %e, "vlm: user redescribe ingest failed");
                    }
                }
            }
        }
    })
}

async fn ingest_user_request(shared: &DispatcherShared, req: UserRedescribeReq) -> Result<()> {
    let events: Vec<Envelope> = match req {
        UserRedescribeReq::EventIds(ids) => {
            // No batched lookup yet; pull everything and filter. The fs-sink
            // viewer already does the same thing for envelope lookups, so
            // it's acceptable for a v1 user-triggered operation. Switch to
            // an indexed lookup if this gets hot.
            let want: HashSet<String> = ids.into_iter().collect();
            let all = shared.spool.outbox_after(None).await?;
            all.into_iter()
                .filter(|e| want.contains(&e.event_id.to_string()))
                .filter(|e| e.source != VLM_SOURCE)
                .collect()
        }
        UserRedescribeReq::Range { start_ms, end_ms } => {
            let all = shared.spool.outbox_after(None).await?;
            all.into_iter()
                .filter(|e| {
                    let ts = e.occurred_at.timestamp_millis();
                    ts >= start_ms && ts < end_ms && e.source != VLM_SOURCE
                })
                .collect()
        }
    };
    if events.is_empty() {
        return Err(anyhow!("user redescribe request matched no events"));
    }
    let window = ClosedWindow {
        events,
        priority: Priority::User,
    };
    let mut q = shared.queue.lock().await;
    q.push(window);
    shared.notify.notify_one();
    Ok(())
}

// ── Worker ─────────────────────────────────────────────────────────────────

fn spawn_worker(
    idx: u32,
    shared: Arc<DispatcherShared>,
    http: reqwest::Client,
    cancel: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        info!(worker = idx, "vlm worker starting");
        loop {
            if shared.disabled.load(Ordering::Relaxed) {
                info!(worker = idx, "vlm worker: dispatcher disabled — exiting");
                return Ok(());
            }
            // Pop or wait.
            let window = loop {
                let popped = {
                    let mut q = shared.queue.lock().await;
                    q.pop()
                };
                if let Some(w) = popped {
                    break w;
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!(worker = idx, "vlm worker: cancelled");
                        return Ok(());
                    }
                    _ = shared.notify.notified() => {}
                }
                if shared.disabled.load(Ordering::Relaxed) {
                    info!(worker = idx, "vlm worker: dispatcher disabled — exiting");
                    return Ok(());
                }
            };

            if let Err(e) = process_window(&shared, &http, window, &cancel).await {
                warn!(worker = idx, error = %e, "vlm worker: process_window failed");
            }
        }
    })
}

async fn process_window(
    shared: &DispatcherShared,
    http: &reqwest::Client,
    window: ClosedWindow,
    cancel: &CancellationToken,
) -> Result<()> {
    if window.events.is_empty() {
        return Ok(());
    }
    let start_ms = window
        .events
        .iter()
        .map(|e| e.occurred_at.timestamp_millis())
        .min()
        .unwrap_or(0);
    let end_ms = window
        .events
        .iter()
        .map(|e| e.occurred_at.timestamp_millis())
        .max()
        .unwrap_or(start_ms);

    // All-afk skip: ask the spool whether every interval covering [start, end]
    // is in `afk` state. We treat "no rows" as "user is around" so newly-bootted
    // sessions don't accidentally drop early windows.
    let afk_rows = shared
        .spool
        .afk_intervals_in_range(start_ms, end_ms.max(start_ms + 1))
        .await
        .unwrap_or_default();
    if !afk_rows.is_empty() && afk_rows.iter().all(|r| r.state == "afk") {
        info!(
            start_ms,
            end_ms, "vlm: skipping window entirely covered by afk"
        );
        // Cursor still advances; otherwise the window would re-enter at
        // restart and we'd loop on the same skip decision.
        advance_cursor(&shared.spool, &window.events).await;
        return Ok(());
    }

    // Build prompt + image blobs.
    let prompt = assemble_prompt(start_ms, end_ms, &window.events);
    let image_data_urls = collect_image_data_urls(&shared.blobs, &window.events).await;

    // Call model with retry.
    let parsed = match call_model_with_retry(shared, http, &prompt, &image_data_urls, cancel).await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "vlm: window abandoned after retries");
            return Err(e);
        }
    };

    // Emit envelope.
    let ref_ids: Vec<String> = window
        .events
        .iter()
        .map(|e| e.event_id.to_string())
        .collect();
    let payload = json!({
        "description": parsed.description,
        "model": shared.cfg.model,
        "ref_event_ids": ref_ids,
        "window_start_ms": start_ms,
        "window_end_ms": end_ms,
    });
    let b = Envelope::builder(VLM_SOURCE, VLM_KIND_DESCRIBED)
        .occurred_at(Utc::now())
        .payload_value(payload);
    shared
        .writer
        .write(b)
        .await
        .context("vlm: emit window.described")?;

    advance_cursor(&shared.spool, &window.events).await;
    Ok(())
}

async fn advance_cursor(spool: &Spool, events: &[Envelope]) {
    // Events arrive in `id ASC` order both from the live channel (insertion
    // order) and from `outbox_after` (explicit ORDER BY). Just take the
    // last one — see vlm.md "### Worker → 推进 cursor".
    let Some(last) = events.last() else { return };
    let now = Utc::now().timestamp_millis();
    if let Err(e) = spool
        .vlm_cursor_set(CURSOR_NAME, &last.event_id.to_string(), now)
        .await
    {
        warn!(error = %e, "vlm: failed to advance cursor");
    }
}

/// Prompt-assembly per vlm.md "### Prompt 拼装". One `--- HH:MM:SS [source] ---`
/// block per event in chronological order; renderer text concatenated below.
fn assemble_prompt(start_ms: i64, end_ms: i64, events: &[Envelope]) -> String {
    use std::fmt::Write as _;
    let start_dt = ts_to_hms(start_ms);
    let end_dt = ts_to_hms(end_ms);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are observing a user's computer activity from {start_dt} to {end_dt}."
    );
    let _ = writeln!(
        out,
        "Below are signals collected during this window, in chronological order."
    );
    out.push('\n');
    // We re-render here (not inside the watcher) so the prompt always
    // reflects the freshest renderer logic — the watcher only retains the
    // envelope. The renderer registry isn't directly accessible here, but
    // the per-source render_for_vlm functions are pure; we wire a fallback
    // text-only block for unregistered sources rather than carry a registry
    // pointer through worker state.
    for env in events {
        let ts = ts_to_hms(env.occurred_at.timestamp_millis());
        let _ = writeln!(out, "--- {ts}  [{}] ---", env.source);
        let rendered = crate::core::vlm::renderer_for(&env.source).and_then(|f| f(env));
        if let Some(r) = rendered {
            out.push_str(&r.text);
            if !r.text.ends_with('\n') {
                out.push('\n');
            }
            for _ in 0..r.blobs.len() {
                out.push_str("[image]\n");
            }
        } else {
            let _ = writeln!(out, "(no renderer for source `{}`)", env.source);
        }
        out.push('\n');
    }
    out.push_str("Describe in 1-2 sentences what the user is doing during this window.\n");
    out.push_str("Respond strictly as JSON: {\"description\": \"...\"}\n");
    out
}

/// Look up a renderer at prompt-assembly time. We don't carry the full
/// `RendererRegistry` into the worker because the set of compiled sources
/// is known at compile time — a static dispatch by `source` name keeps the
/// worker hot path allocation-free.
///
/// New sources adding `render_for_vlm` should also extend this match arm.
fn renderer_for(source: &str) -> Option<RendererFn> {
    match source {
        #[cfg(feature = "source-screenshot")]
        "screenshot" => Some(crate::sources::screenshot::render_for_vlm),
        #[cfg(feature = "source-active-window")]
        "active_window" => Some(crate::sources::active_window::render_for_vlm),
        #[cfg(feature = "source-quickcapture")]
        "quickcapture" => Some(crate::sources::quickcapture::render_for_vlm),
        _ => None,
    }
}

fn ts_to_hms(ms: i64) -> String {
    use chrono::TimeZone as _;
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "??:??:??".into())
}

async fn collect_image_data_urls(blobs: &BlobStore, events: &[Envelope]) -> Vec<String> {
    let mut out = Vec::new();
    for env in events {
        let Some(rendered) = renderer_for(&env.source).and_then(|f| f(env)) else {
            continue;
        };
        for blob in &rendered.blobs {
            match blobs.read(blob).await {
                Ok(bytes) => {
                    let b64 = B64.encode(&bytes);
                    out.push(format!("data:{};base64,{}", blob.mime, b64));
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        path = %blob.path.display(),
                        "vlm: failed to read blob; skipping image"
                    );
                }
            }
        }
    }
    out
}

struct ParsedResponse {
    description: String,
}

async fn call_model_with_retry(
    shared: &DispatcherShared,
    http: &reqwest::Client,
    prompt: &str,
    images: &[String],
    cancel: &CancellationToken,
) -> Result<ParsedResponse> {
    let mut attempt: u32 = 0;
    let retry = &shared.cfg.retry;
    loop {
        attempt += 1;
        if cancel.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        if shared.disabled.load(Ordering::Relaxed) {
            return Err(anyhow!("dispatcher disabled"));
        }
        let model_result = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("cancelled")),
            result = call_model_once(shared, http, prompt, images) => result,
        };
        match model_result {
            Ok(p) => return Ok(p),
            Err(e) => {
                if attempt >= retry.max_attempts.max(1) {
                    error!(
                        attempts = attempt,
                        error = %e,
                        "vlm: retry ceiling hit — disabling dispatcher for this session"
                    );
                    shared.disabled.store(true, Ordering::Relaxed);
                    // Wake every waiting worker so they observe the flag.
                    shared.notify.notify_waiters();
                    return Err(e);
                }
                let backoff = backoff_for(retry, attempt);
                warn!(
                    attempts = attempt,
                    backoff_ms = backoff.as_millis(),
                    error = %e,
                    "vlm: model call failed; retrying"
                );
                tokio::select! {
                    _ = cancel.cancelled() => return Err(anyhow!("cancelled")),
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
        }
    }
}

fn backoff_for(cfg: &VlmRetryConfig, attempt: u32) -> Duration {
    // `attempt` is 1-based; the first failure waits `initial_backoff`.
    let exp = (attempt - 1) as i32;
    let factor = cfg.backoff_factor.max(1.0) as f64;
    let base = cfg.initial_backoff_ms as f64;
    let raw = base * factor.powi(exp);
    let capped = raw.min(cfg.backoff_cap_ms as f64);
    Duration::from_millis(capped as u64)
}

async fn call_model_once(
    shared: &DispatcherShared,
    http: &reqwest::Client,
    prompt: &str,
    images: &[String],
) -> Result<ParsedResponse> {
    // Build content array: one text block + N image blocks.
    let mut content: Vec<Value> = Vec::with_capacity(1 + images.len());
    content.push(json!({ "type": "text", "text": prompt }));
    for url in images {
        content.push(json!({ "type": "image_url", "image_url": { "url": url } }));
    }
    let body = json!({
        "model": shared.cfg.model,
        "messages": [{ "role": "user", "content": content }],
        "response_format": { "type": "json_object" },
        "temperature": shared.cfg.temperature,
        "max_tokens": shared.cfg.max_tokens,
    });

    let url = format!(
        "{}/chat/completions",
        shared.cfg.endpoint.trim_end_matches('/')
    );
    let mut req = http.post(&url).json(&body);
    if !shared.cfg.api_key.is_empty() {
        req = req.bearer_auth(&shared.cfg.api_key);
    }
    let resp = req.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let text = resp.text().await.context("read vlm response body")?;
    if !status.is_success() {
        return Err(anyhow!("vlm endpoint returned {status}: {text}"));
    }
    parse_response(&text)
}

fn parse_response(body: &str) -> Result<ParsedResponse> {
    let v: Value = serde_json::from_str(body).context("vlm: response not JSON")?;
    // OpenAI-shaped: choices[0].message.content is a string that itself
    // contains JSON `{ "description": "..." }`.
    let content = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| anyhow!("vlm: response missing choices[0].message.content"))?;
    // The inner content might be a JSON object literal OR fenced markdown.
    // For v1 we accept either: try strict JSON first, then look for the
    // first `{...}` block.
    let parsed: Value = match serde_json::from_str::<Value>(content) {
        Ok(v) => v,
        Err(_) => {
            let trimmed = strip_code_fences(content);
            serde_json::from_str::<Value>(trimmed)
                .context("vlm: inner content not parseable as JSON")?
        }
    };
    let desc = parsed
        .get("description")
        .and_then(|d| d.as_str())
        .ok_or_else(|| anyhow!("vlm: response missing `description`"))?;
    Ok(ParsedResponse {
        description: desc.to_string(),
    })
}

fn strip_code_fences(s: &str) -> &str {
    let s = s.trim();
    // Best-effort: handle ```json\n...\n``` and ```\n...\n```. Anything more
    // elaborate (multiple fences, mixed JSON+prose) is treated as a model
    // error and surfaces to retry.
    if let Some(rest) = s.strip_prefix("```json") {
        return rest.trim_start_matches('\n').trim_end_matches("```").trim();
    }
    if let Some(rest) = s.strip_prefix("```") {
        return rest.trim_start_matches('\n').trim_end_matches("```").trim();
    }
    s
}

// ── tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::envelope::Envelope;
    use chrono::Utc;
    use uuid::Uuid;

    fn env_at(source: &str, kind: &str, ms: i64) -> Envelope {
        Envelope {
            event_id: Uuid::now_v7(),
            source: source.into(),
            kind: kind.into(),
            schema_version: 1,
            occurred_at: Utc.timestamp_millis_opt(ms).single().expect("ts"),
            seq: 1,
            host: "h".into(),
            session_id: "s".into(),
            payload: serde_json::Value::Null,
            blob_refs: vec![],
        }
    }
    use chrono::TimeZone as _;

    // ── target_ms density curve ─────────────────────────────────────────

    #[test]
    fn target_ms_clamps_to_max_for_low_density() {
        let cfg = VlmWindowConfig {
            min_ms: 30_000,
            max_ms: 300_000,
            target_events: 8,
            hard_max_events: 20,
            idle_gap_ms: 60_000,
        };
        // Single event in the 60s lookback → density = 1/60. Raw target =
        // 8 / (1/60) * 1000 = 480_000ms → clamps to max_ms.
        let now = Utc::now().timestamp_millis();
        let evs = vec![env_at("screenshot", "screenshot.frame", now)];
        let t = target_ms_for_window(&cfg, &evs);
        assert_eq!(t, cfg.max_ms);
    }

    #[test]
    fn target_ms_high_density_clamps_to_min() {
        let cfg = VlmWindowConfig {
            min_ms: 30_000,
            max_ms: 300_000,
            target_events: 8,
            hard_max_events: 60,
            idle_gap_ms: 60_000,
        };
        // 60 events in 60s → density 1.0 → 8 / 1 * 1000 = 8s → clamps to 30s.
        let now = Utc::now().timestamp_millis();
        let evs: Vec<_> = (0..60)
            .map(|i| env_at("screenshot", "screenshot.frame", now - 60_000 + i * 1_000))
            .collect();
        let t = target_ms_for_window(&cfg, &evs);
        assert_eq!(t, cfg.min_ms);
    }

    #[test]
    fn target_ms_mid_density_lands_between() {
        let cfg = VlmWindowConfig {
            min_ms: 30_000,
            max_ms: 300_000,
            target_events: 8,
            hard_max_events: 60,
            idle_gap_ms: 60_000,
        };
        // 6 events in 60s → density 0.1 → 8 / 0.1 * 1000 = 80_000ms.
        let now = Utc::now().timestamp_millis();
        let evs: Vec<_> = (0..6)
            .map(|i| env_at("screenshot", "screenshot.frame", now - 60_000 + i * 10_000))
            .collect();
        let t = target_ms_for_window(&cfg, &evs);
        assert_eq!(t, 80_000);
    }

    // ── PriorityQueue ───────────────────────────────────────────────────

    #[test]
    fn priority_queue_pops_user_before_normal_before_backfill() {
        let now = Utc::now().timestamp_millis();
        let mut q = PriorityQueue::default();
        q.push(ClosedWindow {
            events: vec![env_at("screenshot", "s.f", now)],
            priority: Priority::Backfill,
        });
        q.push(ClosedWindow {
            events: vec![env_at("screenshot", "s.f", now + 1)],
            priority: Priority::Normal,
        });
        q.push(ClosedWindow {
            events: vec![env_at("screenshot", "s.f", now + 2)],
            priority: Priority::User,
        });
        q.push(ClosedWindow {
            events: vec![env_at("screenshot", "s.f", now + 3)],
            priority: Priority::Normal,
        });

        assert_eq!(q.pop().unwrap().priority, Priority::User);
        // Normal: FIFO within the level
        let n1 = q.pop().unwrap();
        assert_eq!(n1.priority, Priority::Normal);
        assert_eq!(n1.events[0].occurred_at.timestamp_millis(), now + 1);
        let n2 = q.pop().unwrap();
        assert_eq!(n2.priority, Priority::Normal);
        assert_eq!(n2.events[0].occurred_at.timestamp_millis(), now + 3);
        assert_eq!(q.pop().unwrap().priority, Priority::Backfill);
        assert!(q.pop().is_none());
    }

    // ── Close triggers ──────────────────────────────────────────────────

    #[test]
    fn close_check_fires_on_hard_max_events() {
        let cfg = VlmConfig::default();
        let now = Utc::now().timestamp_millis();
        let mut state = WindowState::new();
        for i in 0..cfg.window.hard_max_events {
            state.push(env_at("screenshot", "screenshot.frame", now + i as i64));
        }
        assert_eq!(close_check(&cfg, &state), Some("hard_max_events"));
    }

    #[test]
    fn close_check_fires_on_target_ms_timeout() {
        let cfg = VlmConfig {
            window: VlmWindowConfig {
                min_ms: 100,
                max_ms: 10_000,
                target_events: 1,
                hard_max_events: 1_000,
                idle_gap_ms: 60_000,
            },
            ..VlmConfig::default()
        };
        // Two events 60s apart → density 2/60 ≈ 0.033 → 1/0.033 * 1000 ≈ 30_000ms,
        // clamped to max_ms 10_000. Span 60_000 > 10_000 → close.
        let now = Utc::now().timestamp_millis();
        let mut state = WindowState::new();
        state.push(env_at("screenshot", "screenshot.frame", now));
        state.push(env_at("screenshot", "screenshot.frame", now + 60_000));
        assert_eq!(close_check(&cfg, &state), Some("target_ms"));
    }

    #[test]
    fn close_check_empty_returns_none() {
        let cfg = VlmConfig::default();
        let state = WindowState::new();
        assert_eq!(close_check(&cfg, &state), None);
    }

    // ── backoff curve ───────────────────────────────────────────────────

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        let cfg = VlmRetryConfig {
            max_attempts: 10,
            initial_backoff_ms: 1_000,
            backoff_factor: 2.0,
            backoff_cap_ms: 8_000,
        };
        assert_eq!(backoff_for(&cfg, 1), Duration::from_millis(1_000));
        assert_eq!(backoff_for(&cfg, 2), Duration::from_millis(2_000));
        assert_eq!(backoff_for(&cfg, 3), Duration::from_millis(4_000));
        // 4 would be 8s — equals cap
        assert_eq!(backoff_for(&cfg, 4), Duration::from_millis(8_000));
        // 5 would be 16s — caps
        assert_eq!(backoff_for(&cfg, 5), Duration::from_millis(8_000));
    }

    // ── parse_response ──────────────────────────────────────────────────

    #[test]
    fn parse_response_handles_json_object() {
        let body = json!({
            "choices": [{
                "message": { "content": "{\"description\": \"hi\"}" }
            }]
        })
        .to_string();
        let p = parse_response(&body).unwrap();
        assert_eq!(p.description, "hi");
    }

    #[test]
    fn parse_response_handles_fenced_json() {
        let body = json!({
            "choices": [{
                "message": { "content": "```json\n{\"description\": \"x\"}\n```" }
            }]
        })
        .to_string();
        let p = parse_response(&body).unwrap();
        assert_eq!(p.description, "x");
    }

    #[test]
    fn parse_response_fails_on_missing_description() {
        let body = json!({
            "choices": [{
                "message": { "content": "{\"other\":1}" }
            }]
        })
        .to_string();
        assert!(parse_response(&body).is_err());
    }

    // ── all-afk skip ────────────────────────────────────────────────────
    //
    // process_window's afk skip path queries the spool for intervals
    // covering the window. Drive it directly with a spool seeded with one
    // `afk` row spanning the whole window.

    #[tokio::test]
    async fn all_afk_window_is_skipped_and_advances_cursor() {
        use crate::core::spool::Spool;

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        // Seed an afk row covering [100, 200).
        spool.afk_open_interval("h", "s", "afk", 100).await.unwrap();
        spool.afk_heartbeat("h", "s", 100, 200).await.unwrap();

        let blobs = crate::core::blob::BlobStore::open(dir.path().join("blobs"))
            .await
            .unwrap();
        let sink_ids: Arc<Vec<String>> = Arc::new(vec![]);
        let writer = SpoolWriter::new(
            spool.clone(),
            SourceIdentity {
                source: "vlm".into(),
                host: "h".into(),
                session_id: "s".into(),
            },
            0,
            sink_ids,
        );
        let shared = DispatcherShared {
            cfg: VlmConfig::default(),
            spool: spool.clone(),
            blobs,
            writer,
            queue: Arc::new(Mutex::new(PriorityQueue::default())),
            notify: Arc::new(Notify::new()),
            disabled: Arc::new(AtomicBool::new(false)),
            current_afk: Arc::new(AtomicI64::new(1)),
        };

        let evs = vec![
            env_at("screenshot", "screenshot.frame", 120),
            env_at("screenshot", "screenshot.frame", 150),
        ];
        let want_last = evs.last().unwrap().event_id.to_string();
        let window = ClosedWindow {
            events: evs,
            priority: Priority::Normal,
        };
        // No HTTP client is touched because the afk skip happens before any
        // model call.
        let http = reqwest::Client::new();
        process_window(&shared, &http, window, &CancellationToken::new())
            .await
            .unwrap();

        let cur = spool.vlm_cursor_get(CURSOR_NAME).await.unwrap().unwrap();
        assert_eq!(cur.0, want_last);
    }

    // ── full HTTP roundtrip ─────────────────────────────────────────────

    #[tokio::test]
    async fn worker_emits_envelope_against_mock_endpoint() {
        use axum::{Json, Router, routing::post};
        use std::net::SocketAddr;

        // Mock /v1/chat/completions: always returns a fixed description.
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|Json(_body): Json<Value>| async move {
                Json(json!({
                    "choices": [{
                        "message": { "content": "{\"description\":\"focused on tests\"}" }
                    }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let blobs = crate::core::blob::BlobStore::open(dir.path().join("blobs"))
            .await
            .unwrap();
        let sink_ids: Arc<Vec<String>> = Arc::new(vec![]);

        let mut cfg = VlmConfig::default();
        cfg.endpoint = format!("http://{addr}/v1");
        cfg.api_key = String::new();
        cfg.request_timeout_ms = 5_000;

        let writer = SpoolWriter::new(
            spool.clone(),
            SourceIdentity {
                source: "vlm".into(),
                host: "h".into(),
                session_id: "s".into(),
            },
            0,
            sink_ids,
        );
        let shared = DispatcherShared {
            cfg,
            spool: spool.clone(),
            blobs,
            writer,
            queue: Arc::new(Mutex::new(PriorityQueue::default())),
            notify: Arc::new(Notify::new()),
            disabled: Arc::new(AtomicBool::new(false)),
            current_afk: Arc::new(AtomicI64::new(0)),
        };

        // Build a window with one screenshot envelope (no blob, so collect_image_data_urls
        // returns empty — that's fine, the prompt-only branch still calls the endpoint).
        let evs = vec![env_at("screenshot", "screenshot.frame", 1_000)];
        let want_first = evs.first().unwrap().event_id.to_string();
        let window = ClosedWindow {
            events: evs,
            priority: Priority::Normal,
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(5_000))
            .build()
            .unwrap();
        process_window(&shared, &http, window, &CancellationToken::new())
            .await
            .unwrap();

        // Pull the emitted envelope from the spool and check fields.
        let all = spool.outbox_after(None).await.unwrap();
        let described = all
            .iter()
            .find(|e| e.source == "vlm" && e.kind == "window.described")
            .expect("emitted envelope");
        assert_eq!(
            described
                .payload
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap(),
            "focused on tests"
        );
        let refs = described
            .payload
            .get("ref_event_ids")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].as_str().unwrap(), want_first);

        server_handle.abort();
    }

    // ── retry ceiling disables dispatcher ───────────────────────────────

    #[tokio::test]
    async fn retry_ceiling_disables_dispatcher() {
        // Bind a TCP port that always 500s.
        use axum::{Router, http::StatusCode, routing::post};
        use std::net::SocketAddr;
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "nope".to_string()) }),
        );
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let blobs = crate::core::blob::BlobStore::open(dir.path().join("blobs"))
            .await
            .unwrap();
        let sink_ids: Arc<Vec<String>> = Arc::new(vec![]);

        // 3 attempts, 1ms initial backoff → finishes quickly.
        let cfg = VlmConfig {
            endpoint: format!("http://{addr}/v1"),
            api_key: String::new(),
            request_timeout_ms: 1_000,
            retry: VlmRetryConfig {
                max_attempts: 3,
                initial_backoff_ms: 1,
                backoff_factor: 1.0,
                backoff_cap_ms: 1,
            },
            ..VlmConfig::default()
        };
        let writer = SpoolWriter::new(
            spool.clone(),
            SourceIdentity {
                source: "vlm".into(),
                host: "h".into(),
                session_id: "s".into(),
            },
            0,
            sink_ids,
        );
        let shared = DispatcherShared {
            cfg,
            spool,
            blobs,
            writer,
            queue: Arc::new(Mutex::new(PriorityQueue::default())),
            notify: Arc::new(Notify::new()),
            disabled: Arc::new(AtomicBool::new(false)),
            current_afk: Arc::new(AtomicI64::new(0)),
        };

        let evs = vec![env_at("screenshot", "screenshot.frame", 1_000)];
        let window = ClosedWindow {
            events: evs,
            priority: Priority::Normal,
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();
        let _ = process_window(&shared, &http, window, &CancellationToken::new()).await;
        assert!(shared.disabled.load(Ordering::Relaxed));

        server_handle.abort();
    }

    #[tokio::test]
    async fn cancellation_aborts_in_flight_model_call_without_disabling_dispatcher() {
        use axum::{Router, routing::post};
        use std::net::SocketAddr;
        use tokio::time::Instant;

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "late"
            }),
        );
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let blobs = crate::core::blob::BlobStore::open(dir.path().join("blobs"))
            .await
            .unwrap();
        let sink_ids: Arc<Vec<String>> = Arc::new(vec![]);

        let cfg = VlmConfig {
            endpoint: format!("http://{addr}/v1"),
            api_key: String::new(),
            request_timeout_ms: 10_000,
            retry: VlmRetryConfig {
                max_attempts: 3,
                initial_backoff_ms: 10_000,
                backoff_factor: 1.0,
                backoff_cap_ms: 10_000,
            },
            ..VlmConfig::default()
        };
        let writer = SpoolWriter::new(
            spool.clone(),
            SourceIdentity {
                source: "vlm".into(),
                host: "h".into(),
                session_id: "s".into(),
            },
            0,
            sink_ids,
        );
        let shared = DispatcherShared {
            cfg,
            spool,
            blobs,
            writer,
            queue: Arc::new(Mutex::new(PriorityQueue::default())),
            notify: Arc::new(Notify::new()),
            disabled: Arc::new(AtomicBool::new(false)),
            current_afk: Arc::new(AtomicI64::new(0)),
        };

        let cancel = CancellationToken::new();
        let cancel_task = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel.cancel();
            })
        };

        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(10_000))
            .build()
            .unwrap();
        let started = Instant::now();
        let result = call_model_with_retry(&shared, &http, "prompt", &[], &cancel).await;

        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!shared.disabled.load(Ordering::Relaxed));

        cancel_task.await.unwrap();
        server_handle.abort();
    }

    // ── recovery skip-set semantics ─────────────────────────────────────

    #[tokio::test]
    async fn recovery_skip_set_excludes_already_described_events() {
        use crate::core::spool::Spool;

        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();

        // Two source events.
        let a = env_at("screenshot", "screenshot.frame", 100);
        let b = env_at("screenshot", "screenshot.frame", 200);
        spool.append(&a, &[]).await.unwrap();
        spool.append(&b, &[]).await.unwrap();

        // A vlm.window.described envelope that references `a` only.
        let described = Envelope {
            event_id: Uuid::now_v7(),
            source: "vlm".into(),
            kind: "window.described".into(),
            schema_version: 1,
            occurred_at: Utc::now(),
            seq: 1,
            host: "h".into(),
            session_id: "s".into(),
            payload: json!({ "ref_event_ids": [a.event_id.to_string()] }),
            blob_refs: vec![],
        };
        spool.append(&described, &[]).await.unwrap();

        let s = spool.outbox_vlm_described_ref_ids().await.unwrap();
        assert!(s.contains(&a.event_id.to_string()));
        assert!(!s.contains(&b.event_id.to_string()));
    }
}
