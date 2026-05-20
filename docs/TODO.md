# TODO — 粗处理（Segmenter）/ 采集补丁 / UI

> 上下文：把"分段 → Describer → Reporter"流水线落地。
>
> 原则：**采集侧只产 raw 信号 + 噪声过滤；所有分段语义在粗处理层，且明确为
> "v1 选择的规则集"，未来可替换。**
>
> v1 不做：Describer / Reporter（联网调模型，feature gate）、git hook 等插件信号。

## A. 采集侧（补丁，不引入语义）

- [x] **session 边界事件**
  - [x] 启动写 `meta.session.start { reason: "cold_start", session_id, host, started_at }`
  - [x] 优雅退出（SIGTERM / SIGINT）写 `meta.session.end { reason }`
  - [x] 启动时若上一 session 缺 end，补 `meta.session.end { reason: "crash_inferred", inferred_at }`

- [x] **active_window 噪声过滤**（仅噪声，不做分段语义）
  - [x] `min_hold_ms`（默认 ~1500）：新焦点持续不到阈值就不 emit；不引入"段"概念，仍是点事件
  - [x] self-exclude：配置 `exclude_self: bool`、`exclude_exes: [PathBuf]`；命中视作"未切换"，不打断累计也不 emit
  - [x] 事件 schema 不变（仍是焦点身份变更的点事件）

- [x] **active_window 焦点窗口像素**（计划外补丁；详见 docs/capture-signal.md 新增章节）
  - [x] commit 时抓 *焦点窗口* 像素（不是 monitor 全屏）→ WebP → BlobStore → `active_window.changed` 的 `blob_refs`
  - [x] 配置 `capture_pixels`（默认 true）、`webp_quality`（默认 80）
  - [x] xcap 拿不到窗口（Wayland / 窗口已消失）→ envelope 照发，无 blob 降级

## B. 粗处理 —— 规则的家

- [x] **process sqlite store**（新 DB：`~/.local/share/sensorium/process.sqlite`）
  - [x] 表 `segment(id, start_ts, end_ts, origin, replaces_json, hint, status, created_at)`，status ∈ active/suspended
  - [x] 表 `report(id, created_at, range_start, range_end, segment_ids_json, body_md, stale)`
  - [x] 表 `ingest_cursor(...)` 记录已读到 fs-sink 哪个位置
  - [x] 索引 `segment(status, start_ts)`、`report(stale)`

- [x] **Segmenter v0 规则集**（明确为可替换）
  - [x] envelope 增量读 fs-sink 目录
  - [x] session 边界 → 硬切
  - [x] idle gap > 阈值 → 硬切
  - [x] active_window 焦点点事件 → 软切提示（同 app 连续可合并）
  - [x] quickcapture → 不切，吸附到包含段
  - [x] 输出 `origin=auto` 段；重跑只动 `status=active` 且 `origin=auto` 的段

- [x] **编辑语义（统一路径）**
  - [x] split / merge / move-boundary / relabel 一律：旧段 → suspended，新段 → 写入 `origin=user, replaces=[...]`
  - [x] suspended 段默认查询过滤掉

- [x] **suspend 传播**
  - [x] suspend 段时扫 report.segment_ids_json 含它的，置 stale=1

- [x] **CLI `sensorium-segment`**（库的第一个前端）
  - [x] `run` 增量跑 segmenter
  - [x] `list [--from --to] [--include-suspended]` / `show <id>`
  - [x] `split <id> <ts>` / `merge <id...>` / `move <a> <b> <ts>` / `relabel <id> <hint>`
  - [x] `report list` / `report show <id>` / `report stale`

## C. UI（viewer 升级为粗处理操作面板）

> 关键决定：**单写者** —— sensoriumd 独占 process.sqlite 写；viewer 通过 HTTP API
> 提交编辑请求。CLI / viewer / 将来的 Tauri shell 都走同一个写入口。
>
> 形状：`src/process/` 是纯 Rust 库；`bin/sensorium-segment`（CLI）和
> `src/viewer/`（HTTP + SPA）都是它的前端，路由层薄。

- [ ] **viewer HTTP API 扩展**
  - [ ] `GET /api/segments?from&to&include_suspended`
  - [ ] `GET /api/segments/:id`（含段内 envelope 概要 / 代表帧 BlobRef）
  - [ ] `POST /api/segments/run`（触发增量 segmenter）
  - [ ] `POST /api/segments/:id/split { at_ts }` / `POST /api/segments/merge { ids }` / `move-boundary` / `relabel`
  - [ ] `GET /api/reports` / `POST /api/reports { range_start, range_end }` / `GET /api/reports/:id`
  - [ ] 所有写操作通过 sensoriumd 进程持有的 store；多 viewer 实例 OK，单写者由 sqlite 进程内 mutex 保证

- [ ] **timeline 视图（SPA 主界面）**
  - [ ] 横轴时间，可缩放（小时 / 天 / 范围）；天/范围切换
  - [ ] Lanes：segments 主轨 / screenshot 缩略带 / focus 密度 / quickcapture 标记
  - [ ] suspended 段：默认隐藏，可切换显示（淡灰）

- [ ] **段编辑（timeline 上直接交互）**
  - [ ] 拖段边界 → move-boundary
  - [ ] 段上垂直线落点 → split
  - [ ] 框选 / shift 点击多选 → merge
  - [ ] 右键 / 双击 → 侧面板（relabel / suspend / 查看 envelope 列表）
  - [ ] 撤销：从侧面板把 suspended 段恢复

- [ ] **报告面板**
  - [ ] 列表：日期、范围、stale 徽章、查看
  - [ ] "新报告"按钮 → 时间范围拣选器（在 timeline 上刷选）→ 调 `POST /api/reports`
  - [ ] 报告详情：markdown 渲染 + 跳回 timeline 高亮所用段

- [ ] **设计稿先行**：在 docs/ 下放 UI 草图（ASCII / 截图）后再写 SPA，避免反复返工

## D. 延后

- [ ] Describer（VLM / 文本抽取，feature `pipeline-llm`）
- [ ] Reporter（agent + tool use，feature `pipeline-llm`）
- [ ] 进程级 / git hook 等插件信号
- [ ] Tauri shell 接入同一组 HTTP API（已有 tauri-viewer 工作区，时机到了再说）
