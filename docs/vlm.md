# vlm — 视觉语言模型子系统

> 范围：sensoriumd 内**跨 source** 的 VLM 调度组件。负责攒窗口、调本地
> VLM API、把描述结果以 envelope 形式写回 outbox。
>
> 不在范围：source 侧的事件采集 / 渲染函数（在 [sources.md](sources.md)
> 里）；sink 怎么处理 vlm envelope（在 sink 配置里）；模型选型 / 部署本
> 身（README 提一下，本文不展开）。
>
> 前置阅读：[sources.md](sources.md) 里 "VLM —— source 侧契约" 一节。

## 设计前提（先重申）

- **本地 VLM only**。截图隐私不出本机，云 API 即使便宜也不上。
- **跨 source 批量**才有效率和准确率。单图单调用是反模式。
- **窗口边界跟段无关**。这条是为了"用户改段不浪费 VLM"。
- **Dispatcher 是 sensoriumd 进程内的一个组件**，不是独立进程。spool
  outbox 仍是 single-writer（dispatcher 通过 sensoriumd 的写入口 emit），
  不破现有不变量。
- **Source 完全无感**。Source 只 emit 自己的 envelope + 暴露一个纯函数
  `render_for_vlm`，不知道 dispatcher 存在。

## 大局

```
sensoriumd
├─ Source(s) ─── emit() ──┐
│                         │
│                         ▼
│                  [emit fanout]
│                         │
│                         ▼
│                  ┌──────────────┐
│                  │   Watcher    │  call sources' render_for_vlm
│                  │   (1 task)   │  attribute to in-mem window
│                  └──────┬───────┘  decide when to close
│                         │
│                         ▼ closed window
│                  ┌──────────────┐
│                  │  优先级队列  │  User > Normal > Backfill
│                  └──────┬───────┘
│                         │
│                         ▼
│                  ┌──────────────┐
│                  │  Worker(s)   │  build prompt → POST /v1/chat/completions
│                  │  (N tasks)   │  parse JSON → emit "vlm.window.described"
│                  └──────┬───────┘
│                         │
└─ Outbox writer ◄────────┘  envelope 走原写入口

外存:
- outbox (envelopes，包含 vlm.window.described 结果)
- vlm_cursor (一张小表，记 watcher 消费到哪)
```

不持久化的：内存里的"半成窗口"。崩了重启就靠 cursor + 重放重建。

## Source 侧暴露的接口（指回 sources.md）

每个想被 VLM 看到的 source 在自己的 crate 里 export 一个纯函数：

```rust
pub fn render_for_vlm(env: &Envelope) -> Option<VlmRender>;

pub struct VlmRender {
    pub text: String,           // 时间戳 / 应用 / OCR 文本 / 用户便签 …
    pub blobs: Vec<BlobRef>,    // 关联图（可空）
}
```

返回 `None` = 这个事件不参与 VLM（afk 心跳、meta.session.* 之类）。

sensoriumd 启动时按 feature 把每个 source 的 render 函数登记进 dispatcher：

```rust
#[cfg(feature = "source-screenshot")]
dispatcher.register("screenshot", screenshot::render_for_vlm);
#[cfg(feature = "source-active-window")]
dispatcher.register("active_window", active_window::render_for_vlm);
#[cfg(feature = "source-quickcapture")]
dispatcher.register("quickcapture", quickcapture::render_for_vlm);
```

未注册的 source emit 的 envelope，dispatcher 直接跳过（不调 render）。

## 窗口策略

### 触发条件

任一满足就关闭当前窗口、送 worker：

| 条件 | 默认 | 含义 |
|---|---|---|
| 时长达到 `target_ms` | 见曲线 | 主触发 —— 密度驱动 |
| 事件数达到 `hard_max_events` | 20 | 硬上限，防止极端密度撑爆 prompt |
| idle gap 超过 `idle_gap_ms` | 60000 | 60s 没新事件 → 把已攒的关掉，避免拖太久 |

空窗口（事件计数 = 0）**永远不关**，不调模型。

### afk 联动

afk 子系统（详见 [sources.md](sources.md) "framework 子系统：afk"）的
状态被 Watcher 直接消费：

- **active → afk 翻转**：立即关闭当前窗口（natural break，用户离开了）
- **整窗口区间被 afk 覆盖**：worker 取到这种窗口直接跳过，不调模型、
  不 emit envelope（用户不在，事件多半是 background timer 残留，描述没
  价值）
- **窗口部分被 afk 覆盖**：照常处理；prompt 里附一句"user was AFK
  during HH:MM:SS – HH:MM:SS within this window"，让模型自行判断

afk 子系统跟 dispatcher 在同一个进程，状态变更通过 watch channel
广播；dispatcher 不直接查 DB。

### 密度→时长曲线

```
density = events_in_last_60s / 60   // 事件/秒
target_ms = clamp(min_ms, max_ms, target_events / density × 1000)
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `min_ms` | 30000 | 时长下界（高密度时） |
| `max_ms` | 300000 | 时长上界（低密度时） |
| `target_events` | 8 | 期望每窗口攒到的事件数 |

直观例子（target_events=8）：

| 事件/秒 | target_ms |
|---|---|
| 1.0 | 30000（撞下界） |
| 0.1 | 80000 |
| 0.05 | 160000 |
| 0.02 | 300000（撞上界） |
| 0.005 | 300000 + idle_gap 触发 |

density 在每次评估时重算，所以窗口在攒的过程中目标长度会变化 —— 这是
预期行为。

### Render 失败

`render_for_vlm` panic / 返回 Err：跳过这个事件，**继续往后攒**。
日志记一条。不影响 cursor 推进。

## Tail 机制

dispatcher 跟 sensoriumd 主进程通过一个 mpsc channel 连：source emit 时
sensoriumd 把 envelope 同时投递给 dispatcher 通道。**实时、零延迟**，
不依赖 DB 轮询。

`vlm_cursor` 表只是兜底，记 watcher 消费到的最后一条 event_id。每关闭一
个窗口、emit 结果 envelope 后才推进 cursor，保证"已 cursor 标记 = 已被
某个窗口处理"。

```sql
vlm_cursor (
    name           TEXT PRIMARY KEY,   -- 'dispatcher'
    last_event_id  TEXT NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
```

### 重启恢复

启动时：

1. 读 `vlm_cursor.last_event_id`（没有就从 outbox 头开始）
2. 从 outbox 拉所有 `event_id > cursor` 的事件，时间序投回 channel
3. 把所有已存在的 `vlm.window.described` envelope 的 `ref_event_ids` 收
   集成集合 `S`
4. 重放时跳过 `event_id ∈ S` 的事件（之前已经被某个窗口消费过）
5. 没被覆盖的事件按正常窗口策略攒起来

简单、幂等、不需要 vlm_queue 表。

## 优先级队列

Watcher 关闭的窗口不直接进 worker，先入一个优先级队列。Worker pop 时
按优先级取，同级 FIFO。

| 优先级 | 来源 | 何时入队 | v1 状态 |
|---|---|---|---|
| `User` | 用户主动触发 | viewer / CLI 显式让某个段或时间区间重描述 | 接 viewer 后启用 |
| `Normal` | Watcher tail 实时关窗口 | 正常 capture 流走到这里 | v1 默认 |
| `Backfill` | 后台扫历史补描述 | 切了新模型 / 之前 disabled 期间漏掉的 | v1 不接生产者，先占坑 |

设计要点：

- **永远饿不死低优先级**：高优先级队列空了就轮到下一级；不做老化提升
  （v1 用户多半不会一直压 User 把 Normal 饿死，简单先这样）
- **窗口本身的 schema 一样**，只是带个 `priority` 字段；输出 envelope
  不区分优先级
- **User 触发的特殊路径**：可以指定时间区间（甚至 `ref_event_ids` 列
  表），dispatcher 不走 Watcher，直接构造一个 closed window 入 User 队
  列。这意味着 User 路径可以跨任意时间，不受窗口策略约束
- **Backfill 占坑但不实现生产者**：v1 没有"重描述历史"的功能入口，但
  把队列层级留好，未来加一个后台扫描器即可

## Worker

- `worker_count` 个并发 task，pop 已关闭的窗口 → 调模型 → emit envelope
- 默认 1（llama.cpp 友好）；vllm 部署可以拉到 4+ 走 batch
- 每个 worker 持有：HTTP client、BlobStore 句柄、outbox writer 句柄

### Prompt 拼装（硬编码）

dispatcher 把窗口内事件按时间序展开，每事件一段：

```
You are observing a user's computer activity from <start> to <end>.
Below are signals collected during this window, in chronological order.

--- 14:23:01  [active_window] ---
Focused: "main.rs - sensorium - Visual Studio Code"
[image]

--- 14:23:18  [screenshot] ---
Monitor 0 captured.
OCR snippet: "impl Source for Screenshot { ... }"
[image]

--- 14:24:05  [quickcapture] ---
User note: "remember to handle Wayland fallback"
[image: pasted_clipboard.png]

... etc ...

Describe in 1-2 sentences what the user is doing during this window.
Respond strictly as JSON: {"description": "..."}
```

模板硬编码在 dispatcher。Source 通过 `VlmRender.text` 贡献片段、不控制
排版。

### 模型 API

OpenAI-compatible Chat Completions：

```
POST <endpoint>/v1/chat/completions
{
  "model": "<model>",
  "messages": [
    { "role": "user", "content": [
        { "type": "text", "text": "<prompt above>" },
        { "type": "image_url", "image_url": { "url": "data:image/webp;base64,..." } },
        { "type": "image_url", "image_url": { "url": "data:image/webp;base64,..." } },
        ...
    ]}
  ],
  "response_format": { "type": "json_object" },  // 不支持就忽略
  "temperature": 0.2,
  "max_tokens": 512
}
```

- 图片以 `data:image/webp;base64,…` URL 形式塞进 content。llama.cpp /
  vllm / ollama / lmstudio 都吃这个。
- `response_format` 部分后端不支持，发了被忽略也没事；prompt 里要求 JSON
  双保险。
- 输出解析失败（不是合法 JSON / 缺 `description`）→ 走重试逻辑（见下）。

### 输出 envelope

```json
{
  "event_id": "<uuid>",
  "ts_ms": 1700000060000,
  "source": "vlm",
  "kind": "window.described",
  "payload": {
    "description": "User was editing main.rs in VS Code, focused on the Source trait implementation, and pasted a note about Wayland fallback.",
    "model": "qwen3-vl-7b",
    "ref_event_ids": ["evt_a", "evt_b", "evt_c", "..."],
    "window_start_ms": 1700000000000,
    "window_end_ms": 1700000060000
  },
  "blob_refs": []
}
```

走 sensoriumd 的 outbox writer，跟其它 envelope 没区别。

### 错误处理

| 失败 | 行为 |
|---|---|
| 单事件 render panic / Err | 跳过事件，窗口继续 |
| 模型 HTTP 调用失败（连接 / 5xx / timeout） | 指数退避重试 |
| 模型返回非合法 JSON 或缺字段 | 同上，按"调用失败"处理 |
| 重试 10 次仍失败 | 放弃这个窗口；并**禁用本次启动期间的全部后续 VLM 调用**（fail-loud） |

指数退避：1s / 2s / 4s / 8s / 16s / 32s / 64s / 128s / 256s / 512s（封顶）。

**fail-loud 而非 fail-silent** 的原因：连续 10 次失败基本意味着模型挂了 /
endpoint 配错了 / OOM。继续重试只会刷日志、攒一堆失败窗口。让 dispatcher
自我下线，下次重启再试，对用户更友好（日志里一条 fatal vs 几千条 retry）。

## 配置

```toml
[vlm]
enabled = true
endpoint = "http://localhost:8080/v1"
model = "qwen3-vl-7b-instruct"
api_key = ""                    # 本地后端通常不要
worker_count = 1                # llama.cpp 默认 1；vllm 可调大
request_timeout_ms = 120000
temperature = 0.2
max_tokens = 512

[vlm.window]
min_ms = 30000
max_ms = 300000
target_events = 8
hard_max_events = 20
idle_gap_ms = 60000

[vlm.retry]
max_attempts = 10
initial_backoff_ms = 1000
backoff_factor = 2.0
backoff_cap_ms = 512000
```

`enabled = false` → dispatcher 完全不启动，跟没编 feature 一样。

## Segmenter 怎么消费 VLM envelope

完整规则在 sources.md，这里只点要害：

- segmenter 按"VLM 窗口与段时间相交"把 `description` aggregate 进段，
  写到 `segment.ai_description` 物化列
- 一个 VLM 窗口可能横跨两个段；它的 description 对两段都贡献一份
- 用户改段时，segmenter 重新做 aggregate；VLM 不重跑（结果 envelope 没动）

## 不做（v1 明确不做的事）

- **`vlm_queue` 持久表**：窗口靠 cursor + 事件重放重建，不再单独存
- **优先级老化提升 / 饥饿保护**：先简单，按需再加
- **内容 cache**：上游 dhash 已去重；跨机复用是 blob-sync 之后的事
- **task-as-analysis-type 维度**：v1 只有一种调用 = "描述这个窗口"
- **结构化 schema**（`entities` / `segment_hint` 等字段）：先一段话；
  segmenter 暂不消费 hint
- **多进程 dispatcher**：进程内组件，single-writer 不破
- **streaming response / function calling**：用不上
- **背压**：队列自然限流，不主动丢 / 合并
- **多模型路由**（不同 task 不同模型）：单模型单 endpoint

## 演进路径

记账，不在 v1：

1. **结构化输出**：模型稳定后切 `{"description": "...", "segment_hint": ..., "entities": [...]}` schema，segmenter 加 hint 消费点
2. **task 维度回归**：真要分析 OCR / 视觉地标 / 任务分类等独立分析时再
   加，cache key 跟 task 一起进来
3. **跨机 cache**：依赖 blob-sync 落地；blob 内容寻址天然支持
4. **自适应窗口**：观察 queue 积压 / 平均延迟，反向调 `target_events` /
   `target_ms`
5. **背压**：积压超阈值时合并相邻窗口 or 跳过
6. **多模型路由**：例如截图密集走视觉强的模型，纯文本窗口走文本模型
7. **Backfill 生产者**：扫历史找未被任何 vlm 窗口覆盖的事件区间，按低
   优先级补描述；切模型时整库重描述也走这条路径

## 跟现有文档的关系

- **sources.md**：定义了 source 侧暴露的接口（`render_for_vlm`），本文是
  下游消费方
- **DESIGN.md**："粗处理层"章节待重写时要把 VLM dispatcher 加进 pipeline
  图
- **TODO.md** D 段：之前的 Describer 拆成"VLM dispatcher（本文）+ source
  内 render 函数"
- **README / 部署文档**（待补）：llama.cpp 起 server 的命令、Qwen3-VL
  权重位置、CPU/GPU 选型建议
