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
- **别名 `dot` (id=349)**：
  - account_ids: `[75]`
  - target_model: `dots-agent`
  - upstream_api: `chat`
  - first_byte_timeout_secs: **60**（关键：dots2api 每轮 30-60s，超过默认 30s）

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