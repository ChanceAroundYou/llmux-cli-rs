# Changelog

本项目变更日志。格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本语义遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

## [Unreleased]

### Added

- **Codex 客户端版本自动发现 / 探测 / 应用，新模型自动建别名。** 根因：codex 私有后端
  `GET /models?client_version=` 按版本过滤，旧版本回 **200 + 空数组**，而旧实现把空清单当成功
  缓存 24 小时 —— 官方发新模型、CLI 升版后，面板只剩空列表且没有任何「版本过期」信号；
  版本号还写死在 `CODEX_MODELS_CLIENT_VERSION`。现在生效版本按「手动 pin >
  自动探测通过的 `last_good_version` > 编译期兜底」解析，状态放独立的
  `codex_update_state` 单行表（迁移 0037，**不放进 `settings`** —— `GET/PUT /api/settings`
  整表回吐/合并，运行期元数据会被前端写回或被当成配置导出）。自动发现走 npm
  `@openai/codex/latest` → GitHub `releases/latest`（10s 超时、只认 `x.y.z`、拒绝
  prerelease，失败只记 `last_error` 不阻塞网关）；应用前用真实 codex 账户按新版本探测，
  清单非空才通过，且**安全门**会拦下「会让现有别名指向的模型消失」的切换（界面可强制应用）；
  通过后只失效 codex 账户的模型缓存（`updated_at=0`，不删行）并重新拉取，按 diff
  自动创建别名（默认开、每轮上限 50、同名绝不覆盖、形状与 UI `pickModel` 一致：
  `provider_id` 用账户 alias 而不是字符串 `"codex"`，否则模型列表出现重复行）。
  空的 codex 清单现在返回错误并走 5 分钟短退避，不再冻 24 小时。
  接口：`GET /api/system/codex-update`、`POST …/check`、`…/apply`、`…/aliases`、`…/reset`；
  后台循环首轮延迟 30s、之后每 6h（可配 1–168，关掉自动检查则只睡不联网）。
  界面：设置页新增「Codex 更新」分组（版本/来源徽标、立即检查、应用并刷新、三个开关、
  间隔、手动 pin、账户健康 + 重新登录、新模型勾选建别名、失效别名只报告、自动创建记录可撤销）。
  不在网关容器里安装/更新 Codex CLI —— 原生登录走设备码，不需要它。

- **`usage_estimate_accounts`：上游 usage 虚报时，下发客户端的 prompt token 改用本地估算。**
  现场（2026-11-14 直连 `192.168.10.106:3000` 实测，完全绕开 llmux）：同一条 `say hi`
  先报 10,940、几分钟后报 43,552；20,000 字符报 59,872；100,000 字符报 385,481
  （真实约 25k）。这些数字是上游自己 harness 的上下文，与转发出去的请求无关 —— 它对
  `/v1/messages/count_tokens` 却能给出正确值（20000 → 5001），所以问题只在响应体 usage。
  按它计量的客户端会立刻失准：Claude Code 的 auto-compact 阈值取
  `input + cache_read + cache_creation`，200k 窗口上刚压缩完就「又满了」，
  于是反复压缩到 thrashing（pc 节点活跃会话实测）。
  同一条会话在 llmux 侧 6 秒内的两条记录即为铁证（`usage_logs`，account 64）：
  `in=59481 read=65050 create=0` → 124,531，紧接着
  `in=43277 read=62951 create=252932` → 359,160 —— 真实 prompt 前后不可能相差 23 万。
  实现：`llmux_core::usage_estimate` 做 JSON 级 CJK 感知估算（ASCII 4 字符/token、
  非 ASCII 1 字符/token —— 早先一律 `len/4` 对中文低估约 3 倍，低估比高估危险）；
  图片/文档按 1600 token 上限计、历史 `thinking` 块与 `tool_result` 嵌套正文一并计入
  （只读 `text` 字段会把截图和工具输出算成 0）；
  `messages` 的流式与非流式、以及统一分发器的 Passthrough 命中点都会把
  `input_tokens` 换成估算值、缓存拆分归零、`output_tokens` 保留上游值。
  **落库（`usage_logs`）仍是上游原值** —— 账单和对账不能被估算污染。
  账户清单存在 `settings` 表，不是 schema 变更；`PUT /api/settings` 在同一请求里刷新
  内存快照（新登记立刻生效，不用重启）。默认空 = 原样透传，对没登记的账户零行为变化。
  流式改写按 SSE 事件边界缓冲，事件被 chunk 切开也不会吐半截 JSON。
  契约测试 `crates/llmux-server/tests/usage_estimate_contract.rs`（对照组 + 非流式 +
  流式逐项钉住，两条变异验证会红）；设置解析的单测在 `app.rs`。
  **转换路径也覆盖**（2026-11-14 补）：线上 `os` 是 chat 聚合别名，Claude Code 的
  Messages 请求走 `MessagesFromChat` 转换，只改 passthrough 等于没改（实测 `os`
  流式仍回上游 6/16000 之类的数字）。现在非流式在转换结果上改写、流式在
  `anthropic_to_openai_streaming` / `responses_to_anthropic_streaming` 的每个出站 SSE
  帧上改写，第二条契约测试钉住（含 7 字节切块的事件边界与对照组）。
  **已知边界**：客户端**不是** Anthropic Messages 形状（chat/responses ingress）时
  不改写 —— 那些客户端不按 `input + cache_read + cache_creation` 判压缩。
  转换路径的流式若上游压根不给 usage 尾块，估算值也不会凭空出现（没有 prompt 侧
  字段就无从改写），这与上游行为一致。

- **聚合候选的纯逻辑有了 core 层契约测试**（新文件
  `crates/llmux-core/tests/aggregate_candidate_contract.rs`，13 条）。此前这些判据只被
  server 层的 HTTP 契约测试**间接**覆盖，间接覆盖挡不住两类回归：库里**已有的**旧
  `candidates` JSON（建于 `via_alias` 之前）被改坏 —— 那是线上真实数据；以及排序 / 保位规则被改
  —— 它决定「哪个候选是 active、锁没锁」，错了不会报错，只会静默换线路。
  覆盖：旧 JSON 解析 + 重序列化逐字节同形、`stale_source` 绝不从库里读、引用名去重保序、
  active/locked 按候选身份（`account_id + model`）搬运（身份消失连锁一起清）、脏 old JSON /
  越界 idx / `locked=2` 都退回 `(0,0)` 不 panic、展开的 preferred 优先与 `weight DESC, id ASC`、
  `dropped` 报告、协议与超时转发、别名链解析到具体模型、三类不可路由形状、脏聚合行不崩反查。
  配套 `scripts/mutate_aggregate_helpers.py`（10 条变异，**10/10 变红**）。
  ⚠️ 变异要设计成「真会红」：ordering 那两条把插入顺序刻意排成与 weight 顺序不同，
  否则「按 weight 排」与「按建表顺序排」在测试里长得一样，去掉 `ORDER BY` 也不会红。

- **`deploy.sh` 加了永久回滚锚点 `llmux.rollback`**（新步骤 ⓪，本地 + 远程各一份）。
  存的是**执行前那一刻正在跑的**那份 binary。名字故意不用 `llmux.bak-*` —— 第 8 步的清理
  （>7 天删 + 只留最新 3 份）只认 `llmux.bak-*` / `llmux.shadow-*` 两个前缀，碰不到它；
  否则回滚窗口只有「最近 3 次部署」，出事先想到就已经过了。两处回滚提示与收尾打印都改指它。
  2026-11-07 部署实测：锚点 13,009,456 B / md5 `5b6eba18…`，与本轮上线的
  `7d46c994…` 是两个不同 binary（四处 md5 一致取证见 AGENTS §部署是否真的把新代码放上去了）。

- **聚合别名可以引用普通别名（完整转发，只允许一层）**。`POST /api/aggregate-aliases`
  的候选现在两种写法：原有的 `{"account_id":5,"model":"x"}`，以及 `{"alias":"d4"}` ——
  后者在**保存时**由 `llmux_core::aggregate::expand_alias_candidate` 展开成那条普通别名
  当前的绑定（preferred 账户在前、其余 `weight DESC, id ASC`），并把它的 `upstream_api`
  与 `first_byte_timeout_secs` 一并带到候选上，候选只多一个 `via_alias` 记来源。

  - **展开只在保存侧**：库里存的永远是具体 (账户, 模型)。`aggregate_probe`、路由、
    `active_idx` / `locked` / 3-confirm 的索引语义一个都没改 —— 选这条路的理由。
  - **只允许一层**：候选引用聚合别名（含引用自己）→ 400；引用不存在的普通别名 → 400。
  - **来源别名被删/改名 = 配置失效，不是上游坏了**：`resolve_aggregate` 里一次 `IN` 查询
    打上 `stale_source`（`serde(skip)`，不落库），dispatch 跳过该候选且**不记**
    `note_candidate_failure`、不设 `anchor_attempted` —— 否则「删一条普通别名」就能在
    几轮 3-confirm 里把聚合的主候选挤下线。跳过只进 `exhausted_status` 的**分母不进分子**：
    掺着配置失效时回 502 + 诊断串，而不是 429 让客户端按 `Retry-After` 干等一个不会自愈的配置问题。
  - **改普通别名会带动引用它的聚合**：保存时 `resync_alias_candidates` 重展开；
    删除时 `aggregates_referencing` 作废那些聚合的解析缓存（否则最长等 `HOT_CACHE_TTL`）。
    候选本身不删 —— 别名可能只是改名，或还会被建回来。
  - **超时优先级：候选自带的 > 聚合自己的**（`cand.first_byte_timeout_secs.or(agg...)`），
    「完整转发」就是这个意思。
  - **协议不一致在保存时 400**（`code=candidate_protocol_conflict`）：候选自带的 `upstream_api`
    与本聚合强制的协议不一致就拒保存，`error` 点名是哪条候选、两边各强制什么。
    此前是 `notes` 警告 + 运行时跳过；改判因为候选来自别名时用户看不见底下的协议，
    「保存成功但永远走不通」不是配置而是坑。运行时跳过保留（改普通别名的协议会经
    `resync_alias_candidates` 重展开进已存的聚合，不经过保存路由）；普通别名绑定账户
    仍不在保存时拒（2026-08 那条决定未推翻）。前端在候选行上预先拦同一种冲突。
    ✅ **不会把线上现有配置打挂**（2026-11-07 取证，方式：把生产 `accounts / model_aliases /
    aggregate_aliases` 只读快照灌进本地新建库、用同一份 release binary 真跑保存路由，出站地址
    指到 `127.0.0.1:9` —— 零外呼、零密钥副本）：生产的 7 条聚合别名（`op/of/qwv/local/ag/ok/os`）
    逐条重放保存**全部 200**，`deepseek-yf` 带 id 编辑自己也是 200 并带动聚合 `of` 重展开。
    原因是现存候选 JSON 里一个 `via_alias` / `upstream_api` 都没有（都建于本特性之前），
    而判据只看候选自己的 `upstream_api`，`None` 不参与冲突判定。
    同一轮里两条**故意造出来的**负例也照预期红：聚合强制 `chat` 而引用一条 `responses` 别名 →
    400 且点名 `candidate from alias 'respalias' forces responses`；同名别名不带 `self_id` 重放 →
    409 `名字已被别名 #291 占用`（这正是新同名规则要的创建语义，也是前端编辑态必须带上自身主键的原因）。
  - 契约测试 `crates/llmux-server/tests/aggregate_alias_candidate_contract.rs`（8 条，端到端走
    `/v1/chat/completions` + 真 mock 上游的 `/fast`、`/slow` 两条路径），
    并用 `scripts/mutate_alias_candidate.py` 做 8 条变异验证（8/8 变红，含
    「stale 跳过改成记失败」「超时优先级反过来」「删别名不作废解析缓存」「丢掉协议冲突判据」）。
    （条数取法：`grep -c '^#\[tokio::test\]\|^#\[test\]' <该文件>`；变异条数取
    `python3 -c` 读 `MUTATIONS` 长度。）

- **Codex 原生请求默认使用稳定的提示缓存 session**。此前只有请求自带
  `prompt_cache_key` 时才发送 Codex 私有头 `session_id`；Anthropic 转换请求通常没有该字段，
  使重复的规则前缀无法稳定复用同一缓存分区。现在缺省按账户生成稳定 session，显式
  `prompt_cache_key` 仍优先；`x-client-request-id` 改为每次请求单独生成。

- **OpenCode Zen 上游原生直连（`category=zen`），sidecar 退役**。
  2026-10-14 实测推翻旧前提：免费档的门是两个纯 HTTP 头
  （`User-Agent: opencode/>=1.18` + 合规降序 `ses_`），llmux 自己的
  reqwest+rustls 栈带上就 200 —— 此前记的「TLS ClientHello 指纹拦截」
  是误判（那次 curl 实验混杂了手搓的假 `ses_` 值）。
  `deploy/zen-free/` 目录已删除（git 历史可回），compose 删 `zen-free` 服务。

  - 出站伪装（`adapters`）：`ZEN_USER_AGENT` + `zen_session_id()`（降序算法，
    counter 按毫秒重置、同毫秒超 15 次等下一毫秒）+ `apply_zen_identity_headers`；
    免费档另需 `apply_zen_free_tier_body`（强制 `stream:true` + 注入 dummy
    `bash`/`read`，缺任一 →403）。
  - 非流式下游本地聚合 SSE：responses 形复用 `collect_stream`，chat 形新增
    `collect_chat_stream` + 服务端 `collect_zen_chat_response`。
  - 迁移 `0035`：`zen_free`→`zen`，sidecar 前缀 → `https://opencode.ai/zen/v1`
    （非 sidecar 的自定义地址不动，账户自配）。
  - 应用范围由 `category == "zen"` 唯一决定（`is_zen_native`），不嗅 URL；
    go 账户保持 `custom`，行为逐字不变。
  - 幽灵调用（注入的 dummy 被模型真调）透传不做过滤，客户端报错后以
    tool_result 送回，模型自己消化。

- **Codex 订阅登录改到界面里点：设备码全流程，不用开命令行**。
  账户页 codex 账户上的登录按钮 → 一次性码直接显示在对话框（可复制）+「打开授权页」
  跳 `https://auth.openai.com/codex/device` → 人在浏览器确认后界面自动变「登录完成」，
  回显邮箱 / 套餐 / 工作区 / 可加载模型数，并刷新账户与模型列表。

  - 协议实现 `crates/llmux-core/src/codex_device.rs`：`usercode` → 轮询 `deviceauth/token`
    → `oauth/token`（form）。两条硬规矩：PKCE 的 `code_verifier` 由服务端在第 2 步给出
    （我们不自己生成），**第 3 步绝不重试**（超时也可能已把一次性码消费掉）。
    实测 interval=5s、窗口 +15 分钟。
  - 会话管理 `routes/system/codex_device.rs`：只在内存（重启等于重新发起）、15 分钟窗口、
    最多 3 个待授权会话、按上游 interval 轮询（撞 429 加 5s、上限 60s）、
    连续 5 次传输失败结束、关对话框即取消。
  - 凭据边界：`device_auth_id` 只给轮询任务，API/界面只回 `user_code`；
    日志里的码只打前两位（`mask_code`，两个变异都验过会让测试变红）；
    只有 `category=codex` 的账户能登（防止把 codex 凭据写进 custom 账户）；
    缺 `refresh_token` 的凭据拒绝入库；落库后立刻用新凭据拉一次模型清单并置空缓存。
  - 生产实测（2026-11-07，账户 60）：POST → 200 + 真码 10 位 + `remaining=899s`；
    后台轮询自己把 `poll_count` 推到 2/3（403 pending 记为 Pending 而非 Failed）；
    取消 → `failed / 已取消` 且 `poll_count` 不再变；响应字段无 `device_auth_id`；
    日志那行是 `一次性码 3D********`。
    **换 token 那一步没代做** —— 必须人在浏览器输码确认，凭据真正落库那段只有测试覆盖。

### Changed

- **探活策略大改：只对失败/降级的候选发请求，越失败间隔越长**。
  原来每轮把候选表里每一个都真打一遍：已被判死的候选（下架模型、账户没配额、
  网络路径坏了）会被无限重探，结论不变，配额/日志/UI 一直在付。

  - 三态结论 `Alive / Dead / Deferred`（`aggregate_probe.rs`）：冷却没走完的候选是
    `Deferred` —— 此前它被算成「死」，喂进 `record_request_all_failed`，
    于是**一轮零请求也能攒满 3 次确认**、挪走活跃位置、把退避翻倍。
  - 评估范围改 `0..len`（原来 `active..len`）：探活终于能往回走到更优的候选，
    不再只靠「全链失败复位到 0」那条硬路径。
  - 递增冷却 `PROBE_COOLDOWN_STEPS_SECS = 5/15/30/60 min`（连败 2 次起算），
    只作用于探活侧；流量侧冷却保持平坦，`Retry-After` 不因「本机探活不顺」被拉长。
  - 信任窗口 `clamp(4 × 别名周期, 15 min, 2 h)`：已知活的候选窗口内不再 ping；
    但更新的真实流量**失败**会推翻它（最近的证据是失败，它比旧的成功更该被采信）。
  - 一轮内对 `0/408/429/5xx` 原地重试 1 次（间隔 2s）；`400/401/403/404/422` 不重试
    —— 结论一模一样，只会多花一次配额。
  - 零请求的一轮（全 Deferred 且无可信结论）不改状态机，只打 DEBUG。
  细节与判据见 `docs/probe-cooldown-policy.md`。

### Fixed

- **聚合别名的位置迁移立刻对请求侧可见**（`crates/llmux-server/src/app.rs`，2026-11-21）。
  `resolve_aggregate_cached` 的 60s 热缓存此前整份缓存 `AggregateResolution`（含运行时
  `active` / `locked`）。探活把位置抬回首选的**同一秒**，请求侧仍按缓存里迁移前的起点
  分派——生产 `os` 的形态是三轮一致的证据：`🔍 probe V migrated -> 0` 之后紧跟 3 条
  `🔀 [agg:os V=1]`，一次都没试过刚抬上去的候选；而那 3 次在旧候选上的成功又被
  `record_request_outcome` 记成反方向迁移的确认，3-confirm 把刚抬上的位置原地打回
  （18:27:04→18:27:11、18:42:15→18:42:20、18:58:09→18:58:30，每轮 5–21 秒）。
  现在缓存命中时也用内存路由的实时值刷新 `active` / `locked`（配置部分仍走缓存）。
  回归测试 `crates/llmux-server/tests/aggregate_cache_contract.rs`（2 条，已做变异验证：
  去掉刷新即两条全红）。

- **聚合别名降级后能及时回升**（`crates/llmux-core/src/aggregate.rs`，2026-11-21）。
  `record_request_outcome` 此前对「命中 active 的成功」无条件 `break_pending`，不区分方向：
  别名降级到兜底后，兜底的持续流量每几秒就把探活攒下的「回升」确认清零 —— 首选候选明明
  活着，`probe` 连续多轮报 `best V=更靠前的 index` 也回不去（生产 `os`：2026-11-21 09:45
  被 3-confirm 降级后 7 小时未回升，只有流量静默窗口能自行恢复）。现在只有**降级方向**
  （`pending_target > active`）才被 active 成功打断，回升方向保留确认，探活 3 轮（默认约
  15 分钟）即可抬回；探活明确判 active 最好时仍清零。回归测试 3 条（`aggregate.rs` 单元测试）。

- **Responses 直通流不再被记成 `truncated`**（`crates/llmux-server/src/routes/v1/openai.rs`，
  2026-11-21）。`openai_streaming_passthrough` 同时承载 `ingress == target == Responses`
  的请求，但流记账只认 Chat Completions 的 `choices` / `finish_reason` / `[DONE]`。
  Responses SSE 三者都没有：终态是 `response.completed`（codex 私有后端为
  `response.done`，撞上限时是 `response.incomplete`），usage 在 `response.usage`
  （`input_tokens` / `output_tokens`）。于是**每一条完整的 Responses 直通流**都被记成
  `truncated: finish_reason=null … empty=false`、`success=0`、token 全 0 —— 生产上
  2026-11-08 起 `gpt-6-sol` 2484 条、`gpt-6-luna` 223 条流式失败都是这个形状
  （这些失败行里 `output_tokens>0` 的为 0 条），而客户端实际完整收到了回复。
  现在按事件类型记账（`output_text` / `function_call_arguments` 的 delta 与 done、
  `output_item`、`completed` / `incomplete` / `done`），usage 同时认
  `input/output`；`empty` 改为无条件计算 —— 此前 `!truncated && …` 让它在截断流上恒为
  `false`，排障时被误读成「有内容」。回归测试：`openai.rs` 内 4 条单元测试 +
  `e2e_protocol_split.rs::a_completed_responses_stream_is_booked_as_success`
  （断言 usage 行 `success=1` 且 input/output 均 >0）。

- **Responses 直通流里的 `custom_tool_call` 不再被记成空回复**
  （`crates/llmux-server/src/routes/v1/openai.rs`，2026-11-21）。上一条修好终态识别后，
  剩下的失败换成了另一个形状：`saw_done=true empty=true`、`output_tokens>0`。生产取证
  （id 512512，2026-11-21T12:26:04Z，`gpt-6-luna`，`chunks=85`，`usage=(5788,399)`）与
  现场复现都显示流里**只有** `response.output_item.added/done` 的
  `item.type=custom_tool_call` 加 `response.custom_tool_call_input.delta/done`，
  而记账只认 `function_call` / `output_text` → `produced_nothing()` 判真 → `empty=true`。
  客户端其实完整收到了这次工具调用：失败轮次的历史是 `custom_tool_call=2, reasoning=2`，
  下一条请求变成 `custom_tool_call=3, reasoning=3`（Codex 执行后把调用与结果带回）。
  现在 output item 的任意 `*_call` 类型、`custom_tool_call_input.*`、
  `reasoning_text.*`、`refusal.*`，以及带 `encrypted_content` 的 reasoning item 都算产出；
  空的 reasoning 头仍不算。回归测试：`openai.rs`
  `a_custom_tool_call_stream_is_output_even_without_text`、
  `encrypted_reasoning_counts_as_output_but_empty_items_do_not` +
  `e2e_protocol_split.rs::a_custom_tool_call_responses_stream_is_booked_as_success`
  （断言 usage 行 `success=1` 且 input/output 均 >0）。

- **Messages 入口经 chat 上游的流式响应：思考字段、块索引与 `message_start` 形状**
  （`crates/llmux-core/src/proxy/anthropic_openai.rs`，2026-11-20）。
  现场是 `hy4-flash-free`（zen go，OpenRouter 形状）：推理文本只在 `reasoning` /
  `reasoning_details` 里，`content` 一直是空串。旧转换只认 `reasoning_content`，
  于是整条流**没有任何 content block** —— llmux 记成
  `truncated: done=true empty=true overflow=false`（当天 221 条，全部 `output_tokens=1`），
  客户端收到一个空回复。三处一起修：
  - `reasoning_text()` 统一识别三种落法（`reasoning_content` / `reasoning_details`
    的 `reasoning.text`、`reasoning.summary` / 纯字符串 `reasoning`），**只取第一个
    非空的** —— hy4 的每个 chunk 同时带 `reasoning` 与 `reasoning_details`（同一段
    文本的两份表示），照单全收会把思考重复发两遍。
  - **块索引改为按实际打开的块顺序分配**（`alloc_block`），保证从 0 起稠密。
    旧实现按「thinking=0、text=1、tools 从 2 起」推算：纯 tool_call 回合（无思考无
    文本）从 **1** 开始，0 是个洞。用官方 `@anthropic-ai/sdk` 1.11.0 实测，工具回合
    直接抛 `AnthropicError`。同类问题也影响 thinking + tool（0、2）。
  - `message_start.message` 补上 `content: []`（以及 `stop_reason` / `stop_sequence`：
    null）。SDK 把**这个对象本身**当累加器，`content_block_start` 时执行
    `snapshot.content.push(...)` —— 缺这个键时**所有** chat 上游的 Messages 流都会
    以 `Cannot read properties of undefined (reading 'push')` 失败（同日实测 `ok`、
    `local` 全部命中，不只是 hy4）。
  回归测试：`anthropic_openai.rs` 内 8 条（推理三种落法各一、null 不算输出、非流式
  thinking 块、纯工具 0 起、思考+工具 0/1、思考+文本+工具 0/1/2、`message_start`
  形状）；`anthropic_openai_contract.rs` 的 `sse_complete_tool_call_is_unaffected`
  由「工具块在 1」改为「在 0」——它原来钉的是错的索引。
- **旧日志压缩不再挂在启动路径上 —— 每次部署约 80–90s 的生产空档消掉了**
  （`crates/llmux-bin/src/main.rs`）。启动时只 `cleanup_at_startup()` 删超期的（不压缩）；
  压缩改由 `spawn_log_cleanup` 的后台循环干（启动后 20s 第一轮、之后每 6h，
  跑在 `spawn_blocking` 上）。压缩本身是 8–27s/份 的 gzip（NAS/CIFS），此前它挡在监听之前。
  - ✅ 2026-11-07 17:04 部署后重测：容器 `StartedAt=2026-11-07T09:04:06Z`，日志里
    `🚀 Server running` 打在 **17:04:06**（本地）—— **同一秒**；`compressed old log`
    那三行落在 **17:04:40 / 17:04:52 / 17:05:02**，中间还夹着真实流量（17:04:45、17:04:57 各有请求）。
    对照 14:43 那轮：`StartedAt=14:43:33` → `Server running=14:44:53`（80s）。
    判据（别引用这两个数，重测）：
    `ssh router 'docker inspect --format "{{.State.StartedAt}}" llmux'` +
    `ssh router 'docker logs --since 25m llmux 2>&1 | grep -m1 "Server running"'`，
    差值应在秒级，且 `compressed old log` 在 `Server running` **之后**。
  - 拆分后各自的判据：`remove_expired_logs(dir, retain_hours)`（`retain <= 0` 一律不删 ——
    拼错 env 不该静默删光日志）、认不出日期的文件名**跳过**而不是当「很旧」、
    删除时 `.gz` 优先但没有 `.gz` 也要删掉明文那份、压缩只看 `age_hours > 1` 且不重压已有 `.gz` 双胞胎的。
  - 测试 `main.rs` 内 `log_rotation_tests`（6 条）+ `scripts/mutate_log_rotation.py`
    （6 条变异，**6/6 变红**，含「启动路径又开始压缩」「保留期非正也照删」「认不出日期当成很旧」）。
    ⚠️ 造文件名时间戳要从 **UTC 整点**往回推（测试里把名字里的时间按 UTC 解析、`now` 取本地）：
    用本地整点造名字会让「年龄」凭空多出一个时区偏移，测试换台机器就红。

- **`deploy.sh` 的健康检查窗口 60s → 180s，且失败不再提前 `exit 1`**。2026-11-07 一次部署
  被误报成失败：轮询 60s 内三个 URL 全无 2xx，而部署本身是成功的（本地/`deploy/`/路由器/容器内
  四处 md5 全等，随后三个 URL 都回 200）。实测容器 `StartedAt=14:43:33`、日志里
  `🚀 Server running` 打在 **14:44:53** —— 应用**约 80s 才开始监听**，窗口够不到。
  副作用不止误报：失败分支的 `exit 1` 连带跳过第 7b 步的日志目录（NAS/CIFS）校验与
  第 8 步的镜像 prune / 旧备份清理。现在收尾照常执行，退出码在脚本末尾按健康结论决定，
  并在失败时直接给出「启动慢 vs 真失败」的判据命令（`docker inspect StartedAt` vs
  `docker logs | grep -m1 "Server running"`）。顺带确认的新事实：每次部署生产约 80–90s 不可用。

- **Codex `config.toml` 的编辑改用 `toml_edit` 按 section 定位**（移植上游 `fbf6713`，
  新文件 `crates/llmux-server/src/routes/system/codex_toml.rs`）。此前是
  `toml.find("model = \"")` 那一套字符串打补丁，三条都会写坏用户自己的 Codex 配置，
  每条一条契约测试（`tests/codex_toml_contract.rs`，12 条）：
  - `model` 的查找先命中 `review_model = "…"`（后者含 `model = "` 子串）；
  - 用户自己写的其它 `[model_providers.*]` 段里的同名键被改成 llmux 的值；
  - 缺失的顶层键被盲追加到文件末尾，而末尾正好是新加的 `[model_providers.llmux]` 段 ——
    `model` / `model_provider` 落进 provider 段里，Codex 读顶层读不到。
  两个刻意的取舍：解析失败（用户手写的 TOML 有语法错）一律回 `Err` 让调用方报错，
  **绝不吞错后拿空文档覆盖原文件**；段落**形状跟着用户走**（inline table 就沿用 inline table）。
  ⚠️ 别退回 `doc["model_providers"]["llmux"]["base_url"] = value(..)` 那种链式写法 ——
  实测 toml_edit 那样建出来的是 inline table，`Item::as_table()` 会是 None。

- **保存普通别名时，同名属于另一条别名会被静默改掉那一条的 target / 绑定**。
  现在回 **409 `alias_name_taken`** + `existing_id`（前端据此显示「名字已被另一条别名占用（#id）」）。
  判据：请求带 `id` = 编辑自己，不带 = 创建语义 —— 前端 `addAlias` 在编辑态必须把自身主键带上，
  否则「改自己的绑定」会被判成冲突。**普通 ↔ 聚合之间的覆盖仍走 confirm 流程**
  （`conflict: ordinary | aggregate`），与这条不是一回事。
  契约测试 `crates/llmux-server/tests/alias_conflict_contract.rs`（5 条）。

- **别名的首字节超时设置一直没显示出来**。`/api/models/aliases` 返回的字段是
  snake_case `first_byte_timeout_secs`（后端 `ModelAlias` 没有 `rename_all`），
  前端却按 `firstByteTimeoutSecs` 读 —— 永远是 `undefined`，于是列表里的超时值和
  编辑弹窗的回填都是空的。现在普通别名与聚合别名都显示**生效值**：没配显示
  `30s（默认）`（后端 `FIRST_BYTE_TIMEOUT_SECS`），配了显示实际秒数。

- **部署脚本的健康检查把成功误报成失败**。原来是 `sleep 3` 后一次性 curl，
  而 `up -d` 返回时进程还没开始监听；失败分支的 `exit 1` 又会跳过收尾的
  镜像 prune 与旧备份清理。改为轮询（每 2s 一轮、默认最多 60s，
  `HEALTH_WAIT_SECS` 可覆盖）。

- **上游连接层失败不再直接 502**。`execute_provider_request_with` 对
  `is_connect()` 的失败重试 1 次（间隔 300ms）。生产实测这类失败是
  dispatch 当秒返回 `error sending request`，紧挨着的下一笔请求就成功 ——
  是连接没建立，不是上游慢；请求根本没发出去，重试不重复计费。
  错误现在保留 `reqwest::Error` 作 source（`{:#}` 能打出成因链）。

- **Codex 空闲账户：access_token 到期后没人去刷新**。加载模型、聚合拨测、保存别名前的
  校验、手工拨测四条路径此前只 `load_creds`，不查过期也不刷新；只有真实流量那条会自刷。
  于是空闲账户到期后自我锁死：拨测 401 → 冷却 30 分钟 → 加载模型 401 → 别名不健康
  → 更没有流量 → 没有一条路径会去刷新。判据与刷新收进
  `codex_auth::ensure_fresh(pool, &account) -> Account`（到期先 `refresh_and_save`，
  返回刷新后的账户；失败原样返回，让上游 401 错得清楚），接在
  `available.rs:402`（`fetch_provider_models`）/ `aggregate_probe.rs:393` /
  `verify.rs:58` / `testing.rs:775,985`。非 codex 账户是零开销直返。

- **聚合别名锁定：硬钉 + 「一刷新就解锁」的真根因**。三处缺陷，前两轮只修了前两处：
  1. 锁只冻结「自动迁移」，单次请求失败仍会顺着候选列表往下故障转移 —— 下游看到的
     模型照样换，用户视角就是「锁没用」。现在锁定的别名只发锁定的那个候选，失败
     直接报错（`anthropic.rs` 一处 + `openai.rs` 两处）。
  2. 保存别名无条件把 `active_idx` 写回 0（改间隔/超时都会触发）、内存 entry 被清掉，
     却保留 `locked=1` —— 锁被悄悄挪到 #1。改为按候选身份（account_id+model）映射旧
     位置，映射不到才归零并明确解锁 + warn。
  3. **真正让「一刷新就解锁」的是聚合列表的三份拷贝**：`/api/aggregate-aliases`、
     `/api/models/summary`、`/api/dashboard` 各自手写了一遍 row→JSON 映射，后两份
     **根本不发 `locked`**（也少发 `first_byte_timeout_secs`，`active` 在内存无 entry
     时硬回 0）。前端页面加载走的是 summary，`!!agg.locked` 于是恒为 false，锁按钮
     一律变回「锁定」—— 库里 `locked=1` 一直好好躺着。上一轮只改了
     `/api/aggregate-aliases`，而刷新路径不经过它，所以「修了却没修好」。
     现在三份合并成 `aggregate::aggregate_alias_payloads` 一处（含库里 `active_idx`
     的回退，与 `resolve_aggregate` 的 C-A3 同一口径）。

- **`stealth/cat-jam:free` / `reflection/beam:free` 预置 `reasoning_content`，
  修复 Claude Code 自动压缩的 502**。这两个模型要求「每个历史 assistant 消息都带回
  `reasoning_content`」，而 llmux 只在入站消息带 `thinking` 块时才输出该字段；
  Claude Code 压缩时用 `context_management.clear_thinking` 清掉历史 thinking，
  出站于是缺字段、整轮 400（NAS 归档截至 2026-10-20 的日志里该报文 205 次，
  `Missing required parameter: 'messages[62].reasoning_content'`），
  聚合里其它候选也失败时对外表现为 502。
  新增 `llmux_core::reasoning_replay`：**按模型**（不按账户，同一别名还会路由到别处）
  给每条缺字段的 assistant 消息补占位串，已有原值不动；接入
  `anthropic_to_openai_request_with` 与 Chat 目标的 `build_passthrough_with_beta`。
  其他模型的出站 JSON 逐字节不变。

- **聚合别名：什么才算「该换候选」的证据**。三处判据此前都算证据，实际只有
  「真的试过锚点、真的失败」才是：被跳过的候选（退避中 / 上下文装不下 /
  `max_tokens` 超限 / 账户不存在）是**没试过**，不是失败。此前靠
  `request_side_skips` 计数挡（下面 2026-10-05 那条描述的机制），那个门已删，
  换成 `anchor_attempted` 标志 —— 三个聚合循环共用同一个判据。

  同时：3 次确认必须在**同一个窗口内连续**（`PENDING_WINDOW_SECS = 1800`；最长
  退避 600s、3 轮探活约 20 分钟，所以 30 分钟是量出来的下限），窗口判据只在
  `bump_pending` 一处（请求侧和探活侧共用同一个 pending，证据来源可以混合）；
  锚点上任何一次成功立刻打断计数。

- **手动设定的起点不再是地板，位置可以双向走**（C-A1 作废，见
  `docs/aggregate-active-lock-reasoning-sig-spec.md`）。探活改为扫全表 `0..len`
  （此前 `0..=active`）。要钉住某个位置用「锁定」，不是靠拒绝回升。
  合约测试 `a_probe_best_better_than_the_anchor_moves_position_up`。

- **迁移落库**。此前只有手动 `set` 落库，请求侧/探活侧的迁移只改内存 —— 于是
  「重启后回到 0」，而内存位置正是重启后恢复的起点。现在 `persist_active` 三处共用。

- **重启后 `locked` 和 `active` 一起从库恢复**。此前只恢复 active：内存里的锁只有
  两条路径会被写（调 lock 接口、或探活跑到那一轮时从库同步），所以重启后到探活
  第一轮之前，库里 `locked=1` 的别名在请求侧是裸的，会被照常迁移。生产撞上了：
  `of` 的锁是 10-15 设的，10-19 重启后 78 秒就 `V migrated -> 1`。三个调用点共用
  `seed_active_if_absent`（现在收 `stored_locked`）。

- **decision 日志分开写 —— 三条规则此前在线上不可分辨**。
  - 锁着的别名根本不计数，却照样打 `pending V migration (0/3)`：读日志的人会等一个
    永远不会来的第 3 次。
  - 锚点被跳过（退避 / 请求侧装不下）不是证据，此前**完全静默** —— 跳过时连 decision
    行都不打，规则有没有生效看不见。现在打 `hit N but the anchor was skipped — not evidence`。
  - 窗口过期时从头计数也是静默的，现在打一行（之前攒的次数作废）。

  正向证据（10-19 生产）：重启后 29 秒出现 `hit 4 but locked (migration frozen)`，
  而探活第一轮至少 `sleep(tick)`（≥30s）还没跑 —— 锁只能来自请求路径的播种。

- **日志 body 读取以 JSON 边界为准**。`read_body_from_local_logs` 原先凭「下一行以
  `[` + 数字 开头」判定新日志条目，于是美化过的 JSON body 里一行以 `[12,` 开头的
  数组元素会被当成条目边界，body 被截断、解析失败、回退到原文片段。现在先试当前
  body 是否已是合法 JSON；非 JSON 时最多收 100 行（安全阀，防止把整个文件吞掉）。
  测试 `log_body_reader_stops_at_json_boundaries_and_at_the_safety_valve`。

- **zen_free 退役 → `category=zen` 原生直连（推翻 0034 的钉死决定）**。
  与 codex 同一类问题、但结论相反：`opencode.ai/zen/v1` 免费档的门是两个纯
  HTTP 头（不是 TLS 指纹），llmux 原生能过 —— sidecar 下线，`ZEN_FREE_BASE`
  常量删除，`endpoint_for` 的 `zen_free` 分支删除（zen 与 custom 同形读 base_url），
  写入侧 `pin_fixed_endpoints` 只剩 codex（zen 地址账户自配），迁移 `0035` 归位
  存量行，界面 `zen_free`→`zen` 并删掉只读端点展示。

- **定向拨测与按密钥筛选统计的测试隔离**。`shared_state()` 用**具名**共享内存库
  （`file:keyid_shared?mode=memory&cache=shared`），4 个测试传同一个名字 ——
  具名内存库是进程级共享的，于是它们往同一张 `usage_logs` 里插行：不带 key_id 的
  兼容护栏（断言「2 行都在」）会读到 4/6/8 行而随机失败。实测 8 连跑 1 次红。
  每个测试改用各自的库名后 6 连跑全绿；把名字改回共用即可复现（1/8 红）。
  产品代码无问题，是测试之间互相污染。

- **Codex 账户的上游地址不再可配，协议钉死 `responses` —— 拨测打到已退役 sidecar
  的根因**。2026-10-13 生产拨测报
  `error sending request for url (http://codex-api:18080/v1/chat/completions)`，
  2–69ms 就失败；而同一别名（`op` → `gpt-6-luna`）的真实请求一直 200。

  根因不在凭据、也不在地址本身，而在**加载账户的查询漏了一列**：定向拨测那条
  `SELECT` 没取 `category`（`routes/models/testing.rs`）。而
  `row.try_get("category").ok().flatten().unwrap_or_default()` 不报错、静默给空串
  → `is_codex_native` 为假 → 拨测退回读库里遗留的 `base_url`。真实流量走
  `get_active_accounts`（查询完整）所以从来不受影响 —— 这就是「账号通、拨测不通」
  的分歧点。`codex-api` 容器 2026-10-13 已从 compose 删除，`docker ps -a` 里连
  停止态都没有，那个地址必然连接失败。

  修法分几层，缺一层都留着同一个坑：

  - **判据**：`is_codex_native` 只看 `category == "codex"`，不再因凭据为空回退遗留
    URL —— sidecar 已退役，「回退」就是去打一个不存在的容器；宁可带空 Bearer 去
    上游拿 401，错得清楚。新增 `ACCOUNT_COLUMNS` 常量收敛账户加载的列清单：漏列必须
    是**不可能**的，而不是「看起来不可能」。
  - **拨测**：`probeable` 对 codex 只探 Responses。遗留 chat 端点曾让 chat 成为候选，
    那一发正是打到 sidecar 的请求。
  - **写入 + 存量**：`pin_codex_endpoints` 在 create/update 两条路径把端点覆盖成
    `CODEX_BACKEND_BASE`、清掉 chat/messages、default=responses；迁移 `0033` 把存量行
    一并归位（此前页面照旧显示旧地址），并把绑定 codex 的 `model_aliases` /
    `aggregate_aliases` 从失效的 `/chat` 改成 `/responses`。
  - **运行时兜底**：`target_protocol` 对 codex 一律返回 Responses，放在最前，
    任何 mode（含 forced）都不例外 —— 配置写错也不再能拼出
    `…/backend-api/codex/chat/completions` 这种不存在的路径。
  - **界面**：codex 账户的端点区改为只读展示固定地址、默认协议对 codex 隐藏；
    别名弹窗在选中 codex 账户时把下游协议改为只读 `responses`。

  验证：`cargo test` 全量 447 通过；4 个新回归测试逐个反向验证（临时改回旧逻辑
  确认失败后再恢复），其中 `target_protocol` 那条覆盖 12 组 (ingress, mode) 组合。
  生产库只读副本上确认账户 60 已归位、`op` 别名 `chat → responses`、全库无任何行
  还含 `codex-api`；真实请求两种入口各打一发均 200（`Messages→responses`、
  `Chat→responses`），日志 URL 为 `https://chatgpt.com/backend-api/codex/responses`。

  > 注：`Chat` 入口的文件名是 chat、落地上游仍是 responses —— 协议转换发生在入口侧。
  > 这也是界面不再让 codex 别名选协议的原因：选了也不生效。

- **内联 `system` 折进前一条消息，不再提到最前**。引擎的 chat template 硬拒内联
  system（`System message must be at the beginning.` → 400），所以这些消息必须挪位，
  但原来的做法 —— 把所有 `role=system` 提到 prompt 最前合并 —— 会**破坏前缀缓存**。

  Claude Code 每次工具往返都追加一条内联 system 提醒（hook 输出、`<total_tokens>`
  计数器），数量逐轮 +1。提到最前等于每轮都把新文本插进整个对话之前，其后每个字节
  都位移；上游前缀缓存按 64 token 一块从第 0 块链式匹配，于是整条前缀作废 —— 实测
  12 万 token 会话命中率 **0%**，而头部稳定时是 90%+（GPU4 隔离引擎四臂对照）。

  现在把内联 system 的文本**折进它前面那条消息**，位置不动：那条消息对下一个请求
  而言逐字节相同，只有新消息被追加 = 严格扩展，缓存可复用。实测 88.1% → 92.0%，
  墙钟从 6.9→11.6s 递增变为 1.1→1.5s 稳定。

  - 顶格 system 是客户端自己的指令头，原位不动、逐字节不变 —— 单 system 的常见
    形态完全不受影响。
  - `content: null` 的纯 `tool_calls` assistant 没有文本位，且给它加文本会让提醒
    渲染在它之后那次工具调用之前 —— 跳过它继续往前找。
  - parts 数组只加 `{type:"text"}` 部件：引擎对数组里的裸字符串回
    `message content parts must contain a string type`（400，已实测）。

  验证（部署后真机）：`POST /llmux/v1/chat/completions`（别名 `qwv`，上游阿里百炼
  `qwen3.8-2.4t-a95b`）发一条 system 夹在中间的 4 消息序列，HTTP 200，模型回复里
  体现了该 system 的指令。⚠️ 这条只能证明折叠路径在线上可用、上游接受；它区分不了
  「折进前一条」与旧的「提到最前」（两种都 200），折叠语义本身由单测钉死。

- **Anthropic 请求顶层 `system` 里的 `x-anthropic-billing-header` 块不再转发上游**。
  Anthropic SDK 会往 `system` 数组开头塞一个文本块
  `x-anthropic-billing-header: cc_version=2.1.283.f99; cc_entrypoint=sdk-go;`，
  取值编码客户端构建号，**随 CLI 版本变化**。它落在 prompt 第 0 个 token，值一变，
  支持 KV 前缀缓存的上游整段对话都命中不了 —— 每一轮都从零 prefill（实测 22 万
  token 的会话因此 TTFT 37s）。该块对模型没有任何信息量，现在
  `anthropic_to_openai_request` 里整块丢弃，其余 system 块原样保留；字符串形式的
  `system` 不受影响。

  验证：删除后经本机 NInfer 发两轮同前缀请求，第二轮
  `cache_read_input_tokens=77`，前缀复用正常。

- **请求侧原因导致的降级不再累积成「迁移」**。这是上一条只治了一半的地方。

  上一条把请求侧拒绝从「候选失败」里摘了出去，但迁移**根本不是失败计数驱动的** ——
  `record_request_outcome` 的判据是「请求最终在**哪个**候选上成功」：只要连续 3 次
  落在下游候选上就迁移。于是大请求虽然没记 ling-3.1 失败，它仍然落到 deepseek
  并成功，3 次之后照样把别名切走。生产实测复现：

  ```
  19:11:41  请求侧拒绝 → 豁免，不记失败 → 试 deepseek（成功）   ← 第 1 次落到下游
  19:12:08  请求侧拒绝 → 豁免，不记失败 → 试 deepseek（成功）   ← 第 2 次
  19:12:33  请求侧拒绝 → 豁免，不记失败 → 试 deepseek（成功）   ← 第 3 次
  19:12:38  V migrated -> 1 (after 3-confirm)                  ← 仍然迁走了
  ```

  三条豁免日志齐全、一条「failed」都没有，迁移照旧发生。

  当时：聚合循环里新增 `request_side_skips` 计数。本次请求若含有请求侧跳过，
  成功落在下游时只调 `note_candidate_success`（记成功、**不推进** 3-confirm），
  不走 `record_request_outcome`。「下游更好」的证据必须来自候选本身的健康度，
  不能来自「主候选装不下这一个请求」。

  ⚠️ **2026-10-19 这条被更干净的判据取代**：那个门要数「本次请求里有没有跳过」，
  而真正需要知道的只有一件事 —— 锚点有没有被真的试过。改成 `anchor_attempted` 标志后
  门删了（三个聚合循环各自一个标志，判据在 decision 块一处）。见上面第一条。

- **「上下文装不下」不再被当成候选故障**。上游回「输入比上下文窗口长」时，
  原先和真正的故障一样调 `note_candidate_failure` → 连续 3 次触发 3-confirm
  迁移，把候选挤下线。但这不是候选不健康，是**请求侧**的问题：那个候选还能
  服务其余所有请求。

  2026-10-05 生产实测：`os` 主力是 262K 的 `ling-3.1-flash:free`，13.1% 的请求
  输入超过 262K（481K–485K），每条都先让它 400。更糟的是**自锁**：大请求 →
  ling-3.1 装不下 → 3-confirm 迁移到 deepseek → 别名开始报 1M → 客户端认为
  还有余量、不再压缩 → 大请求继续来，免费候选永远回不来。

  现在：新增 `is_request_side_rejection`（= 上下文超限 **或** `max_tokens` 超限），
  命中时**跳过该候选去试更大的，但不记失败**。
  全部候选都装不下时，把这个 400 原样回给调用方（那才是它需要知道的）。
  判据只认明确措辞（`longer than the model` / `context_length_exceeded` /
  `maximum context length` / `prompt is too long` …）—— 宁可漏判也不能误判，
  误判会把真正的故障吞掉、让坏候选永远不被迁移走。

  `max_tokens` 那一半同样实测到了：容器重启后内存里的上限学习被清空，第一次
  请求又吃一个学习 400，紧接着两次真 429 —— 三次凑满 3-confirm，把健康的免费
  主力迁走，之后 6 次请求全走付费。

- **聚合别名报的 `context_length` 改为「配置的主候选」而非运行时迁移到的那个**。
  激活下标是**健康度驱动的临时切换**，让它决定对外窗口会随一次故障转移跳变。
  实测：`os` 在 V=1 时报 1000000（deepseek），而主力 `ling-3.1-flash:free`
  只有 262144 —— 读该字段的客户端据此不压缩。窗口是「这个别名被设计成多大」，
  应当稳定。现在恒取 `candidates[0]`。

  > 注：`AggregateRouter` 里跟随激活候选的那套数据仍在（`snapshot_actives`），
  > 只是不再参与对外报值。

- **`max_tokens` 超上游上限时整轮 400：新增按上游实际上限的收敛**。2026-10-05
  把 `os` 主力换成免费的 `inclusionai/ling-3.1-flash:free` 后，**实测 6 次尝试
  全部 400，免费模型一次都没接住**：

  ```text
  max_tokens (current value: 65536) must be between 0 and 32768
  ```

  客户端（Claude Code / hermes）固定发 `max_tokens: 65536` —— space-bunny 时代它是
  1M 上下文，这个值从来没问题，所以客户端配置从未改过。后果是**每个请求都先白付
  一次必败的往返、再降级到付费模型**：免费层形同虚设、预算一分没省、还多烧一次
  上游调用；而且路由器每 300s 重新探测候选 0，这个 400 会一直重复（实测同期 282
  次请求全部落在付费模型上）。

  - 新增 `llmux-core::max_tokens`，与 `reasoning_effort` **完全同构**：上游拒绝 →
    解析出它的上限 → 记住 → 下次收敛过去。收敛**只向下**（`max_tokens` 的语义是
    「最多给这么多」，收到上游上限是安全的）；客户端要得更少时不动它。
  - 解析只认几种明确措辞（`between X and N` / `> N` / `less than or equal to N` /
    `at most N` / `maximum ... N`），且数值必须落在 `[128, 16M]` ——
    **认不出就什么都不做**：把上限记小了会静默截断正常回复，那比多打一次 400 糟得多。
    多个上游服务同一模型时取**最小**已知上限。
  - 不落盘：上限是上游的固有属性，重启后重新学一次，代价只是每个模型一次 400，
    不值得为它加表加迁移。
  - 收敛点放在 `build_passthrough_with_beta`（唯一携带 `max_tokens` 的构建路径；
    类型化构建器根本不发这个字段），另加 5 处手工构造请求的转换路径。
    学习点复用既有的 7 处 `effort.record_rejection` 调用。
  - 6 条单测覆盖实测报文与常见措辞；核心那条经变异验证（关掉收敛即红）。
  - ⚠️ 已知范围：Gemini **原生**形状的 body 用 `generationConfig.maxOutputTokens`，
    不在本次收敛范围内（该路径的 body 不含 `max_tokens`）。

- **推理字段名不止一个 —— 只认 `reasoning` 会把推理回合记成失败**（「空响应
  判据」那条的后续修复，部署后 20 分钟内由生产日志发现）。那条把「流有没有产出
  内容」改成直接看载荷，但对推理内容只检查了 `reasoning` 一个字段名。实测
  agnes-3.0-flash 的整条回合只有 **`reasoning_content`**（该流出现 338 次，
  `reasoning` 0 次），于是 `usage=(4926,4096)`、`finish_reason="length"` 的
  一次正常 4096-token 生成被记成 `empty=true` 的假失败。

  改为一张 `REASONING_FIELDS` 列表覆盖三个真实在用的名字：`reasoning`
  （DeepSeek/Console Go）、`reasoning_content`（agnes/Qwen 系）、
  `reasoning_details`（数组形态，hermes）。**列表是穷举出来的、不是猜的**：
  对库里全部 174,944 个 delta/message 对象做字段统计，只存在 6 个键
  （`content` / `role` / `reasoning` / `reasoning_details` / `tool_calls` /
  `reasoning_content`），推理类就这三个。空值（`""`、`[]`、空白串）仍不算产出，
  以免真的空响应漏判。两条测试经变异验证（只留 `reasoning` → 双双变红）。

- **余额不足类错误此前从未触发过任何冷却**，根因是入口被状态码挡在门外。
  `is_quota_exhausted` 早就把「余额 / insufficient / billing」算作配额类，但所有
  调用点长这样：

  ```rust
  if is_retryable_status(status) {              // 400 不在里面
      if status == 429 { note_rate_limit(...) }  // ← 只有 429 进得来
  }
  ```

  而余额不足在实践中以 **400 / 402** 为主：14 天里 478 次 HTTP 400、108 次 402，
  而 429 只有 112 次。实测 api123 / `gpt-5.6-luna` 的
  `consecutive_quota_failures` 一直是 **0**、`traffic_suspended_until` 一直是 **0**
  —— 配额路径从未被触发，重试间隔 p50 仅 **4s**。对照组 `gpt-5.6-terra`（真返回 429）
  198 次失败但冷却正常：机制没坏，**是入口漏了**。

  - 新增 `note_upstream_throttle`：**先看正文、再看状态码**，400/402/429 一视同仁。
    7 个调用点（openai ×4、anthropic ×2、gemini ×1）统一改走它。
  - 新增 `FailureKind::PaymentRequired` + `is_payment_required`：余额类挂起
    **24h**（由 `suspend_secs_for` 分派），配额类仍是 30 分钟。余额不会在 30 分钟后
    自己长回来，而短冷却会被一次次续期、期间真实流量照打。到期后由后台探活先探
    一次，不通就再续；充值后第一次跑通即由既有 `clear_suspension` 自动恢复。
  - ⚠️ 判定刻意要求「钱」的词 **与** 一个否定式说法同时出现（`余额不足` /
    `insufficient` / `recharge`）。只用 `contains` 会把参数错误里的
    `billing address is required` 误判成余额不足，**把一个能用的模型挂起 24 小时**
    —— 代价远大于多打几次请求。该场景已用测试钉死，并经变异验证
    （把 `billing` 改成无条件匹配 → 测试变红）。

- **上游流不再全量缓冲**：新增 `helpers::StreamCapture`，保留**头部 + 尾部**，
  中间丢弃。此前每条在途流都持有一份完整副本，而实测未截断的上游响应
  p50=6KB、p90=87KB、**p99=615KB、max=1.2MB**（4998 条流）—— 容器 RSS 因此是
  386MiB，而 CLAUDE.md 记的稳态是 18MiB（这不是泄漏：20 秒两次采样纹丝不动）。
  头尾各留是有理由的：头给详情页与 `smart_truncate_body`，尾保住**结束符与最终
  usage** —— 上一条修复（去重吞掉记账）之所以只能靠现网日志才查得出来，正是因为
  DB 里的 body 被砍到只剩头，尾部证据全没了。超限时中段确实丢失，`RUST_LOG=trace`
  也补不回来，但那本来就是异常大流。

- **截断标记里的换行会让 JSON 变成非法**。`smart_truncate_body` 的标记原本是
  `\n…[truncated N chars, kept head]…\n`，插进 JSON 字符串**之间**时那对 `\n`
  就是裸控制字符 —— 实测库里 id=169551 就是这样
  （`Invalid control character at: char 15964`；155 个 JSON 形态 body 里唯一一条，
  因为它需要恰好切在换行邻接处）。切点本身合法（`scan_json_cut_points` 保证了），
  坏的是标记。改为单行标记。

- **`is_known_free` 不再用子串匹配**：删掉 `contains("-free-")`，只认后缀
  （`-free` / `:free`）与显式名单。原先任何**中间**含 `-free-` 的付费模型名都会被
  判成免费，`refresh_all` 随即给它写一行全 0 的 `upstream_prices` —— 静默少计费。
  2026-10-05 核对库里 32 个真实模型名：后缀 + 名单命中 5 个、误判 0 个，
  收紧不会让任何在用的免费模型漏判。

- **价目抓取补上行数骤降兜底**：`html.rs` 的模块注释一直声称上层有「行数骤降即判
  失败」，grep 全树其实**并不存在**。页面改版时手写解析器会安静地返回空/残缺，
  `Ok` 里与「正常但模型少了」无法区分，于是价格**静默过期且无告警**。现在：抓到
  0 条永远判失败；较上次成功抓到一半以下也判失败；状态只放在单次刷新的局部
  `HashMap` 里，**不写库、不加列、不加迁移**。它不会写坏已有行（未匹配上的模型只是
  skip，不会被写成 0），挡的是「拿残缺价目去刷新」与「静默过期」。

- **转发策略不再吞掉记账：被丢弃的重复终止事件，其 `usage` 仍被记录**。这是
  `98e0621`（丢弃重复 `finish_reason: "tool_calls"`）引入的回归：那个循环改成
  「先判转发、`continue` 跳过记账」，而 `space-bunny-alpha` 恰恰把 `usage` 挂在
  **第二个**（被丢弃的）终止事件上，于是每条这样的流都被记成 0/0 token 并顺带
  判成 `truncated`。

  2026-10-05 生产日志实测（无需改动代码即可观测，见下方那条 INFO）：387 条透传流
  中 **150 条** `usage=(0,0)`，同期「丢弃重复终止事件」**149 次** —— 一一对应。

  - 抽出 `StreamAccounting` + `observe_event`：观测是**纯函数**，只更新状态，
    不参与控制流；`observe_and_should_forward` 是唯一调用点，先记账再判转发。
    这样「新增一个转发过滤器顺手弄瞎记账」这个失效模式**结构上不可能再发生**。
  - 顺带修好 EOF drain 与尾部残片两处的记账：原先 `last_usage` 会被一个
    `if u.is_object()` 门卡住、尾部残片还漏了 `last_finish` 的 null 分支。
  - 新增 3 条合约测试，用**生产实测形状**（双终止事件 + `usage` 挂在第二个）钉死
    「被客户端看到的过滤，不等于被记账的过滤」。其中一条经变异验证：把记账挪回
    转发判断之后即红。

  ⚠️ 只有 `openai_streaming_passthrough` 一条路径受影响（anthropic 路径的 token
  来自 `converter.usage_tokens()`，不过 SSE 解析，且没有去重门）。


---

> **历史条目已归档**：2026-10-12 及更早的条目（原 `### Added` ChatGPT 订阅用量展示起，
> 至 `### 部署记录（2026-08-19）`）已移至
> [`docs/archive/CHANGELOG-2026-08_to_2026-10.md`](docs/archive/CHANGELOG-2026-08_to_2026-10.md)，
> 条目逐字保留、未删除。本文上方 L667 提到的「下方那条 INFO」
> （`openai.rs` 汇总行 DEBUG→INFO）即在该归档文件的 `### Changed` 段内。
