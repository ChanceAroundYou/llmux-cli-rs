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

按"反代方式"分三类：**A. 把 Dot 暴露成可编程 API/模型端点**（网关方向）；
**B. 进入 Dot 的云端计算机 / 桥到聊天平台或硬件**；
**C. 直接反代 Astra 模型（不经过 Dots）**。

| 项目 | 仓库 | 类 | 语言 | ★ | 最近 push | 许可 | 维护状态 |
|---|---|---|---|---|---|---|---|
| **dot2api** | https://github.com/Pluviobyte/dot2api | A | Python | 222 | 2026-10-06 | MIT | 活跃（X 上热传） |
| dots2api (yelixir) | https://github.com/yelixir-dev/dots2api | A | TypeScript | 2 | 2026-11-11 | MIT | 活跃（个人项目） |
| dots2api (Wing900) | https://github.com/Wing900/dots2api | A | Python | 22 | 2026-04-28 | — | 停滞（dots.ai 反代，非 OpenAI Dots） |
| dots-bridge | https://github.com/uezo/dots-bridge | A | Python | 16 | 2026-10-22 | MIT | 活跃度过低（近 2 个月无 push） |
| **free-astra** | https://github.com/Zhao73/free-astra | C | Python | 41 | 2026-09-17 | MIT | 停滞 |
| **free-gpt-api** | https://github.com/marongwork/free-gpt-api | C | Python | 15 | 2026-09-17 | MIT | 停滞 |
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

#### Pluviobyte/dot2api —— **热点项目**（X 上热传"无限 Astra"）

- **机制**：Python 自托管网关，**不逆向 web UI、不碰 OpenAI 凭据**，而是用**公开的
  MCP 2.0 connector/Events 协议**：请求排队 → 经 MCP Events 唤醒 Dot → Dot 经 MCP
  认领并回答 → 答案作为普通 completion 返回。
- **鉴权**：`setup` 打印两次凭据（`api_key` 给调用方、`dot_token` 给 Dot 的 MCP 访问），
  只存指纹。调用方用 `Authorization: Bearer <api_key>` 或 `x-api-key`；Dot 以 bearer
  连 `/mcp`。默认限速 120 req/min per identity。
- **端点**：`POST /v1/chat/completions`（OpenAI）、`POST /v1/messages`（Anthropic）、
  `GET /v1/models`（列 `dot`）、`POST /v1/tasks` + `GET /v1/tasks/{task_id}`（异步）、
  `POST /mcp`（Dot 工具/事件）、`GET /healthz` / `/readyz`。任意 `model` 值都接受并回显。
- **协议翻译**：形状兼容、行为不兼容。SSE 流式两种方言都工作（带 keep-alives），
  但答案是**单个 delta** 而非逐 token。
- **额度/并发**：一个 Dot 排一个队列，请求排队。默认等待 300s，之后 504 带 `task_id`
  可轮询；未回答请求 3600s 过期。底层：持久任务、原子认领、租约、有界重试、截止时间、
  客户端断开时取消。
- **栈**：Python 3.11+，`uv` 管理，SQLite，Docker 镜像就绪。部署在 TLS 反向代理后
  （Dot 从 OpenAI 网络连入）；默认绑 loopback :8788。
- **实质限制**（README 自述）：
  - 延迟"秒到分钟"；纯文本 —— 图像和 tool-result 块返回 400；`tools` 被忽略、
    工具调用从不返回；采样参数和 `max_tokens` 接受但忽略；token usage 报 0。
  - **不适合 Codex/Claude Code 等编码 agent 或实时聊天前端**；适合定时任务、自动化、
    bot、agent-to-agent 委托。
- **安全警告**：任何持 API key 的人都能 prompt 你的 Dot（可能触及已连接应用）——
  只把 key 发给"与你同等信任"的调用方。
- **许可**：MIT。**X 上热传**（"无限 Astra 来了，开源 dot2api，完全安全不封号"）。

#### yelixir-dev/dots2api —— 个人项目（TS，MIT）

- **机制**：自托管个人网关，把**自己的** OpenAI Dot 转成 OpenAI 形状 HTTP API。
  暴露三个模型：`dots-agent`（chat）、`dots-image`（你的 Dot）、`muse-image`（自己的
  muse.ai 账号），加 React web console（账号、任务历史、图像预览、API 指南）。
- **栈**：Bun 1.3+，Linux + user systemd，SQLite，AES-256-GCM 加密凭据。`install.sh`
  无需 root，复制到 `~/.local/share/dots2api/app`，启用 `dots2api` 用户服务；默认端口
  3010，**无 Dockerfile**。OAuth 用 Codex CLI 的公开 client_id（`app_EMoamEEZ73f0CkXaXp7hrann`）
  + PKCE 设备流，拿到的是标准 ChatGPT access token。
- **工具调用：有，且是调研中唯一能接 agent 循环的 Dot 项目**（2026-12-14 拉源码核实，
  `src/chat-bridge.ts`）。不是原生 function calling，而是**提示词 JSON 桥**：把完整对话
  历史 + tools schema + 严格信封指令序列化成一个 prompt，明确要求 Dot「自己不要跑工具/浏览/
  读写文件，只输出 `{content, tool_calls}` JSON」；返回用 zod 严格校验（工具名必须已声明、
  tool_choice/并行限制/参数类型不符即 502 不重试），再生成真实 `call_*` ID 回标准 OpenAI
  `tool_calls` + `finish_reason:"tool_calls"`；工具结果以 `role:"tool"` 在下一轮带回。
  作者真实账号工具往返 2026-10-04 为 3/3（样本小），其余测试全是 fixtures。
- **给 Claude Code 用的评估**：
  - 只有 `/v1/chat/completions`（`/v1/responses` 显式 422，**无 Anthropic 端点**），
    Claude Code 前面需 llmux 做 Anthropic→OpenAI 翻译。已核实 llmux chat 转换
    （`anthropic_openai.rs` 的 `map_tools_to_openai`）**不发 `strict`**、tool_choice
    映射兼容，正好避开它的 422（仅 `strict:true` 才拒）。
  - **无真流式**：整回合跑完才一次性返回（`X-Dots2api-Streaming: buffered`），等待期不发
    字节；每次工具往返 = 一次完整 Dot 运行（秒到分钟），agentic 多轮工具调用体验慢。
  - 无 usage（恒 unknown）；标称上下文 272k，整段历史每轮重新序列化进 prompt。
  - API 硬编码只接受 loopback Host 头（非 127.0.0.1/localhost 直接 403 `invalid_host`）；
    公网/跨机反代需同机 nginx 改写 Host 或 SSH 隧道，不用改源码。
- **风险**：走**未公开路径** `wss://codex-cloud-backend.chatgpt.com`（Codex 客户端头 +
  真实 OAuth token），与 llmux 已在线的 codex 原生路径是同类账号风险，但属另一私有面
  （Dot 云后端 vs `/backend-api/codex`），OpenAI 随时可改可封；仅个人使用，无用户分离/
  限速/计费。配额：作者称「Dot 聊天据说不计入 ChatGPT 限额，但 deep-work 限额存在」；
  JSON 桥刻意把每轮约束成「只写 JSON 的聊天」以避开 deep-work，但这是 prompt 约束不是
  沙箱，Dot 若真去浏览/操作云电脑即产生 deep work 与副作用，**配额是否真不计未验证**。
  图像 `size`/`quality` 仅提示；纯文本回复返回 502（`image_not_generated`）。
- **许可**：MIT。★2，最后 push 2026-11-11，个人项目。

#### Wing900/dots2api —— **dots.ai 反代**（非 OpenAI Dots）

- **机制**：Python 小工具，把 **dots.ai**（第三方服务，与 OpenAI/ChatGPT 无关）转成
  OpenAI wire format。Playwright + Chromium 自动浏览器持会话，本地 HTTP 服务（:8000）
  暴露 `/v1/chat/completions`。`login.py` 脚本 QR 扫码或手机号认证，产出
  `.session.json`、`.browser_data/` 复用。
- **部署**：直接跑、`docker compose up -d --build`、或 tar 源码+会话数据 `scp` 到远程。
- **功能**：OpenAI 兼容 chat 端点（Cherry Studio / OpenAI SDK 换 `base_url` 即用）；
  文本+图像；`user` 字段控制会话（`"new"` 开新、省略续线程）；模型 id `dots-ai`，
  `api_key` 任意占位（如 `"none"`）。
- **限制**：需先前交互式登录+持久浏览器产物，绑单账号+headless Chromium；API 本身
  无鉴权文档；仅 chat completion 路由。作者注"仅供学习研究"。
- **许可**：未列。★22，2026-04-28 后停滞。

#### uezo/dots-bridge —— 早期项目（★16，近 2 个月无 push）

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

### C 类：直接反代 Astra 模型（不经过 Dots）

#### Zhao73/free-astra —— **Prism 会话反代**（★41，2026-09-17 后停滞）

- **机制**：让本地 Codex 免费调 GPT-6-Astra —— **无付费套餐、无 API key**，只需
  登录的 `prism.openai.com` 会话。Python，MIT。
- **限制**：依赖 Prism 会话（OpenAI 可随时改/封）；2026-09-17 后无 push，停滞。

#### marongwork/free-gpt-api —— **Prism 无限 Token 反代**（★15，2026-09-17 后停滞）

- **机制**：基于 OpenAI Prism 的"零 API 账单"反代，直通满血 o1-astra-xhigh / o3
  深度思考链，全兼容 OpenAI 接口。Python，MIT。
- **限制**：依赖 Prism（OpenAI 可随时改/封）；2026-09-17 后无 push，停滞。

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

## 3. Dots 额度机制（反代的前提）

**谁能用**：Free 和 Plus 档**完全无** Dots 访问；需 **ChatGPT Pro（~$100/mo）或
Business Premium**（$100/seat/mo 年付，$125 月付）；Enterprise（含 Edu/Healthcare）
管理员启用 beta 后可试。

**额度怎么计**（按行为，不按消息数）：
- 与 Dot **对话/讨论/提问** → **不计入** ChatGPT 使用限额；
- **深度 agent 工作**（长任务、Codex 式工作、"ChatGPT 工作"任务）→ **计入套餐额度**；
- **主动研究**（只读监控）→ "基本免费，限制在扩展额度内"。

**Astra 特定**：
- **无 Astra 专属额度池** —— Astra 消耗套餐已附的 Work/Codex 额度，且 OpenAI 称
  "可能比 GPT-5.6 Sol 更快消耗 Codex 套餐额度"；
- 5 小时窗口 + 周期限仍有效；**切换 Astra ≠ 每周额度重新开始**；
- 计费因素：任务复杂度、输入/输出大小、推理设置、Fast 模式、项目上下文、实际执行工作量
  （一个函数微调 vs 读全库+重构+测试+迭代，成本差很多）。

**查剩余**：Settings → Usage，或 Codex CLI 内 `/status`；Codex Usage Dashboard。
关注字段：当前 5 小时窗口、周期限、剩余用量、重置时间、Credits 状态。

**Pro 档近期变化**（2026 报道，需核官方条款）：
- 现有 Pro 订阅者据报保留当前限额至 10 月 29 日，并获一次性 $2,500 credit（12 月 31 日前用）；
- Pro 20X 停止订阅；Astra 需求空前，OpenAI 称必要时会暂停 Pro 新增订阅。

**⚠️ 反代额度的根本约束**：OpenAI **未公开** Dots 的 API/状态接口（社区在 `openai/codex`
提 feature request #51898 求 status API），所以下述所有项目都是**非官方协议**接入。
额度由套餐决定，反代项目本身**不创造额度** —— 它们只是把已有的套餐额度暴露成 API。
若套餐额度耗尽，反代也拿不到东西。

## 4. 对比与推荐

| 诉求 | 推荐 | 理由 |
|---|---|---|
| **把 Dot 当模型/后端调用**（网关反代，llmux 场景最相关） | **Pluviobyte/dot2api** | **热点项目**（X 热传"无限 Astra"）；唯一用**公开 MCP 2.0 协议**、不碰 OpenAI 凭据、不逆向 web UI 的方案；★222，最活跃 |
| 轻量个人网关 + 图像生成 + **agent 工具循环** | yelixir-dev/dots2api | TS/Bun，支持 `dots-agent`/`dots-image`/`muse-image`；**唯一带工具调用桥**（提示词 JSON 信封，2026-12-14 源码核实），可接 Claude Code 类 agent，但无真流式、分钟级延迟、走未公开 `wss://codex-cloud-backend`，随时可封 |
| **直接反代 Astra 模型**（不经过 Dots） | Zhao73/free-astra / marongwork/free-gpt-api | 基于 Prism 会话，"零 API 账单"；但 2026-09-17 后停滞，依赖 Prism 随时可封 |
| 远程操作 Dot 的云端计算机 | dots-tailscale | SSH/Tailscale 直入，非 root 可装，状态持久化设计最完整 |
| 把 Dot 接进聊天平台（Matrix/Beeper） | beeper/chatgpt-dots | 原生协议、身份保留、审批流完整；AGPL 注意传染性 |
| 语音/硬件入口 | dots-bridge-kit（Mac 语音+G2）/ dotdot（Echo Dot 卫星）/ esp32-dot | 各覆盖一种硬件形态 |

**结论**：

1. **反代 Dot 额度**（"无限 Astra"诉求）：**Pluviobyte/dot2api** 是热点且最对路 ——
   用公开 MCP 2.0 协议、不碰凭据、不逆向 web UI，★222 最活跃。但它的限制很硬：
   **延迟秒到分钟、纯文本、无逐 token 流式、token usage 报 0、不适合编码 agent 或实时
   聊天**；适合定时任务、自动化、bot、agent-to-agent 委托。**不适合直接生产依赖**，
   适合借鉴协议形态。
   - **编码 agent（Claude Code）诉求**：dot2api 纯文本 + 工具块 400，此路不通；唯一带
     工具循环的是 **yelixir-dev/dots2api**（提示词 JSON 桥，2026-12-14 源码核实，详见
     §2 该项目小节）。链路 Claude Code → llmux `/v1/messages` → chat 上游 → dots2api
     已确认协议兼容（llmux chat 转换不发 `strict`、tool_choice 映射兼容），但无真流式、
     每轮分钟级、JSON 信封不合规即 502、配额是否真不计 deep-work 未验证。本地 PoC 是
     下一步；要稳定的 Claude Code 体验，llmux 已在线的 Codex 原生路径仍是更优解。
2. **直接反代 Astra**（不经 Dots）：free-astra / free-gpt-api 基于 Prism 会话，
   但 2026-09-17 后停滞，依赖 Prism 随时可封；**不建议生产依赖**。
3. **所有方案共同的根本风险**：协议全部非官方（OpenAI 未开放 Dots API），ChatGPT 侧
   一改动即失效；额度由套餐决定，反代项目**不创造额度** —— 套餐耗尽反代也拿不到东西。
4. **与 llmux 的关系**：若未来要给 llmux 加"Dot 作为上游账户"，可参考 dot2api 的
   MCP 2.0 事件模型（请求/认领/回答/取消），而不是直接集成 —— 它的传输层（MCP Events）
   需要公网 HTTPS 入口，与 llmux 现有账户模型（出站直连上游）不同构。
5. 如果"反代"的真实诉求是"要一个可自托管的 always-on agent"而非接官方 Dot，
   `AFK-surf/Comma`（839★，AGPL）是现成的开源自托管替代。

## 6. 订阅要求与使用方法（2026-12-14 补）

### dot2api：需要订阅（Dots 本身就要）

- **前提**：Dots 只对 **ChatGPT Pro / Business Premium** 开放（Free/Plus 完全无），
  dot2api 反代的是你自己的 Dot —— 所以**必须先有订阅和一个 Dot**。它只是把套餐额度
  暴露成 API，**不创造额度**（额度机制见 §3）。
- **部署**（需公网 HTTPS —— Dot 从 OpenAI 网络连入；服务只监听 loopback :8788，
  前面要放 TLS 反代）：
  ```bash
  git clone https://github.com/Pluviobyte/dot2api.git && cd dot2api
  docker compose build
  docker compose run --rm dot2api init
  docker compose run --rm dot2api setup   # 输出 api_key + dot_token，只显示一次（只存指纹）
  docker compose up -d
  ```
  源码路线：Python 3.11+ 与 `uv`（`uv sync --frozen --no-dev` → `dot2api init/setup/serve`）。
- **接入 Dot**：走 **ChatGPT 官方的自定义 MCP 连接器**（Plugins → Add → Create custom
  MCP server）—— 地址 `https://<域名>/mcp`，`dot_token` 作 bearer；连接器发不了认证头时
  用 `DOT2API_CAPABILITY_URLS=1` 走 `/mcp/<dot_token>`。然后让 Dot 监听队列 `dot` 的
  `task.available` 事件，并给一段常驻指令（列任务→claim→回答→complete；完整提示词
  在 `docs/dot.md`）。
- **调用**：`POST /v1/chat/completions`（OpenAI）或 `/v1/messages`（Anthropic），
  `Authorization: Bearer <api_key>`，`model` 任意值。客户端 timeout 要大于
  `DOT2API_COMPLETION_TIMEOUT`（默认 300s），或 `stream:true` 用保活帧撑连接。
- **为什么它被认为"安全"**：X 上"完全安全不封号"的说法有依据 —— 它**不逆向 web UI、
  不碰 OpenAI 凭据**，走的是 ChatGPT 官方支持的自定义 MCP 连接器 + 公开 MCP 2.0 Events
  协议。但这仍是把订阅能力挪作 API 用途，ToS 边界并未官方确认，风险不是零。
- **安全警告**：持 `api_key` 的任何人都能 prompt 你的 Dot（可能触及已连接应用）——
  key 只发给"与你同等信任"的调用方。

### free-astra / free-gpt-api：不需要付费订阅（Prism 免费账号即可）

- **前提**：一个登录的 `prism.openai.com` 会话；README 称免费账号即可
  （Prism 报告 `entitlements: not_required`）+ 本地 `codex` CLI 已登录。
- **用法**：
  ```bash
  git clone https://github.com/Zhao73/free-astra && cd free-astra
  ./install.sh                    # 首次：会话、模型列表、接线
  codex exec --model prism-astra "fix the failing test"
  ```
- **实质限制**（README 列了四条绕行 + 多条硬限制）：
  - 整个对话必须塞进**一条消息**（历史轮全丢）；模型要伪装成"只产出下一个 JSON 动作的
    非执行组件"；Codex 的 ~60KB developer instructions 默认剥离（`PRISM_KEEP_INSTRUCTIONS=1` 保留）；
    sandbox token 要预热，冷启动要几分钟然后 504。
  - **无流式、无 token 计费**；会话过期（约 12h，自动刷新需 chrome-use CLI + Prism 项目 URL，
    手动 `./install.sh --resession`）。
  - **Prism allowlist 无预警变动**：`gpt-6-astra` 曾一天内从可用变成
    `400: Unsupported assistant model`，项目靠自动替换到仍可用的模型兜底。
  - README 自己警告"Accounts have been restricted for less"（已有账号被限制的先例）。
- **状态**：两个项目 2026-09-17 后都无 push，停滞；依赖的 Prism 通道随时可封。
  **适合实验，不适合生产依赖。**

### 一句话对比

- 有 Pro/Business 订阅、想把 **Dot 的 agent 能力**接进自己的自动化 → dot2api（官方 MCP
  连接器路径，最不容易封号，但慢、纯文本、单发）。
- 没有订阅、只想白嫖 **Astra 模型本身** → free-astra 一类 Prism 方案（免费账号即可，
  但通道随时断、已停滞、有封号先例）。

## 5. 信息来源与局限

- 2026-12-14 经 anysearch skill（batch_search）+ GitHub API/README（raw）抓取；
  星标/push 为当日快照。内置 WebSearch 本会话失效，改用用户指定的 anysearch。
- "各项目如何反代"来自其 README 自述，未逐一实测；dot2api 的限制条目尤其详尽，
  可信度较高但同样未验证。
- "无官方 Dots API"依据：社区在 openai/codex 的 status API feature request（#51898）
  与各 README 的"unofficial"自述；不排除 OpenAI 后续开放。
- **额度机制**来自第三方报道（littlemagic8、juejin、ithome），非 OpenAI 官方文档；
  具体数字（如 Pro $2,500 credit、10 月 29 日限额）需核官方条款。
- "dot2api 是热点项目"依据：X 上热传（"无限 Astra 来了，开源 dot2api，完全安全不封号"）
  + ★222（同类最高）；但未核其实际可用性/稳定性。