# 反向代理 Codex 的开源项目调研（2026-12-14）

## 0. 关于"codex dots"的指向核实

用户原话"研究反向代理 codex dots 的开源项目"中，"codex dots"核实结果：

- **"ChatGPT Dots" 确实是一个真实产品**：OpenAI 系的语音/硬件 agent 设备生态（周边项目如
  `rsms/esp32-dot`（ESP32 上跑 ChatGPT Dot）、`beeper/chatgpt-dots`（消息桥接）、
  `buddyh/dotdot`（Echo Dot 改造）等，均为 100 星以下的工具类仓库）。
  **针对 ChatGPT Dots 的反向代理开源方案不存在** —— 生态里没有任何把 Dots 流量反代成
  API 的项目。
- GitHub 上名为 `codex-dots` 的仓库（`pauloportella/codex-dots`，"Reusable Codex
  bundles"，2 星）只是 Codex 配置打包，与反代无关。
- **最可能的指向是 OpenAI Codex**（CLI / ChatGPT 订阅 / Responses API）的反向代理 ——
  这与本项目（llmux）的领域一致：llmux 自己就原生集成了 Codex 订阅
  （`codex_auth.rs`，直连 `chatgpt.com/backend-api/codex`）。

**以下按"反向代理 OpenAI Codex"展开。** 如果用户实际指 ChatGPT Dots，则该方向目前
没有现成开源方案，需要另行确认。

## 1. 候选项目清单

| 项目 | 仓库 | 语言 | ★ | 最近 push | 维护状态 |
|---|---|---|---|---|---|
| CLIProxyAPI | https://github.com/router-for-me/CLIProxyAPI | Go | 60.6k | 2026-12-13 | 活跃（生态庞大） |
| opencodex | https://github.com/lidge-jun/opencodex | TypeScript/Bun | 19.0k | 2026-12-13 | 活跃 |
| AIClient2API | https://github.com/justlovemaki/AIClient2API | Node.js | 9.1k | 2026-12-12 | 活跃 |
| ccx | https://github.com/BenedictKing/ccx | Go | 4.0k | 2026-12-09 | 活跃 |
| codex-lb | https://github.com/Soju06/codex-lb | Python/FastAPI | 3.5k | 2026-12-13 | 活跃 |
| codex-proxy | https://github.com/icebear0828/codex-proxy | TS + Rust addon | 1.9k | 2026-12-12 | 活跃 |
| codex-proxy-rs | https://github.com/zyycn/codex-proxy-rs | Rust | 1.5k | 2026-12-07 | 活跃 |
| teamclaude | https://github.com/KarpelesLab/teamclaude | — | 77 | 2026-12-14 | 活跃但小众 |

（星标/push 日期为 2026-12-14 经 GitHub API 读到的快照，会漂。）

## 2. 各项目如何反代、如何适配 Codex

### CLIProxyAPI（60.6k ★，事实标准）

- **反代方式**：本地代理服务器，把 CLI 订阅（ChatGPT Codex、Claude Code、Gemini/AI Studio、
  Grok、Antigravity、Devin 等）经 **OAuth 登录**（非 API key）转成标准 API。
- **对外协议**：OpenAI（含 Responses）/ Gemini / Claude 三种 wire format，另有 Go SDK 可嵌入；
  社区还有 Rust 移植 `cliproxy-rs`（复用同一 config/auth/路由）。
- **账号池**：多账号 round-robin 负载均衡，auth 文件落盘管理（`auth.json`），配额窗口
  （5 小时/周）可见。
- **生态**：GUI（EasyCLIProxyAPI）、管理面板（cpamp、CPA-Dashboard、ccs 账号切换等）一圈外围工具。
- **注意**：内置 `/v0/management` 端点 2027-01-01 退役（迁 `/v8/management`）；v6.10.0 起
  内置用量统计已移除，指标靠外部工具。

### opencodex（19.0k ★，方向相反为主）

- **定位**：让 Codex CLI / Claude Code 等客户端跑在**任意上游**上（`provider/model` 语法），
  入站接受 Responses / Chat Completions / Anthropic Messages，出站翻译到 40+ 提供商。
- **与 Codex 的关系**：Codex 是**消费者**而非被反代的上游（也可把 ChatGPT 账号池作
  Codex 路由的鉴权来源）。`ocx stop` 可恢复原 Codex 配置。
- **适用场景**：如果想"让 Codex CLI 指向别的模型"（llmux 的 `config.toml`
  `model_providers` 路线就是干这个），opencodex 是这个方向的现成网关。

### AIClient2API（9.1k ★）

- **反代方式**：Web UI 一键 OAuth（Codex 回调端口 1455，凭据写
  `~/.codex/oauth_creds.json`），多节点池 + 健康检查 + failover + 429 冷却 +
  `providerFallbackChain`，OpenAI↔Claude↔Gemini 协议互转。
- **Codex 覆盖**：Codex OAuth 节点可作为普通 chat 节点，甚至当 `gpt-image-2` 的图像辅助模型。
- **特色**：Go uTLS sidecar 模拟浏览器 TLS 指纹绕 Cloudflare 403。
- **许可**：GPLv3。

### ccx（4.0k ★）

- **定位**：高性能多协议网关（Claude/OpenAI chat/images/embeddings/Codex Responses/Gemini），
  单端口 fan-out 到配置的"渠道"。
- **注意**：README 只描述**API key 渠道**代理与 key 轮换，**没有**订阅 OAuth / 账号池机制 ——
  它更像"多上游 API 路由网关"，不是"订阅反代"。有优先级/健康检查/failover/熔断、
  上下文窗口路由过滤。Go 单二进制（前端内嵌）。

### codex-lb（3.5k ★）

- **反代方式**：Python/FastAPI 的 ChatGPT 账号负载均衡器 —— 多账号池、按 token/成本/窗口/模型
  发 API key 限额、per-account 用量与 28 天趋势、自动模型同步。
- **适配 Codex**：Codex CLI / OpenCode / OpenAI SDK 直接指向它；示例配置
  `requires_openai_auth = true`（codex app 需要）。对 Codex 版本敏感
  （provider name 必须小写 `openai` 等）。
- **部署**：Docker（`ghcr.io/soju06/codex-lb`）/ uvx / nix；SQLite 默认、Postgres 可选。

### codex-proxy（1.9k ★，中文项目）

- **反代方式**：把 Codex Desktop/CLI 后端暴露为 OpenAI `/v1/chat/completions`、Anthropic
  `/v1/messages`、Gemini、Codex passthrough `/v1/responses`（+ WebSocket），双向协议转换。
- **适配 Codex 的亮点**：出站走 Rust napi addon（reqwest+rustls）**对齐真实 Codex 客户端的
  TLS 头/指纹**；per-account `x-codex-installation-id` 隔离、Cloudflare cookie 重放、
  多 profile（codex_cli/codex_desktop/opencode/pi/custom）。
- **账号管理**：OAuth PKCE 浏览器登录、批量导入导出、least-used/round-robin/sticky 轮换、
  JWT 自动刷新、配额缓存、封号检测（403→banned，401→expired 换号）。
- **许可**：非商用许可，明确与 OpenAI 无关、风险自负。

### codex-proxy-rs（1.5k ★，Rust）

- **定位**：多账号 AI 网关，上游支持 OpenAI Codex / xAI Grok / Google Antigravity，
  出站可打 OpenAI Responses / Anthropic Messages / Google GenAI；发 Client Key 给客户端、
  隐藏上游凭据。Rust workspace + 插件系统，Docker 一键安装。
- **信息缺口**：README 未描述负载均衡/token 刷新细节（在 docs/api.md）。

### teamclaude（77 ★）

- Claude/ChatGPT 多账号池化，含用量追踪、仪表盘、故障转移；功能面与上述重叠但星数低、
  社区小，仅作参照。

## 3. 优缺点对比

| 项目 | 优点 | 缺点/风险 |
|---|---|---|
| CLIProxyAPI | 生态最大、协议覆盖全、多账号 LB、可嵌入 SDK、面板工具多 | 管理 API 迁移期（v0→v8）；内置统计已移除；Go 单体内配置面较大 |
| opencodex | Codex CLI 消费任意上游的最佳现成方案；组合/failover/权重路由；dashboard | 不是"反代 Codex 订阅"方向；ToS 风险自负（README 点名 Anthropic 可能封号） |
| AIClient2API | 一键 OAuth + 池化 + uTLS 指纹，覆盖面广 | GPLv3；插件安全模型 3.6.5 起有 breaking change；文档以中文为主 |
| ccx | 高性能单二进制、渠道路由/熔断/上下文窗口路由成熟 | 无订阅 OAuth/账号池 —— 不适合"反代 Codex 订阅"诉求 |
| codex-lb | 账号池 + key 限额 + 用量追踪清晰，Docker 部署成熟 | 对 Codex 版本/配置细节敏感；路由策略细节在外部文档 |
| codex-proxy | TLS 指纹对齐真实客户端、封号检测、profile 齐全，最贴近"像真 Codex 客户端" | 非商用许可；Electron/Node 栈较重；图片生成等能力受套餐限制 |
| codex-proxy-rs | Rust 栈、插件系统、Client Key 隔离上游凭据 | 文档缺口（LB/刷新行为未明）；社区较小 |

**共同的根本风险**（所有项目一致）：走的是 Codex **未公开私有后端 / 订阅凭据**，
可能违背 OpenAI ToS、有账号风控/封号风险；上游随时可改协议使反代失效 ——
这正是 llmux 自己在 `AGENTS.md` 里记的那条（"codex 未公开私有后端，随时可能被上游改掉"）。

## 4. 推荐结论

按诉求分三种情况：

1. **"把 Codex 订阅反代成标准 API，多账号共享"**（最可能的诉求）：
   - 首选 **CLIProxyAPI** —— 事实标准、协议覆盖最全（OpenAI/Responses/Gemini/Claude）、
     多账号 LB、生态工具最多，出问题最可能找到答案。
   - 若特别在意**贴近真实 Codex 客户端的 TLS 指纹与封号检测**：**codex-proxy** 是这个
     方向做得最细的（Rust addon 对齐指纹 + installation-id 隔离 + 401/403 检测），
     但许可非商用、社区小。
   - 轻量单账号池 + 用量管理：codex-lb。
2. **"让 Codex CLI 用非 OpenAI 上游"**：opencodex（或直接用 llmux 自身的
   `config.toml` `model_providers` 原生路线，无需第三方）。
3. **对照 llmux 自身**：llmux 已原生实现 Codex 订阅接入（device-auth 登录、三条 token
   刷新路径、Responses 翻译、200-but-failed 容量错误处理），等于自研版 CLIProxyAPI 的
   codex 单上游分支。上述项目的可借鉴点：**codex-proxy 的 TLS 指纹/profile 对齐与
   封号检测**、**codex-lb 的 per-key 限额与 28 天用量趋势**、
   **CLIProxyAPI 的 v8 管理 API 形态**。

## 5. 信息来源与局限

- 数据经 GitHub Search API 与各项目 README（raw）于 2026-12-14 抓取；星标/push 为当日快照。
- WebSearch 工具本会话持续返回空结果，未能做 README 之外的交叉验证（如 issue 活跃度、
  实际可用性）；各项目"如何反代"的描述来自其 README 自述，未逐一实测。
- "ChatGPT Dots 无现成反代方案"的结论基于当日 GitHub 搜索，属负面结论、证据强度中等。