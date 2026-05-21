# sources — 数据模型与责任划分

> 范围：把当前"采集 + 粗处理 + 描述"全链路重新梳理一遍。核心调整是
> **Describer 顶层概念取消**，机械式 / 描述式工作下沉到 Source 内部；
> 框架只负责跨 Source 共享的稀缺资源（队列化的 VLM 调用）和公共能力
> 库（xcap、OCR 等）。
>
> 这份文档落定后，TODO.md 的 C/D 段和 DESIGN.md 的"粗处理层"章节都要做
> 对应更新；那是落地的下一步。

## 大局

```
[OS / 硬件 / 用户输入]
            │
   ┌────────┴────────────────────┐
   ▼                             ▼
[Source（feature-gated）]   [framework 子系统]
 capture                     afk monitor
 → 内部预处理                 - 高频 poll idle_ms
   (dhash / OCR / ...)        - 写状态区间表
 → emit Envelope              VLM dispatcher
                              - 跨 source 攒窗口
                              - 调本地 VLM
                              - emit vlm.* envelope
   │                             │
   ▼                             ▼
[outbox (event 表)]      [afk_interval (timeseries 表)]
   │                             │
   └────────┬────────────────────┘
            ▼
    [Segmenter（规则，含 afk 硬切）]
            │
            ▼
    [viewer / CLI]
```

VLM dispatcher 是这张图里独立的一块（框架级、**跨 source**），**被动观察
event 流**：source 照常 emit，dispatcher 自己 tail event 表 + 按自己的窗口
策略攒事件 + 攒够了挨个调 source 暴露的渲染函数拼 prompt + 把结果以新
event 形式写回 event 表。Source 不知道 VLM 存在，不主动推、不 enroll、
不关心窗口何时 flush。详细设计在 `docs/vlm.md`；本文只落 source 侧暴露给
dispatcher 的那一根接口（见后文 "VLM —— source 侧契约"）。

## 数据模型

### Envelope（事件信封，不变）

继承现有的 `src/core/envelope.rs`：统一字段 + 自由 payload + blob_refs。
所有 source 产出都长这样，进 spool 的 `outbox` 表。

### 私有表（按 source 演进，不是 v1 必做）

第一版所有 source 都把字段塞 `payload` JSON 里。等某个 source 真的开始
按字段查询 / 索引（最可能先撞墙的是 screenshot 的 dhash 邻近查询、按
entity 筛选段），再给它单独开一张：

```sql
screenshot_event (
    event_id   TEXT PRIMARY KEY REFERENCES outbox(event_id),
    blob_sha   TEXT NOT NULL,
    dhash      INTEGER NOT NULL,
    monitor_id TEXT,
    ocr_text   TEXT
);
CREATE INDEX idx_screenshot_dhash ON screenshot_event(dhash);
```

记账为演进路径，**不在 v1 任务里**。

### timeseries 表（连续信号的家）

跟 event 表性质不一样：

- 不进 outbox，不进 spool 重传（量大且单条价值低）
- 写入方**不是 source**，是 framework 子系统（v1 只有 afk）
- **v1 用状态区间编码**：每行 = 某状态在 `[start_ms, end_ms)` 持续；翻转
  写新行，未翻转就低频更新最后一行的 `end_ms`（心跳）。比固定桶聚合更
  准、更省（不写空桶、不丢翻转细节）。
- 将来如果出现真"密度型"信号（键鼠速率之类），再加桶聚合表跟区间表并
  存；v1 不做。

v1 唯一一张是 `afk_interval`（见下"framework 子系统：afk"）。表跟 outbox
**同库**（`spool.sqlite`），免得多一个 DB 文件；如果 timeseries 量大到
拖慢 spool，再考虑拆 `signals.sqlite`。

## Source 的责任清单

每个 source 模块只关心自己这条线，**不知道**下游 segmenter / VLM /
sink 存在：

1. **抓取** OS / 用户输入（xcap / OS API / HTTP endpoint / 设备事件）
2. **去噪 / 去重 / 去抖**（screenshot 的 dhash、active_window 的
   min_hold_ms 等）
3. **构造私有 context**（OCR 文本、监控信息、关联信号 …）
4. **emit** Envelope 到 spool

Source 只 emit envelope。**连续 / ambient 信号**（如 afk 状态）跟事件
性质差太远（没 blob、没 envelope、写状态区间表），单独走 framework
子系统路径（见下"framework 子系统：afk"），不挂在 Source trait 上。

外加一个**被动暴露**的纯函数（不在主流程里）：

- **`render_for_vlm(envelope) -> Option<(text, blobs)>`** —— framework 的
  VLM dispatcher 在攒窗口时调它，把 source 的 envelope 翻译成"一段文本
  + 关联 blob 列表"。Source 不主动调用、不知道何时被调、不知道有没有被
  调；返回 `None` 表示这条事件不参与 VLM。接口形状以 vlm.md 为准。

每个 source 一个 cargo feature：`source-screenshot`、`source-active-window`、
`source-quickcapture`、`source-afk`、…。关掉 feature = 整个模块连同它依
赖的库一起消失，core 不知道也不关心。

**重要**：启用 / 停用 source 是**前向**的。今天接进来的新 source 不会
回头给上个月的段补数据；老段就是它当时能看到的那些信号的合成。不需要
在 schema 里给未来的 source 预留位置。

## 共享 core 库（横向能力）

不是 pipeline 的一个 stage，是一组 **source 自己拉来用**的无状态工具：

| 模块 | 性质 | 职责 | 谁用 |
|---|---|---|---|
| `xcap` | 外部 crate | 抓屏 / 窗口列表 | screenshot |
| `core::ocr` | 同步函数库 | 提供 OCR 接口（先空壳，后续 tesseract / paddle 任选） | screenshot（可选） |
| `core::privacy` | 同步函数库 | 像素 / 文本 redaction（未来） | screenshot / quickcapture |

共同点：CPU bound、可并行、无状态；source 自己 `spawn_blocking` 调用即可，
framework 不掺和生命周期。

**VLM 不在这里。** 它有自己 worker / 队列 / 跨 source 缓存 / 窗口策略，
是独立子系统，单独成节（见下）+ 单独成文（`docs/vlm.md`）。

## VLM —— source 侧契约

完整设计在 `docs/vlm.md`，本文只规定 **source 看得到的那一根接口**：

- **Source 侧只有一件事**：实现 `render_for_vlm(envelope) -> Option<(text,
  blobs)>`。Source 不调 dispatcher、不 enroll、不知道 VLM 存在；dispatcher
  自己 tail event 流，拿到事件后回调这个函数。
- **不参与 VLM 的事件返回 `None`**（例如 afk 心跳、meta.session.start
  这种纯结构信号）。Dispatcher 据此过滤，不再二次查表。

framework 那侧（细节见 vlm.md）做这些事：

- **输入单位是窗口，不是单 blob**。多张图（甚至跨 source）一起喂给模型，
  准确率 / 速度都更好；单图调用是反模式。窗口边界由 framework 决定，
  **独立于段** —— 用户改段不会让 VLM 缓存失效。
- **窗口策略：事件密度→窗口长度的曲线，上下有界**。密度高→窗口短（快速
  反应），密度低→窗口长（攒够再调），但不会无限短也不会无限长。曲线形
  状 / 参数放 vlm.md。
- **结果 envelope** 由 dispatcher 自己 emit：`source = "vlm"`，
  `kind = "window.described"`，payload 里 `ref_event_ids: [...]` 列出窗
  口内所有被消费的原始 event，外加 `window_start_ms` / `window_end_ms`。
  Segmenter / viewer 用"窗口与段相交"对齐，不是 event id 一一相等。
- **v1 不做内容 cache**。上游 dhash 已去重；窗口内容跨窗口几乎不会精确
  重复；跨机复用是 blob-sync 落地之后的事。

**为什么是框架管而不是 source 自己调**：稀缺资源调度 / 跨 source 批量 /
窗口策略统一 / 缓存复用 / 防止 source 各自决定并发把 GPU 打爆。

隐私边界（哪些 envelope 往 sink 推、哪些只留本地）由 sink 配置决定，
不在本文档范围；**默认假设**：VLM 产生的描述 envelope 可推，原始截图
blob 只留本地，由用户在 sink 配置里显式打开才会上云。

## framework 子系统：afk (ambient signal)

afk **不是 source**。它跟其它 source 性质差距大到不该共享 trait：

- 不 emit envelope（没有"事件"概念，是连续状态）
- 没有 blob
- 写状态区间表，不进 outbox
- 不需要 `render_for_vlm`（没有事件可渲染）

但它的输出被多个 framework 组件消费：

- **Segmenter**：拉 `afk_interval` 做硬切（state='afk' 区间超长 → 切段）
- **VLM dispatcher**：用 afk 状态短路窗口决策 —— 用户翻 afk 时关闭
  当前窗口、全 afk 的窗口直接跳过不调模型

所以放进 **sensoriumd 内常驻服务**，跟 VLM dispatcher 并列（都是
framework 子系统：常驻、有状态、被多组件消费、有自己的 worker）。

跨平台 idle_ms 来源：

- Windows：`GetLastInputInfo`（v1 优先目标）
- Linux X11：XScreenSaver 扩展
- Linux Wayland：portal / 比较麻烦，先降级（恒返回 0）
- macOS：`CGEventSourceSecondsSinceLastEventType`

**采集策略（aw-watcher 风格的状态区间）**：

- **高频 poll**（默认 1s）读 idle_ms
- **状态判定**：`idle_ms > idle_threshold_ms`（默认 120000，2 分钟）→
  `afk`，否则 `active`
- **去抖**：状态需连续越线 `flip_debounce_ms`（默认 2000）才算翻转，
  防止短暂误判反复写行
- **翻转时**：把当前 open 区间的 `end_ms` 定稿为翻转时刻，写入新一行
  作为下一个状态的 open 区间
- **未翻转时**：每 `heartbeat_ms`（默认 30000）把 open 区间的 `end_ms`
  推到当前时间（同一行 UPDATE）。即使进程崩了，DB 里也有"截至 T0 时
  人还在 / 不在"的可信信号
- **冷启动 / 进程重启**：上一 session 的 open 区间不再 heartbeat，
  `end_ms` 停在崩前最后一次心跳；新 session 直接开新区间，不尝试缝合

```sql
afk_interval (
    host        TEXT    NOT NULL,
    start_ms    INTEGER NOT NULL,            -- 区间起点（unix ms）
    end_ms      INTEGER NOT NULL,            -- 心跳更新；翻转时定稿
    state       TEXT    NOT NULL,            -- 'active' | 'afk'
    session_id  TEXT    NOT NULL,
    PRIMARY KEY (host, start_ms)
);
CREATE INDEX idx_afk_session ON afk_interval(session_id, start_ms);
CREATE INDEX idx_afk_time    ON afk_interval(end_ms);   -- 范围查询用
```

配置项（顶层 `[afk]`，**不在** `[sources.*]`）：

| key | 默认 | 含义 |
|---|---|---|
| `enabled` | true | 整个子系统开关 |
| `poll_ms` | 1000 | 高频 poll 周期 |
| `idle_threshold_ms` | 120000 | active ↔ afk 切换阈值 |
| `flip_debounce_ms` | 2000 | 连续越线时长才算翻转 |
| `heartbeat_ms` | 30000 | open 区间 end_ms 推进周期 |

输入频率（键鼠次数）暂不单独做 —— afk 已经覆盖"人在不在"。未来真要
细化"在但不太活跃"，就在这张表上加列（`key_count` / `mouse_count`），
不引入新概念。

## Segmenter 怎么消费新结构

现有规则（session 边界 / idle gap / active_window 软切 / quickcapture 吸
附）不变，新增三条消费点：

1. **VLM 描述聚合**：拉**与段时间相交**的所有 `vlm.window.described`
   events（VLM 窗口边界与段不对齐是预期内的），把它们的描述文本
   aggregate 进段（写回 `segment.ai_description` 物化列）。窗口跨段时，
   描述对两段都贡献一份
2. **afk 硬切**：`afk_interval` 中 `state='afk'` 且
   `end_ms - start_ms > N`（默认 5min）→ 这段区间人不在，强制切段

第 1 条要等 VLM dispatcher 落地。第 2 条独立于 VLM，可以先做。

未来如果 VLM 输出走结构化 schema（带 `segment_hint` 之类字段），再加
"VLM 软切提示"消费点；v1 输出是 `{"description": "一段话"}` 这种最小
JSON，没有结构化 hint。

## 用户编辑（反馈通道）

用户对段的修正（split / merge / move / relabel / 改 user_description）
通过 viewer HTTP 写 sensoriumd → sensoriumd 把它们**也变成 envelope** 写
进 outbox（`source = "user"`，`kind = "segment.relabeled"` 等）。这样：

- spool 单写者 = sensoriumd，不变
- 所有"观测"（机器的 + 人的）走同一通道
- 反馈样本天然可导出：拿 `source = "vlm"` 和 `source = "user"` 按
  `ref_event_id` / `segment_id` 配对查，差值就是带标签的训练数据

具体 envelope kind 列表和 viewer 路由设计在 TODO.md 的对应章节落实。

## 砍掉 / 推迟的概念（明确说出来）

避免后人回去找老设计：

- **顶层 Describer**：不存在。"对截图的描述"由 VLM dispatcher 负责，
  source 只声明需求。
- **`blob_description` / `segment_annotation` 中间表**：不需要。VLM 结
  果就是一条普通 envelope，沿 outbox 走。
- **input-freq source**：本来打算做 source，现在跟 afk 一起当 framework
  子系统的扩展（在 `afk_interval` 上加列），不开新概念。v1 不做。
- **Reporter 作为 v1 目标**：推后。如果分段 + 描述做得好，"报告"基本
  只是模板渲染，不需要再做一个 agent loop；agent loop 的形态本质上是
  把数据派生过程暴露给 LLM 自由探索，跟我们这套封闭 schema + 用户审稿
  反馈的设计不匹配。

## 演进路径（记账，不在 v1 任务）

1. **私有表**：screenshot 先撞墙后加 `screenshot_event`
2. **signals.sqlite**：afk 起来后如果 timeseries 数据真的多到拖慢 spool，
   再拆库
3. **browser-extension / editor-plugin source**：跟现有 source 完全平
   行，新加一个 feature 就行，不影响数据模型
4. **跨设备 VLM 缓存**：`blob_sha` 是内容寻址的，描述结果跟 blob 一起
   跨机同步天然成立 —— 等 sink-backend 落地再说
5. **隐私模式 B**（VLM 输出像素 mask，敏感区域打码后允许推像素）：v1
   不做；现在的默认是"描述可推、像素本地"

## 跟现有文档的关系

- **docs/vlm.md（待写）**：VLM dispatcher 完整设计 —— 窗口曲线参数、
  prompt 拼装、cache schema、vlm_queue 表、worker 模型、模型 / task 配
  置。本文只声明 source 侧契约。
- **DESIGN.md** 的"粗处理层"章节需要对应改写：Describer 删掉，加上
  "VLM 是框架级跨 source 子系统 / source 通过 enroll + render 协作"这条
  原则。本文档落定后做一次。
- **TODO.md** 的 C 段（reports）和 D 段（Describer/Reporter）需要重写：
  D 那个 Describer 拆成"VLM dispatcher（核心）+ source 内 enroll + render
  （screenshot 等）"；reports 那段降优先级或直接砍。本文档落定后做一次。
- **capture-signal.md** 不受影响，screenshot source 的边界规则照旧。
