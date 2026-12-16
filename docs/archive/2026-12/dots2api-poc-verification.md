# dots2api (yelixir) 端到端验证报告

**日期**：2026-12-14  
**状态**：✅ **端到端成功**  
**最后更新**：2026-12-14 20:04

## 配置总结

### 1. dots2api 部署
- **位置**：本机（xiaokubao 工作站）`127.0.0.1:3010`
- **数据目录**：`/home/xiaokubao/projects/dots2api-data/`
- **版本**：yelixir-dev/dots2api (TypeScript, Bun 1.4.5)
- **API key**：`d2a_187WL5orHUO39YHK-RL4MGJZLLnxK1mmovXbmSfcOqA`
- **状态**：服务运行中（PID 3373433），已连接 ChatGPT Dot（OAuth 设备码登录完成）

### 2. nginx 反代（home.xiaokubao.space）
- **路径**：`https://home.xiaokubao.space/openai_dot/`
- **配置**：`/home/xiaokubao/docker/nginx/conf.d/home/openai-dot.conf`
- **改动**：
  - 端口从 8788 改为 3010（指向 yelixir dots2api）
  - 添加 `proxy_set_header Host 127.0.0.1:3010;`（绕过 dots2api 的 loopback 检查）
- **状态**：nginx 已重载，路径可达

### 3. 生产 llmux（路由器 192.168.1.2）
- **账户 75**：
  - base_url: `https://home.xiaokubao.space/openai_dot/v1`
  - provider_id: `openai`
  - category: `custom`
  - api_key: dots2api key（加密存储）
- **别名（当前）**：2026-12-14 18:30 起 `dot`(349) 已被删，实例只保留 `gpt-6.2-astra`(**id=358**)：
  - account_ids: `[75]`、target_model: `dots-agent`、upstream_api: `chat`、first_byte_timeout_secs: **120**
  - ⚠️ `dot` 别名已不存在 —— 仍用 `model:"dot"` 的客户端会路由失败，必须改成 `gpt-6.2-astra`
  - 这些改动是用户在本机 llmux Web UI 里做的（日志里 `POST/DELETE /api/models/aliases` **不带** `/llmux` 前缀，来自前端），不是外部脚本；id 354→358 的漂移就是「删了重建」的结果

## 故障排除与修复（2026-12-14）

### 症状
所有 dot 请求失败：`Provider returned 502 Bad Gateway: {"error":{"message":"Dot rejected the request (HTTP 400).","code":"upstream_unconfirmed"}}`

### 根本原因
**llmux 别名配置被外部改动**：
1. alias `dot` (id=349) 的 `account_ids` 被清空（变为 `null`）—— 使 llmux 无法路由到 account 75
2. `first_byte_timeout_secs` 被改为 120（之前是 60）
3. 存在重复别名 `gpt-6.2-astra` (id=354) 的 `target_model` 指向 `"dot"`（指向别名而非模型）

### 诊断步骤
1. 检查 llmux 日志（`docker logs llmux --since 15m`）：发现大量 502，但主要是驭风-codex 的 context window 错误
2. 查询 llmux API 确认 alias 配置：发现 `account_ids: null`，timeout=120
3. 验证 dots2api 本身：直接调用本地 :3010 成功（35.7s），确认上游服务健康

### 修复步骤
```bash
# 1. 删除重复别名
ssh router python3 -c "..." # DELETE /api/models/aliases/354

# 2. 恢复 alias 349 配置（POST 方法，带 id 字段）
{
  'alias': 'dot',
  'target_model': 'dots-agent',
  'id': 349,
  'account_ids': [75],
  'first_byte_timeout_secs': 60,
  'upstream_api': 'chat'
}
```

### 修复后验证
- ✅ 基线聊天：25.7s，返回 "PONG"
- ✅ 工具调用：47.3s，返回正确的 `tool_calls`（get_time → Tokyo）

## 端到端测试结果

### ✅ 基线聊天（非流式）
```bash
curl http://127.0.0.1:25977/llmux/v1/chat/completions \
  -H "Authorization: Bearer sk-llmux-4a83ca82865c32d173ae2a1a2e60dcd8" \
  -d '{"model":"dot","messages":[{"role":"user","content":"Reply with one word: PONG"}]}'
```
**结果**：HTTP 200，29.6s，返回 `"PONG"`

### ✅ 工具调用（关键测试）
```bash
curl http://127.0.0.1:25977/llmux/v1/chat/completions \
  -H "Authorization: Bearer sk-llmux-4a83ca82865c32d173ae2a1a2e60dcd8" \
  -d '{
    "model":"dot",
    "messages":[{"role":"user","content":"What is the current time in Tokyo? Use the get_time tool."}],
    "tools":[{"type":"function","function":{"name":"get_time","description":"Return the current time in a given city.","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}],
    "tool_choice":"auto"
  }'
```
**结果**：HTTP 200，**57.5s**，返回正确的 `tool_calls`：
```json
{
  "finish_reason": "tool_calls",
  "message": {
    "tool_calls": [{
      "id": "call_796c2e5e86d04706a64dfe4266af90c1",
      "function": {
        "name": "get_time",
        "arguments": "{\"city\":\"Tokyo\"}"
      }
    }]
  }
}
```

## 技术机制

### dots2api 工具调用桥（提示词 JSON 信封）
1. **客户端**发送 OpenAI 格式请求（含 `tools` 数组）
2. **dots2api** 将完整对话历史 + 工具 schema + 严格信封指令序列化为单个 prompt，明确要求 Dot：
   - "这是给外部编码助手的结构化数据写作任务"
   - "你自己不要跑工具/浏览/读写文件，只输出 `{content, tool_calls}` JSON"
3. **Dot**（GPT-6 Astra）返回 JSON，dots2api 用 zod **严格校验**：
   - 工具名必须已声明
   - `tool_choice` 必须被遵守
   - 并行调用限制
   - 参数类型必须匹配
   - 任何不符 → 502，不重试
4. **校验通过**后生成真实 `call_*` ID，返回标准 OpenAI `tool_calls` + `finish_reason: "tool_calls"`
5. **客户端**执行工具，结果以 `role: "tool"` 在下一轮请求带回，循环成立

### 为什么需要 60s 超时
- dots2api 每轮工具调用 = 一次完整 Dot agent 运行（30-60s）
- 默认 llmux 首字节超时 30s 不够
- 基线聊天 29.6s（勉强过）
- 工具调用 57.5s（需要 60s）

## 限制与风险

### 已知限制
1. **延迟**：每轮 30-60s（Dot agent 运行时间），不适合实时聊天或快速迭代
2. **无真流式**：整回合跑完才一次性返回（`X-Dots2api-Streaming: buffered`）
3. **无 usage 计量**：token 计数恒为 0（`usage: "unknown"`）
4. **上下文窗口**：标称 272k，但整段历史每轮重新序列化进 prompt，长会话会撞顶
5. **配额未验证**：作者称"Dot 聊天据说不计入 ChatGPT 限额，但 deep-work 限额存在"；JSON 桥刻意把每轮约束成"只写 JSON 的聊天"以避开 deep-work，但这只是 prompt 约束，Dot 若真去浏览/操作云电脑即产生 deep work 与副作用

### 风险
1. **非官方路径**：走未公开 `wss://codex-cloud-backend.chatgpt.com`（Codex 客户端头 + 真实 OAuth token），OpenAI 随时可改可封
2. **个人项目**：★2，最后 push 2026-11-11，测试用 fixtures（不打真 Dot），作者真实账号测试样本小（3/3 工具往返）
3. **无用户分离/限速/计费**：仅个人使用

## 使用方式

### Claude Code 接入
1. **环境变量**：
   ```bash
   export ANTHROPIC_BASE_URL=http://192.168.1.2:25977/llmux
   export ANTHROPIC_API_KEY=sk-llmux-4a83ca82865c32d173ae2a1a2e60dcd8
   ```
2. **模型名**：`dot`（llmux 别名）
3. **限制**：每次工具调用 30-60s，适合批量任务、自动化、agent-to-agent 委托，不适合交互式编码

### 直接 API 调用
```bash
curl http://192.168.1.2:25977/llmux/v1/chat/completions \
  -H "Authorization: Bearer sk-llmux-4a83ca82865c32d173ae2a1a2e60dcd8" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "dot",
    "messages": [...],
    "tools": [...]
  }'
```

## 对比：llmux Codex 原生路径

| 维度 | dots2api (Dot) | llmux Codex 原生 |
|---|---|---|
| **工具调用** | ✅ 提示词 JSON 桥 | ✅ 原生 function calling |
| **延迟** | 30-60s/轮 | 2-10s/轮（真实流式） |
| **流式** | ❌ buffered | ✅ 真 SSE 流 |
| **usage 计量** | ❌ 0 | ✅ 真实 token 计数 |
| **稳定性** | ⚠️ 非官方路径，随时可封 | ✅ 官方 API（chatgpt.com/backend-api/codex） |
| **配额** | ❓ Dot 聊天/深度工作限额未验证 | ✅ Codex 订阅额度明确 |
| **适用场景** | 批量任务、agent 委托、"无限 Astra"实验 | 交互式编码、实时聊天、生产依赖 |

## 结论

**dots2api (yelixir) 是唯一能接 agent 工具循环的 Dot 项目**，端到端验证通过。但：
- **延迟高**（30-60s/轮），不适合交互式编码
- **路径非官方**，OpenAI 随时可改可封
- **配额未验证**，"无限 Astra"的说法没有官方保证

**推荐用途**：批量任务、自动化脚本、agent-to-agent 委托、实验性项目。**不推荐**：交互式编码、生产依赖、实时聊天。

**生产替代方案**：llmux Codex 原生路径（已在线、工具调用完整、真实流式、官方 API），适合 Claude Code 等编码 agent。

## 真正的根因：单条消息 ~98KB 上限（2026-12-14 第二轮实测）

**症状**：`Provider returned 502 Bad Gateway: {"error":{"message":"Dot rejected the request (HTTP 400).","code":"upstream_unconfirmed"}}`。看似「时好时坏」——短请求成功、长请求 502。

**根因不是配置、不是网络、不是 llmux**：dots2api 把「整段对话 + 工具 schema」序列化成一个 `prompt`，通过
`POST /backend-api/messaging/rooms/{roomId}/messages`（`src/providers/dots.ts` 的 `run()`）作为**单条消息**发给 Dot。
Dot 后端对单条消息正文有硬性大小上限，超过即回 **HTTP 400**（不带可用正文明细）。dots2api 在 `dots.ts:103` 把它包成
`Dot rejected the request (HTTP 400)`，job 落 `status=unknown`，`api.ts:164` 再包成 `upstream_unconfirmed` 502。
llmux 与 nginx 只是把这条 502 透传下去，**从不自己产生 400**。

**实测阈值（直打 `127.0.0.1:3010/v1/chat/completions`，单一变量：只改 user 消息正文长度）**：

| 请求 body | 结果 |
|---|---|
| 40 KB / 80 KB / 90 KB / 95 KB / **97.7 KB** | HTTP 200（正常回 PONG，30–40 s） |
| **99.7 KB** / 100 KB / 110 KB / 130 KB / 150 KB | HTTP 502 `Dot rejected the request (HTTP 400)`（8–13 s 即失败） |

- 阈值落在 **97.7 KB 通过 / 99.7 KB 失败**之间，即 body（≈ 序列化后的 prompt）上限约 **98 KB ≈ 24k token**（英文文本口径）。
- 与时间无关：同样的 150 KB 请求在「非高峰」时段也只是立刻 400；「恢复」只是恰好来了条 <98KB 的请求。
- 生产佐证：`dots2api.sqlite` 的 `jobs` 表里 **24 条成功 prompt 全 ≤41KB（p50 2.3KB）**，**49 条失败 prompt 全 ≈146.7KB**；
  截图（3）里 18:14–18:15 那一串 `gpt-6.2-astra / dots-agent` 行，正是 Claude Code 对同一条超大请求每 ~4–5 s 重试一次的失败簇。
  Claude Code 每轮都重发完整历史，所以**会话一旦序列化后越过 ~98KB（约 24k token 上下文），后续每一轮都必然 400**——表现为「聊着聊着就全挂」。

**这是 dots2api「整段历史压进一条消息」的设计撞上 Dot 单消息上限的固有限制，llmux 侧无法修复**。两种缓解：① 用法上缩短会话/及时压缩、精简系统提示与工具数；② dots2api 侧超限截断（**已实现，见下节 `b08ba6e`**，代价是丢部分旧上下文）。

**复现取法**（本机直打 dots2api，零外呼 llmux）：
`KEY=$(cat /home/xiaokubao/projects/dots2api-data/api-key.txt)`，构造 `{"model":"dots-agent","messages":[{"role":"user","content":"...<pad>..."}],"tools":[...]}`，
把 body 分别调到 ~97KB 与 ~100KB，POST `http://127.0.0.1:3010/v1/chat/completions`（`Host: 127.0.0.1:3010`、`Authorization: Bearer $KEY`），对比 200 与 502。

## 兜底：超限截断（2026-12-14 已实现，dots2api `b08ba6e`）

dots2api 在把 prompt 作为单条消息 POST 之前，用 `fitPrompt()` 把它压到 `DOTS_MAX_PROMPT_BYTES`（默认 **90 KiB**，留 ~8KB 余量低于 98KB 实测上限；可用环境变量覆盖）：

- **策略**：先按「保留开头 system/developer 消息 + 从尾部回填最近的对话轮次」丢弃最旧的消息，**始终保留最后一条（当前任务）**；若单条消息本身就超限，再保留它的**尾部文本**。删除/截断发生时插入一条 `[dots2api] … truncated …` 提示，让 Dot 知道历史不全。
- **工具不丢**：只裁 `messages`，`tools` / `tool_choice` / `response_schema` 原样保留，所以返回的工具调用仍能通过 `parseRemoteAssistant` 校验。
- **纯文本模式**（无工具）保留尾部。

**验证（直打 :3010 与经生产 llmux 两条路径）**：
- 原会 400 的单条 146KB 请求 → 现在 **200**（35.6s）。
- 167KB / 112 条消息 + Bash 工具 → **200，finish=tool_calls**，返回 `Bash {"command":"ls -la"}`；把工具结果回灌后再要 DONE → **200，finish=stop，content=DONE**（工具往返通）。
- 经生产 llmux（别名 `gpt-6.2-astra` → account 75）发 136.7KB / 92 条消息 → **200，tool_call Bash**（111.8s）。

**剩余风险 / 权衡**：
- 丢的是**最旧的上下文**，Dot 不再知道早期对话；需长期全量记忆的任务会答偏——这是用上下文换可用性的取舍。
- 大 prompt 即使截到 90KB，Dot 单轮仍可能跑 **60–110s+**，逼近别名 `first_byte_timeout_secs`（当前 120s）。若某次超 120s，llmux 会以「Upstream sent no response headers within 120s」502（与本次 400 不同）。压小系统提示/工具数能同时降耗时。
- 若单条 system 提示自身就 >90KB（极端场景），截断拿不掉它，仍可能 400。

**用法层面缓解（与截断叠加，强烈建议）**：Claude Code 这类每轮重发全历史的客户端，**越早压缩会话越好**；保持系统提示与工具 schema 精简（工具越少、描述越短，序列化越小）；长任务拆成多个短会话；避免把超大文件整段贴进对话。

## 原生吸收进 llmux（2026-12-15 已完成退役）

dots2api 的核心逻辑已移植进 llmux，成为与 codex/zen/gemini-pro 并列的原生上游类别 `category=dots`，3010 服务与 `/openai_dot/` 入口退役。生产链现有形态：

```
Claude Code → llmux(别名 gpt-6.2-astra → 账户 75, category=dots)
            → wss://codex-cloud-backend.chatgpt.com（initialize/thread/read 小 RPC）
            + https://chatgpt.com/backend-api（/tbo/primary、/messaging 单条消息 + 轮询）
```

**实现（floss llmux 本地提交）**：

- `91d8fca` 凭据迁移脚本 `scripts/migrate_dots_creds.py`：解密 dots2api SQLite `accounts.credentials`（AES-256-GCM `iv||tag||ct`，`master.key` 原始 32B），写入账户 75 的 `dots_auth_json`（迁移 0044 新增列），accessToken 按 llmux `crypto.rs` 格式（scrypt recommended + `v1:salt:nonce:ct`）镜像进 `api_key`。脚本默认 dry-run，只打印字段名与长度。
- `1c1d1fe` 原生 adapter：`dots_compat.rs`（JSON 工具桥 + 单消息 90KiB 截断 + 回复严格校验）、`dots_connection.rs`（WS JSON-RPC + HTTP messaging 运行流）、`subsystems/dots_auth.rs`（与 `codex_auth` 同款刷新生命周期，两条派发循环各有请求前刷新与 401 刷新重试一，prometheus 无）。接入用哨兵 URL `llmux-dots://native` 在 `execute_provider_request` 拦截，protocol 门强制 Chat（下游 Responses/Messages 经 llmux 既有转换器落 Chat）。
- `94320e3` 并行验证抓到的两处修复：dispatcher/aggregate 账户 SELECT 漏 `dots_auth_json` 列（运行时恒空）；桥 `response_schema` 的 tool_calls 项多要求 `id`——Dot 照 schema 以「requires a call ID」拒绝整轮——改为与 dots2api `z.strictObject({name, arguments})` 一字不差（call id 由本地生成），instructions 同步对齐。

**验证（隔离本地实例 + 生产原生链，双路全绿）**：

- 本地隔离实例（独立 alias、独立账户）：基础对话 PONG（33.9s）、工具调用往返（`finish=tool_calls` → 回灌结果 → `finish=stop` 且正确引用时间）、169KB 纯文本超限截断（26.1s，无 400）、169KB 带工具超限（26.4s，`finish=tool_calls`）。
- 生产链（在停掉 3010 之前）：基础对话（70.3s）、工具调用（81.4s）、169KB 超限（96.3s）均 200。
- 退役后复测：停 3010 与摘 nginx 块后，生产别名直发 `FINAL-OK`（35.7s）200、health 200——生产链已完全脱钩旧入口。

**退役三步（按授权顺序执行，2026-12-15）**：

1. 部署新 binary 到生产（四处 md5 一致 `e4acce53…`；迁移 0044 在生产库执行，`dots_auth_json` 列出现）。
2. 凭据迁移：账户 75 置 `category=dots`、`dots_auth_json` 写入（4167 字节）、`api_key` 镜像加密；`provider_id`/别名 `gpt-6.2-astra`(358) 未动。
3. 停旧服务：`systemctl --user disable --now dots2api`（3010 不再监听），删除 docker nginx 容器内 `/etc/nginx/conf.d/home/openai-dot.conf` 并去掉 `home.conf` 的对应 include 后 reload（老入口 `/openai_dot/` 现落主页 catch-all 回首页 HTML，用户确认保留，不加显式 404）。

**判据（重跑取法）**：

- 生产是否跑原生：账户 75 `category=dots` 且 `dots_auth_json` 非空——`ssh router python3` 查 `/root/docker/llmux/data/llmux_db.db` 的 accounts 行（只看长度）。
- 旧入口是否真断：`ss -ltn | grep 3010` 应无监听；`https://home.xiaokubao.space/openai_dot/v1/models` 应不再是 dots2api 的 JSON（现为首页 HTML）。

**剩余风险（与前节相同，原生版不改变这些上限）**：单消息 ~98KB 硬上限与 90KiB 截断兜底、Dot 单轮 30–110s 时延逼近别名首字节超时、走的是未公开后端有 ToS/风控风险。原生执行超时取 `max(first_byte_timeout, 300s)`，别名 120s 设置对 dots 实际放宽到 300s（Dot 运行不是「首字节」语义）。
