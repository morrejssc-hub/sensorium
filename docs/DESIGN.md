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
| Screen / window / browser capture    | Embedding, STT                   |
| Frame dedup (dhash)                  | Vector search, SQL aggregation   |
| OCR (future, optional)               | Labeling, long-range summaries   |
| Privacy filter                       | Few-shot store                   |
| Spool, retry                         |                                  |
| **Segmenter (粗处理)**               |                                  |
| **VLM 描述（本地推理 only）**        |                                  |

VLM 从"上云"挪到"留本地"是硬约束：截图隐私不出本机。本地模型现以
Qwen3-VL 系（llama.cpp / vllm / ollama 都吃 OpenAI-compatible 协议）为
目标，详见 [`vlm.md`](vlm.md)。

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

## 粗处理层 (Segmenter + VLM)

采集 / 粗处理 / 描述 一段大局图：

```
sensoriumd
├── Source(s)  ──Envelope──┐         (feature-gated；emit 离散事件)
│                          │
├── framework 子系统:      │
│   ┌─ afk monitor ────────┼──▶ 写 afk_interval (状态区间)
│   │   (poll idle_ms / debounce / heartbeat)
│   │       │
│   │       └── 状态广播 channel
│   │                  │
│   └─ VLM dispatcher ─┼──┐
│       (tail event 流, 调各 source 的 render_for_vlm)
│       (afk 状态广播 → 短路 / 窗口决策)
│       (跨 source 窗口 → 本地 VLM)
│       emit vlm.window.described ──┐
│                                    │
└── outbox writer ◀──────────────────┘
              │
              ▼
        spool.sqlite
        ├── outbox          (所有 envelope：原始 + VLM 输出 + user 编辑)
        ├── afk_interval    (timeseries 表，afk monitor 写)
        └── vlm_cursor      (dispatcher 位点)
              │
              ▼
        [Segmenter (process.sqlite)]
              读 outbox + afk_interval + vlm.window.described
              ─→ segment 表（含 ai_description / user_description）
                                      │
                ┌─────────────────────┴─────────┐
                ▼                               ▼
        sensorium-segment CLI            viewer (timeline)
                ▲                               ▲
                │ 编辑统一路径：旧行 suspended + 新行 origin='user',
                │ 同事务回流一条 source='user' envelope 到 outbox
```

详细规则（source 责任 / VLM 接口 / afk 编码）见 [`sources.md`](sources.md)
和 [`vlm.md`](vlm.md)。本文只声明架构层面的不变量：

- **三类东西，分开建模**：
  - *Source* —— 离散事件生产者，emit envelope
  - *framework 子系统* —— 连续 / ambient 信号或跨 source 工作的常驻服
    务（v1 有两个：afk monitor、VLM dispatcher）
  - *Sink* —— 把 envelope 送往外部
- **Source 完全无感**：source 不知道 segmenter / VLM / sink / afk 存在；
  只 emit envelope + 被动暴露 `render_for_vlm`。
- **VLM dispatcher / afk monitor 都是 sensoriumd 进程内组件，不是独立进
  程**。spool outbox 仍是 single-writer（envelope 都走 sensoriumd 的写入
  口）。
- **VLM 跨 source 批量、被动消费**：窗口边界由 dispatcher 自己用密度
  曲线决定，**独立于段** —— 用户改段不会让 VLM 重跑。
- **Segmenter 跟 VLM 解耦**：segmenter 按"VLM 窗口与段时间相交"做
  description aggregate；窗口与段不对齐是预期行为，不是要修的 bug。
- **采集侧只产 raw 信号 + 噪声过滤**：dwell-time debounce、dhash、状态
  去抖之类的属于 source 内部的"reshape raw"，没有分段语义。分段语义全
  部在 `src/process/rules.rs`，可整体替换。
- **`meta.session.start/end`** envelopes 走 spool；sentinel 文件
  (`<spool dir>/last_session.json`) 驱动 `crash_inferred` 补写。
- **Editable**：每次编辑（split / merge / move-boundary / relabel /
  suspend）= 旧行 `status='suspended'` + 新行 `origin='user', replaces=[...]`，
  一个事务里完成；引用了 suspended 段的 report 同事务置 `stale=1`。**用
  户编辑也以 envelope 形式回流 outbox**（`source = "user"`），跟机器观
  测同通道；天然形成反馈样本（机器描述 vs 用户改写差异）。
- **存储边界**：
  - `spool.sqlite` —— in-flight 事件 + 连续信号（afk_interval）+ VLM
    dispatcher 位点（vlm_cursor）。同一份 envelope 来源。
  - `process.sqlite` —— 派生状态（segment / report / ingest_cursor）。
    生命周期跟 spool 不同，分库。
  - 不混库的原则：**事件源 vs 派生状态**分开；timeseries 跟 outbox 在
    同库是因为都属于"采集到的事实"。

### Schema (process.sqlite)

```sql
segment(id, start_ts, end_ts, origin, replaces_json, hint, status,
        ai_description, user_description, created_at)
report(id, created_at, range_start, range_end, segment_ids_json, body_md, stale)
ingest_cursor(id, last_event_id, last_occurred_at)   -- single row, id=1
```

- `ai_description`：由 segmenter 聚合相交的 `vlm.window.described` envelope
  得到，机器生成
- `user_description`：用户在 viewer 上手动写 / 改的描述，独立于 AI 那一份
  共存（不覆盖）—— 形成可对比的反馈对

Open-ended segments (`end_ts IS NULL`) are allowed — represent "still in
progress" at the time of the last segmenter run.

### CLI front-end

`sensorium-segment` (built with the `process` feature, on by default) is
the first consumer of this layer:

```
sensorium-segment run                 # rebuild auto segments from fs-sink
sensorium-segment list [--from --to] [--include-suspended]
sensorium-segment split <id> <ts>     # ts: RFC3339 or unix sec/ms
sensorium-segment merge <id...>
sensorium-segment move  <a> <b> <ts>
sensorium-segment relabel <id> <hint>
sensorium-segment suspend <id>
sensorium-segment report list|show <id>|stale
```

Report *generation* 在 v1 优先级**降级**：如果分段和段级描述
（`ai_description` / `user_description`）做得好，报告本质上是模板渲染，
不必再造一个 agent loop。报告生成器具体形态等分段反馈通路跑稳后再定。

### v0 limitations (knowingly accepted)

- **Full rebuild every `run`**: cheaper than thinking about correctness
  edge cases. Will revisit when N hurts.
- **`exe_for_pid` on macOS returns `None`**: blocks the `exclude_exes`
  config on macOS; Windows / Linux both work. Tracked for a follow-up.

## Explicitly out of scope (v1)

- OCR 的"作为 source 的可选预处理"是公共库（`core::ocr`），不是 pipeline
  stage；v1 留空壳，按需接 tesseract / paddle。
- STT / mic.
- Browser / editor 插件 source — 跟现有 source 完全平行的新 feature，时
  机到了再加，不影响数据模型。
- Local query API beyond the read-only fs-sink viewer.
- The backend itself (separate repo).
- Cross-machine blob strategies beyond S3.
- **顶层 Describer 概念已取消**（机械式描述工作内含在 source 内部 + 跨
  source 部分由 VLM dispatcher 接手）。
- **Reporter / 报告生成 agent** —— 推后；分段反馈做扎实后再做，多半也
  不是 agent loop 形态，而是模板渲染。

---

## Reference paths in old repo

Worth reading before porting:

- `~/aw-watcher-screenshot/crates/aw-watcher-screenshot/src/worker_impl/capture.rs` — xcap + hot-plug
- `…/worker_impl/filter.rs` — dhash + thresholds
- `…/worker_impl/cache.rs` — WebP encoding + path bucketing
- `…/worker_impl/s3.rs` — rust-s3 usage
- `…/worker.rs` — Producer/Processor/Consumer traits (still usable as execution scaffold)

Skip entirely: `awserver.rs`, `passthrough.rs`, `event.rs` (rewrite), `aw-client-lite/`.
