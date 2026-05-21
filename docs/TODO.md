# TODO — 粗处理（Segmenter / VLM）/ 采集补丁 / UI

> 上下文：把"采集 → VLM 描述 → 分段 → 段级描述聚合 → viewer 编辑"全链
> 路打通。详细设计见 [`sources.md`](sources.md) 和 [`vlm.md`](vlm.md)。
>
> 原则：
> - **采集侧只产 raw 信号 + 噪声过滤**；分段语义在 process 层，可替换
> - **Source 跟 VLM 完全解耦**：source 只 emit envelope + 暴露 `render_for_vlm`
> - **VLM dispatcher 是 sensoriumd 内组件**，跨 source、被动 tail event 流
> - **顶层 Describer 不存在**；Reporter / 报告 agent 推后
>
> v1 不做：cache 表 / vlm_queue 持久表 / 结构化输出 schema / Backfill 生产者 /
> Reporter agent / 浏览器 / 编辑器插件。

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

## C. afk monitor（framework 子系统，**不是 source**）

> 详见 [`sources.md`](sources.md) "framework 子系统：afk"。这条独立于
> VLM，可以先做。配置块顶层 `[afk]`（不挂 `[sources.*]` 下）。

- [x] **spool.sqlite 加 `afk_interval` 表 + 索引**
- [x] **`src/afk/`**（顶层模块；跟 VLM dispatcher 并列）
  - [x] 跨平台 idle_ms 抽象（trait + 平台实现）
    - [x] Windows `GetLastInputInfo`（优先目标）
    - [x] Linux X11 XScreenSaver（运行时 dlopen，免系统头依赖）
    - [x] Linux Wayland 降级（恒返回 0 + 日志一次性提示）
    - [x] macOS 降级 stub（恒返回 0 + 日志一次性提示；真实
          `CGEventSourceSecondsSinceLastEventType` 留作 follow-up）
  - [x] 高频 poll + 状态去抖 + 翻转写新区间 + heartbeat 推进 end_ms
  - [x] 重启不缝合上一 session 的 open 区间
  - [ ] 状态变更通过 watch channel 广播（VLM dispatcher 订阅用，留到 D 段做）
- [x] **sensoriumd 启动时拉起 afk monitor task**（跟 source / VLM 并列
      生命周期）
- [x] **segmenter 加 afk 硬切规则**：`state='afk' AND end_ms-start_ms > 阈值`
      —— segmenter 从 spool 拉 `afk_interval`，按阈值合成
      `meta.afk.start` / `meta.afk.end` 合并进 envelope 流；rules 增加对应
      硬切 arm。`afk_hard_cut_ms` 落在 `[process]` 配置里。
- [x] 配置项 `[afk]`：enabled / poll_ms / idle_threshold_ms /
      flip_debounce_ms / heartbeat_ms

## D. VLM dispatcher + source 内 render 函数

> 详见 [`vlm.md`](vlm.md)。整块工作量集中在 dispatcher。

- [ ] **`core::ocr` 空壳**：定义 trait + 一个 no-op 实现；screenshot 内
      调它（v1 不实接 tesseract，留好钩子即可）
- [ ] **`core::vlm` dispatcher（核心）**
  - [ ] `VlmRender` 类型 + `register_renderer((source, kind), fn)` API
  - [ ] emit fanout：sensoriumd 的写入口同步把 envelope 复制一份给 dispatcher channel
  - [ ] `vlm_cursor` 表（spool.sqlite 同库）
  - [ ] Watcher actor：tail channel → 调 render → 攒窗口 → 触发条件
        判定 → 关闭窗口推入优先级队列
  - [ ] 订阅 afk monitor 状态：翻转 → afk 时关当前窗口；全 afk 窗口
        worker 取到时跳过
  - [ ] 密度→时长曲线（min/max/target_events 三参数）
  - [ ] 三档优先级队列（User > Normal > Backfill），FIFO 同级；v1 接
        Normal 生产者；User 生产者预留 API；Backfill 不接
  - [ ] Worker：pop 队列 → 拼 prompt → 调 OpenAI-compatible HTTP →
        解析 JSON → emit `vlm.window.described`
  - [ ] 指数退避重试 10 次后整体下线本次启动（fail-loud）
  - [ ] 重启恢复：cursor + outbox 重放 + 已 emit 的 ref_event_ids 集合反推
- [ ] **每个 source export `render_for_vlm`**
  - [ ] screenshot：时间 + 监控 + OCR snippet + WebP blob
  - [ ] active_window：时间 + 焦点身份 + 焦点窗口像素（如果有）
  - [ ] quickcapture：时间 + 用户便签 + 粘贴图（如果有）
  - [ ] meta.session.*：不参与，返回 `None`
  - [ ] （afk 已经不是 source 不出现在 outbox，无需 render）
- [ ] **配置 `[vlm]` + `[vlm.window]` + `[vlm.retry]`**（默认值见 vlm.md）

## E. UI（viewer 升级为粗处理操作面板）

> 关键决定：**单写者** —— sensoriumd 独占 process.sqlite 写；viewer 通过 HTTP API
> 提交编辑请求。CLI / viewer / 将来的 Tauri shell 都走同一个写入口。
>
> 形状：`src/process/` 是纯 Rust 库；`bin/sensorium-segment`（CLI）和
> `src/viewer/`（HTTP + SPA）都是它的前端，路由层薄。
>
> 报告生成在 v1 **降级**：分段 + 段级描述做扎实后再决定形态，本节先不
> 包含 report 写路径，只读视图保留。

- [ ] **viewer HTTP API 扩展**
  - [ ] `GET /api/segments?from&to&include_suspended`
  - [ ] `GET /api/segments/:id`（含段内 envelope 概要 / 代表帧 BlobRef /
        `ai_description` / `user_description`）
  - [ ] `POST /api/segments/run`（触发增量 segmenter）
  - [ ] `POST /api/segments/:id/split { at_ts }` / `POST /api/segments/merge { ids }` / `move-boundary` / `relabel`
  - [ ] `PATCH /api/segments/:id { user_description }`
  - [ ] `POST /api/segments/:id/redescribe`（→ VLM dispatcher User 优先级）
  - [ ] `GET /api/reports`（只读，沿用）；report 写路径暂缓
  - [ ] 所有写操作以 envelope 形式回流 outbox（`source = "user"`）
  - [ ] 所有写操作通过 sensoriumd 进程持有的 store；多 viewer 实例 OK，
        单写者由 sqlite 进程内 mutex 保证

- [ ] **timeline 视图（SPA 主界面）**
  - [ ] 横轴时间，可缩放（小时 / 天 / 范围）；天/范围切换
  - [ ] Lanes：segments 主轨 / screenshot 缩略带 / focus 密度 /
        quickcapture 标记 / **afk 区间带** / **VLM 描述覆盖范围**
  - [ ] suspended 段：默认隐藏，可切换显示（淡灰）

- [ ] **段编辑（timeline 上直接交互）**
  - [ ] 拖段边界 → move-boundary
  - [ ] 段上垂直线落点 → split
  - [ ] 框选 / shift 点击多选 → merge
  - [ ] 右键 / 双击 → 侧面板（relabel / 改 user_description / suspend /
        重新描述 / 查看 envelope 列表）
  - [ ] 撤销：从侧面板把 suspended 段恢复

- [ ] **设计稿先行**：在 docs/ 下放 UI 草图（ASCII / 截图）后再写 SPA，避免反复返工

## F. 延后

- [ ] Reporter / 报告生成（形态待定，多半模板渲染而非 agent loop）
- [ ] VLM 结构化输出 schema（segment_hint / entities）+ segmenter 软切消费点
- [ ] VLM Backfill 生产者（切模型后整库重描述、补历史空洞）
- [ ] VLM 跨机 cache（依赖 blob-sync）
- [ ] 浏览器 / 编辑器插件 source、git hook 信号
- [ ] Tauri shell 接入同一组 HTTP API（已有 tauri-viewer 工作区，时机到了再说）
- [ ] screenshot / 输入级别的隐私模式 B（VLM 输出像素 mask 后允许推像素）
