# 聚合别名性能软断路、流式首包逃生与会话缓存粘性设计

日期：2026-12-24
状态：待审阅（Draft for Approval）；子代理 Builder Check 因额度耗尽未跑成，已由作者按「只拿到文档的实现者」视角自查并并入 §7

## 1. 背景与动机（Intent & Why）

以 `sonnet` 为代表的聚合别名由两类成本与性能特征截然不同的上游组成：

- **主候选 `#0`（自建共享免费节点，如 `驭风` DeepSeek）**：零边际费用、不消耗外部订阅配额。空闲时表现优异（30 天实测无并发时热缓存 `TTFT p50 = 1.04s`、解码 `TPS p50 = 77.2 tok/s`）；但因多人/多任务共享 GPU，在争抢时段会出现严重排队与解码塌陷（实测争抢期 `TTFT p50 = 40s–249s`、`TPS = 3–10 tok/s`，单轮长输出最长达 34 分钟）。
- **备用候选 `#1, #2, ...`（商业订阅通道，如 `Command`、`Go`）**：延迟与吞吐稳定（30 天实测 `TTFT p50 = 2.9s–3.6s`、`TPS p50 = 111–142 tok/s`），但受 5 小时 / 周 / 月滚动配额窗口约束。

用户期望的调度行为：
1. 主候选顺畅时，尽量使用主候选以节省订阅配额；
2. 主候选出现 TTFT 排队或解码 `tokens/s` 明显退化时，果断切向订阅候选，绝不拖慢多步串行 Agent 的执行进度；
3. 刚撞上突发拥塞的流式请求不能在主候选上干等几分钟首 token，需在首包超时后自动逃生到订阅候选；
4. 会话一旦被分流到某个订阅候选并建立热 KV 缓存，后续连续轮次应黏在该节点吃完缓存，避免跨节点反复重算几十万 token 的冷 prefill；待会话自然停歇、缓存过期且主候选恢复后，再由新会话或冷缓存请求回流主候选。

### 现有机制（`split_roll` + Shadow `smart_route`）的四个根因缺陷

基于 2026-11-24 至 2026-12-24 生产数据（552,592 条 `usage_logs` + 37,599 条 `[cache]` 日志）与源码审计：

1. **比例上限（80%/90%）造成「20% 活体陪葬」**：`AggregateRouter::split_roll` 硬留 ≥10%–20% 流量给主节点更新基线，Agent 串行执行每 5 步必撞上 1 步长达数分钟的拥塞请求，且持续向已饱和 GPU 注入 100k–230k 重请求。
2. **按请求轮转拆散会话 KV 缓存**：`split_acc` 按单次请求计数分流，不认会话。线上日志实证同一 56.1 万 token 会话在 `Go` 达到 98.1% 缓存命中后，下一轮被弹回 `驭风` 触发 `561,368` tokens `0.0%` 命中全量重算；近 4 天 `sonnet` 在 `驭风` 上的未命中重算量达 4.43 亿 token（为 `Command` 的 2.87 倍）。
3. **2h 相对基线慢性中毒 + 完结采样迟滞 + 600s 静默误归健康**：长时拥塞（3–7 小时）会把 2h `slow` EWMA 拖慢成新常态；样本仅在整条流结束时落账，长流卡满 `STALE_AFTER = 600s` 未完结时，`PerfRegistry::severity()` 直接返回 `1.0`（健康），把 100% 流量重新灌回拥塞节点。
4. **流式首帧前无超时逃生**：上游中继（New API）先返回 `HTTP 200` 响应头再在 SSE 首帧前排队数百秒，现有流式路径拿到响应头即退出候选循环，无法在首 token 产出前故障转移。

---

## 2. 目标、非目标与反目标

### Goals
- 用统一的**「主节点软断路器 + 会话 KV 缓存粘性 + 流式首帧限时逃生 + 多备份择优」**收敛替换 `split_roll` 比例轮转与长期悬空的 Shadow `smart_route`。
- 所有核心阈值由本仓 30 天生产实测分布推导并固化为可解释常量，同时对不同速率的模型保持自适应安全边界。
- 覆盖 `/v1/messages`、`/v1/chat/completions`、`/v1/responses` 三类入口的会话/前缀指纹提取与流式首帧逃生。
- 保持现有数据库表结构兼容（不新增破坏性迁移，不修改历史迁移），保持 `/api/models/summary`、`/api/aggregate-aliases`、`/api/stats/perf` 前端契约兼容并输出清晰的路由决策原因。

### Non-Goals
- 不改动聚合原有的 **3-confirm 硬故障升降级**（`active_idx` 持久化迁移）与后台 `aggregate_probe` 探活机制——「慢」走内存软断路避让，「硬报错（4xx/5xx/断连）」仍走原有 `note_candidate_failure` 与冷却逻辑。
- 不做并发双发对冲（Hedged Requests），避免同时消耗订阅 5h 配额与自建 GPU 算力。
- 不对非流式请求（`stream: false`）做流式首帧门控，也不把非流式总耗时混入流式 TTFT/TPS 基线。
- 不在代码或部署脚本里自动修改生产数据库中 `sonnet` 当前的 `locked` / `active_idx` 状态（解锁属于管理员在 UI 上的显式操作）。

### Anti-Goals（即使技术上跑通也算失败的情况）
- **冷大前缀死循环**：绝不能用过短的固定超时去掐断健康 `驭风` 正在正常计算的冷大前缀 prefill（实测健康 `驭风` 冷 prefill 速率 p50 ≈ 4,000 tok/s、p10 ≈ 2,200 tok/s，15 万冷 token 物理耗时 38–68s）。
- **备份耗尽时误报 502**：当所有备用订阅均处于 429 冷却或硬失败时，即使主候选处于软断路 `Open` 状态，也必须回退到主候选兜底且**不在最后唯一可用候选上启用短首帧逃生切断**（慢总比报错强）。
- **跨终端误并会话**：绝不能把客户端静态传入的固定用户标识（不含会话维度的 `user` 字段）当作会话 key，否则会把同一用户的多个并行 Agent 终端绑成同一会话。

---

## 3. 历史数据实测与阈值推导（2026-11-24 ~ 2026-12-24）

取数范围：生产 `llmux_db.db` 非测试记录 `552,592` 条（其中 `驭风` account 63 流式成功 `124,939` 条，`Command` account 55 `36,794` 条，`Go` account 42 `46,670` 条，`sonnet` 总计 `199,270` 条）及 NAS 归档 78 个日志文件的 `37,599` 条 `[cache]` 事件。

### 3.1 上游 KV 缓存存活曲线 → 粘性窗口与热缓存判定 TTL

对同一 `(account_id, system_hash, first_user_hash)` 连续轮次（前轮 `prompt ≥ 8k` 且本轮未截断）按轮次空闲间隔 `Δt` 统计前缀平均复用率 `mean_reused = reused / prev_prompt`：

| 空闲间隔 `Δt` | `Go` (acc 42, n=7,215) | `Command` (acc 55, n=1,143) | `驭风` (acc 63, n=8,956) |
|---|---|---|---|
| `0–30s` | 97.7% | 93.3% | 95.0% |
| `30s–2m` | 95.5% | 92.0% | **82.2%** |
| `2m–5m` | 95.4% | 88.2% | **55.0%**（共享显存 LRU 淘汰陡降） |
| `5m–10m` | **94.2%** | **83.4%** | 45.7% |
| `10m–15m` | 89.7%（≥80%命中跌至 77.5%） | **64.2%**（≥80%命中跌至 55.0%） | 30.6% |
| `15m–30m` | 90.0% | 68.1% | 48.0% |
| `30m–60m` | 62.1% | 0.0% | 31.6% |

**推导结论**：
1. **`BACKUP_STICKY_IDLE_TTL = 600s`（10 分钟，主节点已恢复 `Closed` 时）**：`Command` 与 `Go` 在 10 分钟内仍保持 `83.4%–94.2%` 的高缓存复用，10 分钟后 `Command` 出现明显断崖（跌至 `64.2%`），且 10 分钟足以覆盖 Agent 跑 `cargo test` / 编译 / 人工阅读的常见停顿。
2. **`BACKUP_STICKY_DEGRADED_TTL = 1800s`（30 分钟，主节点仍处 `Open`/`HalfOpen`/并发溢出时）**：主节点未恢复期间，30 分钟内不跨备份搬家，避免 `#1` 与 `#2` 互相刷冷缓存。
3. **`PRIMARY_WARM_CACHE_TTL = 120s`（2 分钟，主节点热前缀预估窗口）**：`驭风` 超过 2 分钟后缓存命中率跌至 ~55%，因此在计算主节点流式首包预算时，仅当该会话在 **120 秒内**刚在主节点成交过，才扣减已缓存前缀长度；超过 120 秒一律按冷前缀给足物理 prefill 预算。

### 3.2 `sonnet` 上下文体量分布与冷 prefill 物理速率 → 短上下文直回阈值与首帧逃生公式

- **`sonnet` 总上下文分布（`n = 199,270`）**：`p05 = 37,900`、`p25 = 70,346`、`p50 = 100,183`、`p75 = 142,108`、`p90 = 188,987` tokens。`< 16k` 仅占 `0.22%`（Claude Code 系统提示词 + 工具定义起步即 ~38k）；`< 32k` 占 `3.18%`。
- **三节点纯冷 prefill 物理吞吐（`UncachedRead ≥ 32k`）**：
  - `驭风`（健康窗口 `n = 8,958`）：`p50 = 3,984–4,300 tok/s`，**`p10 = 2,062–2,843 tok/s`**；热缓存轮次（`UncachedRead < 16k`, `n = 85,678`）`TTFT p50 = 1.22s`、`p90 = 3.23s`、`p95 = 4.28s`。
  - `Command`（`n = 39,083`）：冷 prefill `p50 = 13,266 tok/s`（64k–256k 冷 `TTFT p50 = 5.7s`），热 `TTFT p50 = 3.53s`。
  - `Go`（`n = 62,694`）：冷 prefill `p50 = 12,295 tok/s`（64k–256k 冷 `TTFT p50 = 7.4s`），热 `TTFT p50 = 3.02s`。

**推导结论**：
1. **`MIN_BACKUP_STICKY_TOKENS = 32_000` tokens**：低于 32k 的轻量请求在健康 `驭风` 上即使全冷 prefill 也仅需 `≤ 8s`（p50），主节点恢复后无需继续黏在付费订阅上；`≥ 32k` 的主力 Agent 会话遵守 `BACKUP_STICKY_IDLE_TTL = 600s`。
2. **流式首帧逃生预算公式**：
   - 令 `effective_base_ms = max(15_000, 3.0 * anchor_warm_ttft_ms)`（夹在 `[15_000, 45_000]`，兼容未来天生首包较慢的静默推理模型；对 `驭风` `anchor_warm_ttft ≈ 1.3s`，取 `15_000ms = 15s`）。
   - 令物理 prefill 宽限 `prefill_allowance_ms = uncached_est_tokens * 1000 / 2200`（按健康 `驭风` `p10 ≈ 2,200 tok/s` 计，即每 10 万未缓存 token 给 `45.5s`）。
   - 单次流式首帧逃生上限：
     $$T_{\text{escape}} = \min\big(\text{alias\_timeout}, \; \max(50\text{s}, \text{effective\_base}), \; \text{effective\_base} + \text{prefill\_allowance}\big)$$
   - **30 天回测结果（`94,636` 条健康请求 + `12,923` 条拥塞请求）**：`base=15s, rate=2200 tok/s, cap=50s` 在健康热请求上的**误逃生率仅 `1.63%`**（全量健康请求 `2.48%`），而在拥塞期首轮即拦截 `57.2%` 的长卡顿（其余由断路器 `Open` 100% 拦截），每笔被抢救请求平均少等 **`70.3s`**。
   - **关键区分**：若某笔超大冷请求（如 `uncached_est = 150k`，`prefill_allowance = 68.2s`）在 `50s` 用户耐心上限处触发逃生，此时**尚未超过物理 prefill 时间（`elapsed < effective_base + prefill_allowance`）**——该请求本身切去 `Command`/`Go`（~6s 完成并粘住 10 分钟）保住用户体验，但**不判定主节点拥塞、不打开主节点断路器**；只有 `excess_queue = elapsed - prefill_allowance ≥ 15s` 才证明真实排队并触发断路器 `Open`。

### 3.3 解码吞吐退化拐点、在途并发拐点与拥塞持续时长 → 断路器与并发阈值

1. **`驭风` 解码 TPS 相变拐点（`n = 117,940`）**：
   - `TPS ≥ 25`（占 `75.8%`）：配对 `TTFT p50 = 1.0s–2.1s`（健康区）；
   - `TPS ∈ [15, 25)`（占 `11.2%`）：配对 `TTFT p50 = 2.5s–3.2s`（轻度共享过渡区）；
   - **`TPS < 15`**（占 `12.9%`）：配对 `TTFT p50` 从 `3.2s` 陡升至 `5.8s → 19.2s → 33.9s`，`p90` 飙至 `95s–166s`。同时 `驭风` 30 天中位 `43.2 × 0.35 = 15.1 tok/s`，绝对值与相对锚点 `0.35×` 完全吻合。
   - **近邻预测回测（120s 内下一笔请求表现）**：以 `tps < 15.0` 或 `excess_queue > 15s` 为熔断线，保留在主节点的请求下一笔 `queue_p50 = 0.65s, queue_p90 = 2.01s, TPS p50 = 48.7`；被熔断避开的区间下一笔 `queue_p90 = 109.1s, TPS p50 = 16.7`。
   - **阈值**：慢速熔断线 `effective_tps_trip = clamp(0.35 * anchor_tps, 12.0, 25.0)`（`驭风` 锚点 ≈ 43 → 15.1）；恢复线 `effective_tps_recover = max(18.0, 1.2 * effective_tps_trip)`。**下限 12.0 是绝对地板**：锚点即使被拖低，熔断线也不会跟着掉到失去意义（见 §5.2 锚点播种）。

2. **`驭风` 网关侧在途并发拐点（`n = 124,940` 到达时刻并发重建）**：
   - `in_flight = 0..2`：`TPS p50 = 77.2 → 39.7`，`TPS p10 = 39.6 → 15.3`，热 `TTFT p90 = 2.7s → 4.1s`；
   - `in_flight = 3`：`TPS p50 = 31.5`，`TPS p10 = 9.9`，全量 `TTFT p90 = 27.5s`；
   - **`in_flight ≥ 4`**：`TPS p50` 跌至 `25.3 → 14.9`，`TPS p10` 跌至 `7.9 → 4.3`，全量 `TTFT p90` 飙升至 **`35.0s → 182.2s`**。
   - **阈值**：主节点软并发上限 `PRIMARY_SOFT_INFLIGHT_CAP = 4`（无主节点热缓存的新会话在主节点 `in_flight ≥ 4` 时主动溢出到订阅候选，不触发断路器 `Open`；已在主节点有 120s 内热缓存的会话放宽至 `PRIMARY_WARM_INFLIGHT_CAP = 6`，避免自身多子代理并发把 `驭风` 挤爆）。

3. **拥塞持续时长分布（30 天共 `393` 次拥塞事件）→ `Open` 退避阶梯**：
   - `≤ 5 分钟`：**221 次（56.2%）**，`p50 = 5m`；
   - `10–20 分钟`：97 次（24.7%），`p75 = 15m`；
   - `25–60 分钟`：52 次（13.2%），`p90 = 40m`；
   - `> 60 分钟`：23 次（5.9%，最长 440 分钟）。
   - **阈值**：`OPEN_COOLDOWN_SECS = [90, 180, 300, 600]`（1.5m → 3m → 5m → 10m 封顶）。56% 的短时争抢在 1–2 次单并发试水中即可恢复；长达数小时的重度争抢迅速退避到 10 分钟一探（每小时最多 ≤6 笔单并发试水，且每笔试水有 15s 首包逃生保护，彻底取代原先每小时上百笔的重请求陪葬）。

---

## 4. 方案对比（Approaches Considered）

1. **方案一（已选定）：一体化「主节点软断路器 + 会话缓存粘性 + 串行首包逃生」**
   - 将 `split_roll` 比例分流与 `smart_route` 收敛为统一的 `Adaptive` 实时调度器：三态软断路（`Closed / Open / HalfOpen` 单并发试水）+ 会话级 KV 缓存粘性 + 候选循环内流式首帧限时门控 + 多备份打分择优。
   - *优势*：根治全部四类生产故障，状态机单一清晰，无双倍配额消耗。
2. **方案二（已淘汰）：在 `split_roll` 上打补丁（会话哈希分桶 + 100% 比例上限 + 定时清零探路）**
   - *淘汰原因*：比例随 `severity` 浮动时桶边界会话仍会横跳丢缓存；定时开闸在并发流量下会同时漏入多笔大请求再次打爆主节点；两套状态机并存冗余。
3. **方案三（已淘汰）：并发竞速对冲（Hedged Requests）**
   - *淘汰原因*：100k–500k 大上下文场景下，对冲触发即同时消耗订阅 5h 窗口配额与自建 GPU 队列算力，且使 OpenWRT 路由器在途内存翻倍。

---

## 5. 详细架构与模块设计

### 5.1 统一会话指纹与按账户热前缀账本（`llmux-server` + `llmux-core`）

1. **全入口标准化会话指纹 `ConversationKey`（单向 64-bit 哈希，零明文存储）**：
   - 优先级 1（显式会话头/字段）：请求头 `x-session-id`、`x-conversation-id`、`x-thread-id`、`x-client-session-id`、`x-session-affinity`、`session-id`；或请求体 `session_id`、`conversation_id`、`thread_id`；或 `metadata.user_id` **仅当包含会话段**（如大小写不敏感匹配 `session_` / `thread_` / `conv_`）。**裸 `user` 或不含会话标识的静态 `user_id` 不作为会话 key**，防止同一用户多终端串会话。
   - 优先级 2（标准化首轮前缀指纹，覆盖全部三类入口）：
     - `/v1/messages`：顶层 `system` + `messages` 中第一条 `role == "user"` 消息；
     - `/v1/chat/completions`：`messages` 中首条 `role ∈ {"system", "developer"}` 消息 + 首条 `role == "user"` 消息；
     - `/v1/responses`：顶层 `instructions` + `input` 数组中首条 `role == "user"` 项（若 `input` 为字符串则取该字符串）。
     - **标准化哈希**：递归哈希 JSON 结构时跳过易变控制键 `"cache_control"`（避免 Claude Code 在第 1→2 轮挪动 `cache_control` 断点时改变 `first_user_hash`）。若仅 `system` 发生微漂移而 `first_user_hash` 非零且匹配已有会话，允许回退按 `first_user_hash` 续接会话粘性（与 `cache_attr.rs` 的 `conversations` 逻辑对齐）。
2. **轻量级总输入 Token 预估 `estimate_request_tokens(&Value) -> u32`**：
   - 无需二次序列化整包 JSON：递归累加字符串字节数（跳过 base64 图片数据块，图片按固定 1,024 tokens/张估算），按经验换算 `utf8_bytes / 3.5`（ASCII/代码与中文混合均值）估算 `est_prompt_tokens`。
3. **有界热前缀与会话粘性表（进程内存，上限 4,096 条，LRU/TTL 淘汰）**：
   - **会话粘性记录 `SessionPin`**：`key = (route_alias, conv_hash)` → `{ account_id, model_hash, last_hit_at: Instant, est_tokens: u32 }`。**仅在实际成交后写入**（流式收到首个有效 SSE 帧，或非流式收到合法 2xx 响应体），绝不在请求发出前按 `planned_target` 预写。
   - **账户热前缀记录 `WarmPrefix`**：`key = (account_id, prefix_hash)` → `{ cached_tokens: u32, last_hit_at: Instant }`。流式首帧到达时先用 `est_prompt_tokens` 预更新，流结束记账（`accounting.rs`）拿到真实 `input_tokens + cache_read_input_tokens` 后精确覆写。用于计算任意候选上的 `uncached_est_tokens`。

### 5.2 两段式节点性能注册表与锚定基线（`crates/llmux-core/src/perf.rs`）

重构 `NodePerf`（键仍为 `(account_id, model)`，纯内存有界 4,096 节点）：

1. **实时两段采样**：
   - `record_first_token(account_id, model, ttft_ms, uncached_est_tokens, now)`：**流式首个有效帧到达当场调用**（不等流结束）。计算扣除物理 prefill 后的排队耗时 `excess_queue_ms = (ttft_ms - uncached_est_tokens / 2.2).max(0.0)`，更新 `fast_ttft`（30s 半衰期）、`fast_excess_queue`（30s 半衰期）；若 `uncached_est_tokens < 16_000` 且 `excess_queue_ms < 10_000`，同步更新健康锚点 `anchor_warm_ttft`（2h 半衰期）。
   - `record_decode_tps(account_id, model, tps, now)`：**流式正常完结且 `decode_ms ≥ 500 && output_tokens ≥ 8` 时调用**。更新 `fast_tps`（30s 半衰期）；仅当 `tps ≥ effective_tps_trip * 1.15` 时更新健康锚点 `anchor_tps`（2h 半衰期）——**阻断数小时争抢对健康基线的污染**。
   - **锚点播种（防重启落在拥塞中毒化锚点）**：进程启动后首次用到某节点时，用一次只读查询从 `usage_logs` 取该 `(account_id, model)` 近 7 天流式成功样本，取「按 5 分钟窗口中位数 TPS ≥ 25 且中位 TTFT ≤ 10s」的健康窗口内的 `TTFT p50` / `TPS p50` 作为初始锚点（样本 < 50 条则退回中性先验 `TTFT 3500ms / TPS 100`，且**不对该节点启用 TPS 熔断，只启用首帧逃生**）。锚点在播种之后只受上述 `≥ 1.15 × trip` 门槛更新。
   - `record_first_token_timeout(account_id, model, elapsed_ms, uncached_est_tokens, now)`：流式首帧逃生超时当场调用，将 `elapsed_ms` 折算进 `fast_ttft` / `fast_excess_queue`，使后续并发请求立刻感知排队。
2. **恶化信号输出**：
   - 提供 `node_health(account_id, model, now)`，直接返回结构化指标（`anchor_warm_ttft`, `anchor_tps`, `fast_ttft`, `fast_excess_queue`, `fast_tps`, `effective_escape_base_ms`, `effective_tps_trip`, `effective_tps_recover`）。
   - 保留 `snapshot_all` 与 `PerfNodeView` 字段向后兼容统计页 `/api/stats/perf`。

### 5.3 主节点三态软断路器与候选调度顺序（`aggregate.rs` + `smart_route.rs`）

当聚合别名开启 `adaptive_split = true` 且 `!locked` 且 `active + 1 < len` 时，每个聚合路由维护软断路器状态 `PrimaryCircuit`（与硬故障 `active` 指针正交，不改数据库 `active_idx`）：

```mermaid
stateDiagram-v2
    [*] --> Closed
    Closed --> Open: 首帧逃生超时(excess_queue≥15s)<br/>或单笔excess_queue≥25s / TPS<10<br/>或EWMA(n≥2) excess_queue≥15s / fast_tps<trip
    Open --> HalfOpen: now ≥ open_until 且有流式非粘性请求到达<br/>(发放唯一单并发试水租约，120s安全超时)
    HalfOpen --> Closed: 试水流首帧达标(excess_queue≤8s)<br/>且完结TPS≥recover(或短流<8tok首帧≤5s)
    HalfOpen --> Open: 试水流首帧逃生超时 / 硬失败 / 完结TPS<recover<br/>(consecutive_opens += 1, 退避 90→180→300→600s)
```

**请求进入时的完整调度决策树（`plan_adaptive_order`）**：

1. **检查备份会话粘性（最高优先级保缓存）**：
   - 若请求带有有效 `conv_hash`，且在 `SessionPin` 中命中某备用候选 `b > active`（`(account_id, model)` 一致），且 `b` 可用（未失效、协议匹配、非冷却、`last_status != Some(false)`），且 `est_prompt_tokens ≥ 32_000`：
   - 判断空闲间隔 `idle = now - pin.last_hit_at`：
     - 主节点处于 `Closed` 且未并发溢出时：`idle ≤ 600s`（10 分钟）则保持粘性，决策原因记 `StickyBackup`；
     - 主节点处于 `Open` / `HalfOpen` / 并发溢出时：`idle ≤ 1800s`（30 分钟）则保持粘性，决策原因记 `StickyBackup`。
   - 命中粘性时，候选尝试顺序为 `[b, 其余择优备份..., active]`（`active` 垫底兜底）。
2. **主节点软断路与并发门控（未命中备份粘性的请求）**：
   - **`Open`（冷却未到期）**：跳过主节点前置，按备份择优排 `[best_backups..., active]`，原因记 `CircuitOpen`。
   - **`Open` 冷却已到期 → 尝试申请 `HalfOpen` 单并发试水租约**：
     - 仅当 `streaming == true` 且当前无在途试水租约（`trial_lease.is_none()` 或租约已超 `120s`）时，发放唯一试水租约，顺序为 `[active, best_backups...]`，原因记 `HalfOpenTrial`；
     - 其余并发请求或非流式请求在试水未决期间仍按 `[best_backups..., active]` 走备份，原因记 `CircuitOpen`。
   - **`Closed`（主节点正常）**：
     - 读取主节点当前在途流数量 `primary_inflight` 与该会话在主节点是否有 `120s` 内热缓存 `primary_warm`：
     - 若 `(!primary_warm && primary_inflight ≥ 4)` 或 `(primary_warm && primary_inflight ≥ 6)`：主动溢出至备份 `[best_backups..., active]`（不打开断路器），原因记 `ConcurrencyOverflow`；
     - 否则走主节点 `[active, best_backups...]`，原因记 `Primary`。
3. **多备份择优打分（`best_backups` 排序）**：
   - 对 `active + 1 .. len` 中可用候选打分（越小越优）：
     $$\text{score}_i = (\text{ttft}_i + \frac{512 \times 1000}{\text{tps}_i}) \times (1 + 1.5(1 - \text{sr}_i)) \times (1 + 0.15 \min(\text{inflight}_i, 8)) \times (1 + 0.05(i - \text{active} - 1)) \times (1 + \text{jitter}(\text{conv\_hash}, i))$$
   - 无新鲜样本的备份使用中性先验（`TTFT = 3500ms, TPS = 100 tok/s`），配合 `0.05` 顺位微倾与 `0.15` 在途并发惩罚：空闲时自然优先 `#1 Command`，当 `#1` 有 2+ 并发流时自动把新溢出会话分摊并粘到 `#2 Go`。
   - `jitter`（幅度 `5%`）使用 `conv_hash`（无会话指纹时退回请求种子）驱动，保证同一会话在同分条件下也稳定落同一节点。
4. **硬保底不变量**：
   - `active` 永远保留在 `order` 队尾（绝不因软断路从 `order` 中删除）；若所有前置备份均因 429 冷却或请求失败被跳过，循环自然落回 `active` 兜底。
   - 凡因 `StickyBackup / CircuitOpen / ConcurrencyOverflow` 先走备份并成功的请求，`anchor_attempted = false`，绝不推进 3-confirm 硬降级。

### 5.4 流式首帧限时门控与无损前缀流（`crates/llmux-server/src/routes/v1/`）

1. **何时启用门控**：
   - 仅当 `streaming && agg.adaptive_split && !agg.locked` 且**当前候选不是 `order` 中最后一个潜在可用候选**时启用。最后一个候选不套 `T_escape` 短超时，保底等完常规连接/流。
2. **首帧判定口径（`await_first_stream_frame`）**：
   - 将 `execute_provider_request`（等待响应头）与从 `response.bytes_stream()` 读取首个有效帧合在同一 `tokio::time::timeout(T_escape, ...)` 预算内。
   - 对于标准 SSE 上游（Chat / Messages / Responses / Codex）：循环读取 chunk 至缓冲区（安全上限 `256 KiB`），忽略空行与 `: keep-alive` 等 SSE 注释行，直到解析出第一条非空 `data:` 载荷：
     - 若首条 `data:` 载荷即为明确上游错误事件（如 `openai_sse_event_failed` 或 Responses 的 `response.failed` / 顶层 `error`），当场按**上游失败**处理（记录 `note_candidate_failure` 并 `continue` 切下一候选，避免向客户端发出 `HTTP 200` 后立刻报错断流）！
     - 若首条 `data:` 为正常事件（含 `role`、`content`、`reasoning_content`、`tool_calls`、`message_start`、`response.created` 等任意合法帧），判定首帧到达！
   - 对于 Gemini Pro 流式分支：读取到首个非空 JSON/SSE 数据块即视为首帧到达。
3. **超时逃生动作**：
   - 若 `T_escape` 超时仍未收到首个有效帧：
     1. 丢弃 `response` 与当前候选的 `in_flight_guard`（立刻关闭上游 TCP 连接）；
     2. 调用 `perf::record_first_token_timeout`；若当前候选是 `active` 且满足排队判据（`elapsed_ms ≥ effective_base_ms + prefill_allowance_ms` 或当前持有 `HalfOpen` 试水租约），立即将 `PrimaryCircuit` 置为/续期 `Open`（**不调用 `note_candidate_failure`**，避免写 5 分钟数据库硬封禁或推进 3-confirm）；
     3. 打印 INFO 日志：`⏱️ [agg:{alias}] 候选 #{i} ({account}/{model}) 流式首包超时 ({elapsed:.1}s > 预算 {budget:.1}s, 未缓存≈{uncached_k}k) → 切换下一候选`；
     4. `continue` 进入 `order` 中下一个候选！
4. **无损字节流移交（`PrefixedByteStream`）**：
   - 首帧成功到达时：
     1. 当场记录 `ttft_ms = start.elapsed()` 至 `PerfRegistry::record_first_token`，并在 `SessionPin` 与 `WarmPrefix` 中登记实际成交的 `(hit_index, account.id, model, est_prompt_tokens)`；
     2. 若本次持有 `HalfOpen` 试水租约，把租约句柄移交给 `AggregateStreamTracker`，待流正常结束时结合完结 `TPS` 裁决 `HalfOpen → Closed` 或重新 `Open`；
     3. 将门控阶段已读出的原始 `Vec<Bytes>` 封装为 `PrefixedByteStream`（先吐完已读 `Bytes`，再透传底层 `response.bytes_stream()`），统一传入现有流式转换函数（把各流式入口的 `resp: reqwest::Response` 参数抽成轻量的 `UpstreamByteStream` 包装，转换器内部 SSE 切帧、记账、`StreamCapture` 逻辑一行不改）。

### 5.5 配置、环境变量与前端可观测性收口

1. **开关与环境变量语义**：
   - 聚合别名的 `adaptive_split = true` 即启用本设计完整实时机制（无需再额外配 `LLMUX_SMART_ROUTING=live`）。
   - 环境变量 `LLMUX_SMART_ROUTING` 仅保留显式 `off`/`shadow` 降级能力：未设置或设为 `live`/`1`/`true` 时，开启了 `adaptive_split` 的聚合别名一律走新实时调度；仅当显式设为 `shadow` 时才退回只观察不改派发（供将来调试排障）。
2. **数据库与 REST 载荷兼容**：
   - `aggregate_aliases` 表的 `adaptive_split` 与 `adaptive_max_spill_pct` 列保持不变（不改历史迁移）。后端保存接口对缺省 `adaptive_max_spill_pct` 默认填 `100`（旧客户端传 `0..=100` 均兼容接受）。
   - `/api/aggregate-aliases`、`/api/models/summary`、`/api/dashboard` 共用的 `aggregate_alias_payloads` 保留 `degraded`（映射为 `circuit != Closed`）与 `split_acc`（兼容填 `0.0`），新增 `circuit_state`（`"closed" | "open" | "half_open"`）与 `circuit_open_remaining_secs`（`u64`）。
   - `/api/models/summary` 的 `route_decisions` 扩展 `RouteDecisionReason` 枚举，清晰展示 `primary` / `sticky_backup` / `circuit_open` / `concurrency_overflow` / `half_open_trial` / `first_token_escape` / `failover` / `recovery` / `unavailable` 及中文解释串。
3. **UI 微调（`ui/src/`）**：
   - `RouteEditor.tsx`：选择「自适应（Adaptive）」策略时，移除已失效的「最大分流比例 %」滑块，改为简洁说明文案（「主候选拥塞或流式首包超时自动 100% 避让至备用候选，并按会话保持 KV 缓存粘性」）。
   - `Models` 路由状态卡片与 `stats.tsx`：展示 `circuit_state`（正常 / 避让冷却剩余秒数 / 单并发试水中）及新的决策原因标签。

---

## 6. 留给实现阶段（Builder）的工程细节

- `UpstreamByteStream` 的具体类型签名（`Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>` 或小型结构体包装 `VecDeque<Bytes> + BytesStream`），按最小改动适配 `openai.rs` 与 `anthropic.rs` 的现有流式函数。
- JSON 标准化哈希与 Token 字节估算的内部辅助函数拆分位置（建议放在 `llmux_core::smart_route` 或新子模块 `llmux_core::session_affinity`，保证无隐私明文驻留）。
- 单元测试与契约测试组织：
  - 更新 `adaptive_split_contract.rs` 与 `smart_route_contract.rs` 中依赖旧「80% 比例累加器」与「未设 env 默认 Shadow」的断言，新增完整覆盖以下场景的契约测试：
    1. **流式首帧逃生**：主候选返回 HTTP 200 头后静默超预算 → 自动断连并无损切到备份返回完整流，客户端收到完整响应且主候选进入 `Open`；
    2. **大冷前缀物理宽限**：大上下文冷请求在物理 prefill 预算内不误触发断路器；最后一个兜底候选绝不被短逃生切断；
    3. **会话缓存强粘性**：会话分流到 `#1` 后，10 分钟内即使 `#0` 已恢复，同一会话（含第 1→2 轮 `cache_control` 位置变化、跨 Chat/Messages/Responses 入口）仍稳定路由到 `#1`；闲置超 10 分钟或 `<32k` 短请求在 `#0` 恢复后回流 `#0`；静态 `user` 字段不会合并不同对话；
    4. **Half-Open 单并发试水**：冷却到期高并发请求同时到达时，仅 1 笔流式请求进入 `#0` 试水，其余仍走备份；试水成功（TPS 达标）回 `Closed`，试水慢或超时升档退避 `90→180→300→600s`；
    5. **在途并发溢出与多备份分摊**：主节点 `in_flight ≥ 4` 时新会话自动溢出备份；`#1` 高并发时新溢出会话自动分摊并粘到 `#2`；
    6. **2h 健康锚点防污染与 600s 静默防误恢复**：持续注入慢样本不拉低 `anchor_tps`，`Open` 期间无样本不会自动归健康。

---

## 7. 实现者自查：与现有机制的衔接、上线前提与作者定的调用

### 7.1 「主候选」的定义与断路器的挂靠键
- 断路器保护的是**当前 `active` 指向的候选**，状态按 **`(account_id, model)` 节点**存（不按下标存）。这样 3-confirm 硬降级 / 探活回升改变 `active` 时，不会把已经 `Open` 的状态重置掉。
- 探活仍可能在 `Open` 期间把 `active` 抬回 `#0`（探活请求很小，拥塞时也会成功）。这是无害的：`Open` 时请求顺序是 `[备份…, active]`，备份命中时 `anchor_attempted=false`，不会推进任何降级确认。**探活不得清除或缩短 `Open` 冷却**，只有 HalfOpen 试水成功才能回 `Closed`。

### 7.2 上线前提（本设计不会自动改线上配置）
- 断路器只在 `adaptive_split = true && !locked` 时生效。**`locked=1` 是硬钉**：`dispatch` 里 `last = (active+1).min(len)`，只发 `active` 一个候选，失败也不转移 —— 此状态下本设计的任何部分（断路、首帧逃生、粘性）都不会运行。
- 2026-12-24 16:2x 只读核对 `sonnet`：`active_idx=0, locked=1, adaptive_split=1, adaptive_max_spill_pct=80`（上午读到的是 `active_idx=1`，说明被手工动过）。即当前是「100% 钉死 `驭风`、无故障转移」，也是争抢期卡死最严重的形态。
- 上线后需要管理员在 UI **解锁** `sonnet`（部署不会替你做）。

### 7.3 硬失败与「慢」是两条独立通道
- `驭风` 近 30 天失败 15,074 次，其中 `Provider returned 5xx` 占 14,200 次（94%）。5xx 仍走原有 `note_candidate_failure` → 候选转移 → 3-confirm，**不进断路器**；断路器只对「慢」（首帧逃生、`excess_queue`、`tps`）负责。
- 5xx 连发导致 `active` 被降到 `#1` 时，行为退化为原有机制（请求从 `#1` 起发），探活 1 次确认即可回升，与本设计不冲突。

### 7.4 作者替实现者定的小调用（可推翻）
- **自查发现并已修正的缺口**：原稿「锚点 `n<5` 时无条件更新」会让重启时恰逢拥塞的节点把锚点钉死在慢值上，并连带把熔断线拉低到失效 → 改为 §5.2 的「历史播种 + 熔断线绝对下限 12 tok/s」。
- `in_flight` 只计 llmux 自己看见的并发。`驭风-codex`（account 65）与 `驭风`（account 63）指向同一个 `192.168.10.106:3000`，两账户并发**不合并计**；上游其他租户的争抢只能靠 TTFT/TPS 信号发现。实现时不要试图合并。
- 首帧逃生的「估计未缓存 token」依赖 `bytes/3.5` 的粗估，误差只影响宽限长短；真正判「拥塞」的 `excess_queue ≥ 15s` 在 5.4 中已与物理 prefill 宽限分离，估算偏小只会让逃生更早，偏大只会让断路器更晚打开。
- HalfOpen 试水会让**一笔真实用户请求**多承担至多一次首帧逃生预算（最长 50s）。按 `Open` 阶梯 90→180→300→600s，最坏每小时 ≤ 6 笔。作者认为可接受。
- 回滚：保存 `adaptive_split=false` 即退回原「仅 `active` 起点顺序 + 3-confirm」的最朴素故障转移，无需迁移、无需回滚二进制。
