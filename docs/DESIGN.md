# sensorium — design notes

Local-first multi-source life-signal collector. Today it ships three sources — per-monitor screenshots, an `active_window` focus tracker, and a `quickcapture` HTTP endpoint driven by the desktop shell's global hotkey — plus a `Source` trait for adding more (browser, mic, manual-prompt) later. Writes everything to a persistent local spool, then asynchronously fans out to configured sinks (backend DB, S3, …).

中文一句话：本地多源信号采集器，事件先落本地 spool，再异步推到后端 DB / S3 等同级 sink。

---

## Origin

Previous iteration lives at `~/aw-watcher-screenshot` (an ActivityWatch screenshot watcher). We're starting fresh — not renaming in place — because the AW lineage leaks into:

- naming (`aw-watcher-screenshot`, `aw-client-lite`, `AwEvent`, `bucket_id`, `pulse_time`)
- deps (`aw-models`, `aw-client-lite`)
- protocol (AW *heartbeat*, not *ingest*; the `last_data` continuation logic in `awserver.rs` is heartbeat-specific)

New scope: multi-source, backend-agnostic, S3 is a peer sink (not the only remote).

---

## Architecture

### Local / Backend boundary

This crate is **Local only**. The "backend" (embedding, segmentation, VLM labeling, summaries, vector / SQL query) lives in a separate repo. Allocation rule:

- **Local**: needs OS access, must work offline, or is latency-critical (UI < 50ms).
- **Backend**: stateful at scale, heavy models, aggregates across time / sources.

| Stays local                          | Goes to backend                  |
| ------------------------------------ | -------------------------------- |
| Screen / window / browser capture    | Embedding, VLM, STT              |
| Frame dedup (dhash)                  | Segment boundary detection       |
| OCR (future, optional)               | Labeling, summaries              |
| Privacy filter                       | Vector search, SQL aggregation   |
| Spool, retry                         | Few-shot store                   |

### Two channels (this crate only owns Ingest)

```
[Source] ──Envelope──▶ [Spool (SQLite WAL)] ──▶ [Uploader] ──▶ Sinks
                                                              ├── backend (HTTP)
                                                              ├── s3
                                                              └── …
```

- **Ingest** (we write): async, persistent. Backend down ⇒ spool grows, nothing lost.
- **Query** (we may serve later): synchronous, low-latency. Out of scope for v1.

Hard rule: **Sources never wait on a remote.** A source writes to the spool synchronously (cheap local SQLite insert) and returns. The Uploader is a fully independent worker.

---

## Core abstractions

### Envelope (unified event)

```rust
pub struct Envelope {
    pub event_id: Uuid,           // v7; idempotency key for sinks
    pub source: String,           // "screenshot" | "window" | ...
    pub kind: String,             // "screenshot.frame", "window.focus", ...
    pub schema_version: u16,
    pub occurred_at: DateTime<Utc>,
    pub seq: u64,                 // monotonic per source, survives restart
    pub host: String,
    pub session_id: String,       // uuid per process start
    pub payload: serde_json::Value,
    pub blob_refs: Vec<BlobRef>,
}

pub struct BlobRef {
    pub path: PathBuf,            // relative to spool blob_root
    pub sha256: [u8; 32],
    pub size: u64,
    pub mime: &'static str,       // "image/webp"
}
```

Envelopes are small JSON. Large bytes (WebP) live on disk and are referenced by path + content hash. This keeps spool rows compact and lets sinks decide independently whether to upload blobs.

### Source trait (horizontal extension #1)

```rust
#[async_trait]
pub trait Source: Send + 'static {
    fn id(&self) -> &str;
    fn run(self, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<()>;
}
```

A Source owns its own preprocessing (capture, dhash, WebP, OCR, privacy filter — all source-internal) and writes finished Envelopes into the spool. Nothing source-specific leaks above this line.

For the screenshot source specifically, the rule "monitor pixels only, no per-window pixmaps" is load-bearing and easy to drift on — see [`capture-signal.md`](capture-signal.md) for the rationale and the explicit anti-goals. (Focus metadata used to ride inside `screenshot.frame` envelopes; it now lives in the separate `active_window` source.)

### Sink trait (horizontal extension #2)

```rust
#[async_trait]
pub trait Sink: Send + Sync + 'static {
    fn id(&self) -> &str;
    async fn deliver(&self, batch: &[Envelope], blobs: &BlobStore) -> Result<()>;
    // Must be idempotent on event_id. Sink decides whether it cares about blobs.
}
```

Initial sinks (peer-level, independently configured):

- **BackendSink** — POST envelopes to backend `/ingest`. Blob bytes either uploaded via a separate route, or referenced by path if backend is on the same machine.
- **S3Sink** — PUT blobs to S3-compatible storage. Default mode `blob_only` (just WebP bytes). Optional `full` (also archives envelope JSON). Default `blob_only` to avoid double source-of-truth.

A single Uploader fans out batches to all enabled sinks. **Delivery state is tracked per (event_id, sink_id)** so retries are independent — backend down doesn't block S3, and vice versa.

### Spool (persistent local queue)

SQLite with WAL.

```sql
CREATE TABLE outbox (
    id          INTEGER PRIMARY KEY,
    event_id    TEXT UNIQUE NOT NULL,
    envelope    BLOB NOT NULL,            -- JSON
    created_at  INTEGER NOT NULL
);

CREATE TABLE delivery (
    event_id     TEXT NOT NULL,
    sink_id      TEXT NOT NULL,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    delivered_at INTEGER,
    PRIMARY KEY (event_id, sink_id)
);

CREATE INDEX idx_delivery_pending ON delivery(sink_id, delivered_at)
    WHERE delivered_at IS NULL;
```

Blobs are NOT stored in SQLite — only referenced by relative path under `blob_root/`. A GC job purges blobs whose envelope has been delivered to **every** enabled sink (or after a TTL).

---

## Repo layout (actual)

Single crate, **Cargo features** isolate sources/sinks (lighter than a workspace, same horizontal extensibility):

```
~/sensorium/
├── Cargo.toml                              # features: source-screenshot, source-active-window,
│                                           #           source-quickcapture, viewer,
│                                           #           sink-s3, sink-backend (sink-fs always on)
├── src/
│   ├── lib.rs
│   ├── config.rs
│   ├── core/                               # Envelope, BlobRef, Source/Sink, Spool, BlobStore, Uploader
│   ├── sources/
│   │   ├── screenshot/                     # cfg(feature = "source-screenshot")
│   │   ├── active_window/                  # cfg(feature = "source-active-window")
│   │   └── quickcapture.rs                 # cfg(feature = "source-quickcapture")
│   ├── sinks/
│   │   ├── fs.rs                           # always on
│   │   ├── s3.rs                           # cfg(feature = "sink-s3")
│   │   └── backend.rs                      # cfg(feature = "sink-backend")
│   ├── viewer/                             # axum SPA + embedded JSX (cfg(feature = "viewer"))
│   └── bin/
│       ├── sensoriumd.rs
│       └── sensorium-view.rs
├── tauri-viewer/                           # desktop shell + quickcapture popup
├── config.toml.example
└── docs/
    ├── DESIGN.md                           # this file
    ├── capture-signal.md                   # screenshot source: what we capture and why
    └── paradigm-notes.md
```

Adding a new source = new module under `src/sources/` + a `source-<name>` feature, core untouched.

---

## Config sketch

```toml
[envelope]
host = "auto"            # gethostname() if "auto"
session_id = "auto"      # uuid per process if "auto"

[spool]
db_path = "~/.local/share/sensorium/spool.sqlite"
blob_root = "~/.local/share/sensorium/blobs"
max_size_mb = 2048
purge_after_delivered_hours = 24

[uploader]
batch = 32
flush_ms = 500
max_retries = 10
# backoff: exponential, capped

[sources.screenshot]
enabled = true
interval_secs = 2
timeout_secs = null
force_interval_secs = 60
dhash_threshold = 10
webp_quality = 75

[sources.active_window]
enabled = true
poll_ms = 500           # emits only when focus identity changes (id/pid/app/monitor)

[sources.quickcapture]
enabled = true
bind = "127.0.0.1:7733" # POST /capture with {shot?, note?, image?}
webp_quality = 90

[sinks.backend]
enabled = false
url = "http://localhost:8080/ingest"

[sinks.s3]
enabled = false
endpoint = ""
bucket = ""
access_key = ""
secret_key = ""
region = "auto"
key_prefix = "blobs/"
mode = "blob_only"       # blob_only | full
```

---

## Port plan from `~/aw-watcher-screenshot`

### Keep (rename / restructure)

| From                                                            | To                                       |
| --------------------------------------------------------------- | ---------------------------------------- |
| `worker_impl/capture.rs` (xcap + hot-plug)                      | `sensorium-source-screenshot`            |
| `worker_impl/filter.rs` (dhash + force_interval + threshold)    | `sensorium-source-screenshot` (internal) |
| `worker_impl/cache.rs` (WebP encode + `%Y/%m/%d/%H` bucketing)  | `sensorium-source-screenshot` (internal) |
| `worker_impl/s3.rs` (rust-s3 upload skeleton)                   | `sensorium-sink-s3`                      |
| `worker.rs` Producer/Processor/Consumer traits                  | `sensorium-core` (rename if better fits) |
| `CancellationToken` shutdown model from `main.rs`               | `sensoriumd`                             |

### Drop entirely

- `crates/aw-client-lite/`
- `worker_impl/awserver.rs`, `AwServerProcessor`, `AwEvent`
- `aw-models` dependency
- `bucket_id`, `pulse_time`, `hostname`, heartbeat continuation logic
- `UploadImageInfo.uploaded` field (replaced by per-sink `delivery` rows)
- `worker_impl/passthrough.rs` (no longer needed — uploader handles "no sinks enabled" naturally)

### Rewrite

- `CaptureEvent`, `ImageEvent` → demoted to screenshot-internal payload, wrapped in `Envelope`.
- License: previous repo was inconsistent (`Cargo.toml` MPL-2.0, README MIT). Pick once, apply everywhere.

---

## Incremental implementation order

Each step should compile and run.

1. **Workspace skeleton** — convert single crate to workspace; create empty `sensorium-core`, `sensorium-source-screenshot`, `sensorium-sink-backend`, `sensorium-sink-s3`, `sensoriumd`.
2. **Core types** — `Envelope`, `BlobRef`, `Source`, `Sink` traits in `sensorium-core`. No I/O.
3. **Spool** — SQLite outbox + delivery, `append` / `pending(sink_id, limit)` / `mark_delivered` / `record_failure`. Unit-tested in isolation.
4. **Screenshot source** — port capture/dhash/webp; emits Envelope into spool.
5. **Filesystem sink (test sink)** — writes envelopes + blobs to a directory. Proves fan-out + retry without external deps.
6. **S3 sink** — port `rust-s3` code.
7. **Backend sink** — HTTP POST + batching. Backend protocol can be stubbed.
8. **`sensoriumd` binary** — wire config → sources + sinks + spool + uploader + cancellation.

---

## Decisions (resolved during step 1)

- [x] Name: `sensorium`.
- [x] Layout: single crate + Cargo features (see above).
- [x] License: dual `MIT OR Apache-2.0`; both `LICENSE-MIT` and `LICENSE-APACHE` in the repo.
- [x] Spool DB driver: `rusqlite` behind `spawn_blocking`, guarded by a `tokio::Mutex` on a single connection. Fast enough for our write rate.
- [x] `seq` recovery on restart: `SELECT MAX(seq) FROM outbox WHERE source = ?` at startup.
- [x] `session_id`: per-process UUID v4.
- [x] Blob path: **content-addressed**, `<sha256[0..2]>/<sha256>.<ext>`. Free dedup; sinks use the same relative key. Time-bucket scanability deferred (sidecar index if needed).

## Known follow-ups

- Blob GC is currently outbox-only — `BlobStore` files are not swept. With content-addressed storage a blob can be referenced by multiple events, so a refcount table (or a reverse-index scan + TTL) is needed before deleting blobs. Tracked as a future task.
- `sink-s3` and `sink-backend` use rustls (no system openssl); `source-screenshot` still pulls `xcap` which needs `wayland-client`/`xkbcommon`/`libxcb` `-devel` on Linux. Windows/macOS don't need extra system deps.
- Backend `/ingest` protocol is a stub — `{ envelopes: [...], blobs?: [{sha256, mime, data: base64}] }`. To be finalized when the backend lands.

---

## Explicitly out of scope (v1)

- OCR (leave a `PrivacyFilter` / preprocessor hook in the screenshot source for later).
- STT / mic.
- Browser / prompt sources — interface supports them; impls come later. (Active-window focus and hotkey-driven quickcapture are now in-tree.)
- Local query API beyond the read-only fs-sink viewer.
- The backend itself (separate repo).
- Cross-machine blob strategies beyond S3.

---

## Reference paths in old repo

Worth reading before porting:

- `~/aw-watcher-screenshot/crates/aw-watcher-screenshot/src/worker_impl/capture.rs` — xcap + hot-plug
- `…/worker_impl/filter.rs` — dhash + thresholds
- `…/worker_impl/cache.rs` — WebP encoding + path bucketing
- `…/worker_impl/s3.rs` — rust-s3 usage
- `…/worker.rs` — Producer/Processor/Consumer traits (still usable as execution scaffold)

Skip entirely: `awserver.rs`, `passthrough.rs`, `event.rs` (rewrite), `aw-client-lite/`.
