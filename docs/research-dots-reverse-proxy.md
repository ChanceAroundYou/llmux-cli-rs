# 反向代理 OpenAI Dots 的开源项目调研（2026-12-14，v2）

> v1（`research-codex-reverse-proxy.md`，commit 59dd2ef 之前的 b26aa2d）调研的是 Codex 反代，
> 用户已纠正方向：**"要的是 dot"**，且 Codex 反代用户自己已实现。本文件取代 v1。

## 0. "dot" 是什么（已核实）

**OpenAI Dots**：2026-09-29 DevDay 发布的**常驻型（always-on）个人 agent**：

- 由 GPT-6 Astra 驱动，跨已连接应用持续工作，不等新 prompt；
- 每个 Dot 拥有**自己的云端计算机**（cloud computer），用户可旁观其操作；
- 通过 ChatGPT、Slack、Microsoft Teams、语音交互；可经 OpenAI 插件生态连 4000+ 应用；
- 有自定义 action rules（自主 vs 需审批）、可从反馈中学习、可只读主动研究。

**关键背景**：OpenAI **没有**给 Dots 公开的状态/控制 API（社区还在 `openai/codex` 提
feature request #51898 求 status API）。因此下述所有项目都是**非官方协议**接入，
随时可能因 ChatGPT 侧改动而失效 —— 风险性质与 llmux 接 Codex 私有后端相同。

## 1. 候选项目清单

按"反代方式"分两类：**A. 把 Dot 暴露成可编程 API/模型端点**（网关方向）；
**B. 进入 Dot 的云端计算机 / 桥到聊天平台或硬件**。

| 项目 | 仓库 | 类 | 语言 | ★ | 最近 push | 许可 | 维护状态 |
|---|---|---|---|---|---|---|---|
| dots-bridge | https://github.com/uezo/dots-bridge | A | Python | 16 | 2026-10-22 | MIT | 活跃度过低（近 2 个月无 push） |
| dots-tailscale | https://github.com/abruption/dots-tailscale | B | Python | 57 | 2026-11-20 | MIT | 活跃 |
| dots-bridge-kit | https://github.com/Corvelis/dots-bridge-kit | B | TypeScript | 18 | 2026-10-11 | MIT | 缓慢 |
| chatgpt-dots (Beeper) | https://github.com/beeper/chatgpt-dots | B | Go | 8 | 2026-12-13 | AGPL-3.0 | 活跃 |
| G2-OpenAI-Dots | https://github.com/ihorkatkov/G2-OpenAI-Dots | B | Rust | 0 | 2026-11-25 | — | 个人项目 |
| dot-link | https://github.com/YusukeIt0/dot-link | B | — | 8 | 2026-12-13 | Apache-2.0 | 活跃 |
| esp32-dot | https://github.com/rsms/esp32-dot | 硬件客户端 | C/C++ | 17 | 2026-10-09 | — | 缓慢 |
| dotdot | https://github.com/buddyh/dotdot | 硬件客户端 | Rust | 83 | 2026-12-11 | MIT | 活跃 |

（星标/push 为 2026-12-14 GitHub API 快照。）

**周边/替代**（不是 Dots 反代，但同域）：`AFK-surf/Comma`（839★，AGPL，Elixir，自托管
always-on "super agent"，**替代** Dots 而非反代）、`qybaihe/botark`（243★，多 agent 工作台，
内含 ChatGPT Dot 入口）、`beyondworks/aigit`（152★，多 agent 群聊室，支持 Dots）、
`VoltAgent/awesome-openai-dots`（24★，社区资源清单）。

⚠️ 检索中还出现 `openai-dots-free`（首页是 zip 下载）、
`jmarianodaa-ctrl/openai-dots-...`（90★ 但体积 3KB、首页是邀请注册链接）等
**疑似刷星/投毒仓库**，一律不采信、不建议克隆。

## 2. 各项目怎么"反代"

### A 类：把 Dot 变成 API / 模型端点

#### uezo/dots-bridge —— 唯一直接对标"反代 Dot"的项目

- **机制**：Python 服务，**伪装成一个 Dot 的"已连接应用"**向 dots 注册（MCP over HTTPS）。
  你的应用 → 桥的 HTTP API（提交请求，SQLite 持久化，返回 `request_id`）→ 桥向订阅的
  Dot 推 `app.message.created` 事件 → Dot 干活后经 MCP 工具回报
  （`report_progress` / `reply_to_app` / `send_to_app` / `cancel_request`）→ 应用侧
  callback / 轮询 / SSE / WebSocket 取结果。
- **鉴权**：对桥做 OAuth 2.0 注册（client_id=`dots-bridge`，scope `events:read messages:reply`，
  无 client secret）；授权页由生成的 `owner_key` 把关；应用侧另用 `api_key` Bearer。
- **OpenAI 兼容连接器**：独立进程监听 :8766（桥本体 :8765），可把名为 `dots` 的
  "模型"接进任何允许自定义 base URL 的 OpenAI 客户端 —— Chat Completions、SSE 流式、
  Responses WebSocket 三种形状都支持，还有 `dots.subscribe/push/ack` 扩展事件做主动推送。
- **栈**：Python 3.11+，FastMCP + MCP SDK，Starlette，SQLite；MIT。
- **实质限制**（README 自述，很具体）：
  - 需要**公网 HTTPS**（如 ngrok）且你的账号能开 MCP Events；
  - **只转发最近一条 user 消息**：对话历史、system/developer 消息、生成参数、
    `previous_response_id` 全部丢弃 —— 是无会话的单发模型；
  - 消息级投递，**无逐 token 流式**；异步处理，快请求也会滞后；
  - 默认等待仅 120s，长任务要显式加大；超时不取消已提交请求；
  - 消息体静态不加密；单 consumer 不可多进程并发；可能重投递（按 `message.id` 去重）。

### B 类：进入云端计算机 / 桥到平台

#### abruption/dots-tailscale —— 反向进入 Dot 的 cloud computer

- **机制**：在 Dot 的云沙箱里以**非 root、无 systemd**方式装 Tailscale + 本地 OpenSSH，
  全部状态（安装文件、node identity、SSH 密钥）收进 `/workspace` 以挺过环境重置；
  一个 `start.sh` 重连。可选本地 SOCKS5/HTTP 代理（默认关）。
- **安全**：v0.7.1 修过 CONNECT host 校验漏洞（GHSA-84m8-25vr-f74m），≤v0.7.0 受影响；
  README 明确要求自验 release provenance —— "tag 或校验和对不到作者身份"。
- **限制**：VM 被替换后无法自恢复；`/workspace` 存续是条件不是保证；MCP/broker 路线仅 preview。

#### Corvelis/dots-bridge-kit —— Mac 上的浏览器自动化桥

- **机制**：Mac 本地桥 + Chrome 扩展驱动**正常 ChatGPT 网页界面**里的 Dot，对外暴露
  WebSocket：`/dots/ws`（消息/历史/通知）、`/voice/ws`（通话与音频）、`/ws`（语音转文字）。
  自带 Even G2 眼镜 app；通话需 BlackHole 2ch。
- **限制**：依赖 macOS 26+、Chrome、Mac 常开、LAN/VPN 可达；**UI 驱动**，Dot 界面一改就碎；
  API 无鉴权，客户端要自己实现 token；G2 app 仅日文。

#### beeper/chatgpt-dots —— Dot ↔ Beeper/Matrix 原生桥

- **机制**：BridgeV2 连接器，用 **Dot 原生消息协议**（非 UI 自动化），Dot 的身份/记忆/工具
  原样保留；Go + CGO SQLite，Docker 部署。功能面很宽：双向文本/Markdown/引用/线程/
  reaction/图片文件视频（20MiB）、任务卡、**审批卡渲染成投票**（Allow once / Always /
  Deny，另有 `!dots accept` 等命令），不确定结果的操作绝不自动重试。
- **限制**：单个主 Dot、个人账号；无群组/建 Dot/语音；实验性、未上线 Beeper 网络；
  协议非官方，随时可能断。AGPL-3.0。

## 3. 对比与推荐

| 诉求 | 推荐 | 理由 |
|---|---|---|
| **把 Dot 当模型/后端调用**（网关反代，llmux 场景最相关） | **uezo/dots-bridge** | 唯一把 Dot 暴露成 OpenAI 兼容端点的项目；机制最"反代"（注册成连接应用，双向事件） |
| 远程操作 Dot 的云端计算机 | dots-tailscale | SSH/Tailscale 直入，非 root 可装，状态持久化设计最完整 |
| 把 Dot 接进聊天平台（Matrix/Beeper） | beeper/chatgpt-dots | 原生协议、身份保留、审批流完整；AGPL 注意传染性 |
| 语音/硬件入口 | dots-bridge-kit（Mac 语音+G2）/ dotdot（Echo Dot 卫星）/ esp32-dot | 各覆盖一种硬件形态 |

**结论**：

1. 若目标是"像反代 Codex 那样反代 Dot"（自家应用/网关调 Dot），**dots-bridge 是唯一的
   直接方案**，也是值得精读的参照实现 —— 它的"注册成 Dot 的已连接应用 + MCP Events 双向
   消息 + OpenAI 兼容连接器"正是这类网关的标准形态。但要注意：项目★少（16）、近 2 个月
   无 push、且受"无会话单发、消息级投递、需公网 HTTPS + MCP Events"三条硬约束，
   **不适合直接生产依赖，适合借鉴协议形态**。
2. 所有方案共同的根本风险：**协议全部非官方**（OpenAI 未开放 Dots API），ChatGPT 侧
   一改动即失效；dots-tailscale 还有供应链安全注意事项（校验 provenance、避开 ≤v0.7.0）。
3. 与 llmux 的关系：若未来要给 llmux 加"Dot 作为上游账户"，可参考 dots-bridge 的
   事件模型（请求/进度/回复/取消四类消息、consumer 断点续传、按 id 去重），而不是
   直接集成 —— 它的传输层（MCP Events + OAuth 注册）需要公网 HTTPS 入口，与 llmux
   现有账户模型（出站直连上游）不同构。
4. 如果"反代"的真实诉求是"要一个可自托管的 always-on agent"而非接官方 Dot，
   `AFK-surf/Comma`（839★，AGPL）是现成的开源自托管替代。

## 4. 信息来源与局限

- 2026-12-14 经 anysearch skill（batch_search）+ GitHub API/README（raw）抓取；
  星标/push 为当日快照。内置 WebSearch 本会话失效，改用用户指定的 anysearch。
- "各项目如何反代"来自其 README 自述，未逐一实测；dots-bridge 的限制条目尤其详尽，
  可信度较高但同样未验证。
- "无官方 Dots API"依据：社区在 openai/codex 的 status API feature request（#51898）
  与各 README 的"unofficial"自述；不排除 OpenAI 后续开放。