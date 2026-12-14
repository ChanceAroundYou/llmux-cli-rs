# Gemini 网页订阅额度 Cookie 反代验证记录（zexadev/gemini-web2api-go，2026-12-14）

> 目标：把 **Google One 的 Gemini 网页/App 订阅额度**（和 Antigravity 是两套独立额度池）
> 经 Cookie 反向代理暴露成 API，补 Antigravity 不足的那部分。
> **本文不涉及 Antigravity**：不碰它的凭据、账户、代码路径，只验证「网页 Cookie → OpenAI/Gemini API」这条路。
>
> Cookie 属完整账户凭据：本文不含任何 cookie / token 值，只记结构与结论。

## 1. 结论先行

| 问题 | 结果 |
|---|---|
| zexadev/gemini-web2api-go 能否跑起来 | ✅ Docker 正常启动，Cookie 导入成功（账户 `health=ok`） |
| 是否吃**付费订阅档**（不是匿名 Hydrogen） | ✅ 真付费证据：`gemini-4-neon`（=3.1 Pro 档）返回 200 且**未降级**；匿名档拿不到它 |
| 生成 / 流式是否可用 | ✅ 非流式 200；流式 SSE 正常（逐 `data:` + `[DONE]`） |
| 与 llmux 现有账户模型是否同构 | ❌ 出口是**网页 Cookie**（非 OAuth / 非 API key），且**无 Anthropic `/v1/messages`** |
| 直连 Claude Code（不经 llmux） | ❌ zexadev 只有 OpenAI + 原生 Gemini + `/mcp`，**无 Anthropic `/v1/messages`** |
| **经 llmux 内建中转喂 Claude Code** | ✅ 端到端跑通（Firefox 新 cookie）：`/v1/messages` 非流式 / 流式 / 工具（含流式工具）经 llmux 翻译，付费档 `gemini-4-neon` 真实命中（§6c） |
| **生产落地（真实 llmux + 常驻 zexadev）** | ✅ 已接入生产 llmux：账户 72 + 别名 `gemweb`/`gemfree` 绑定，常驻 zexadev 容器（`0.0.0.0:8083`，`--restart`），经 `/v1/messages` 真实调 `gemweb` 返回 `model=gemini-4-neon`（§6d）。只增不删，逐项可回滚 |

**一句话**：zexadev 能把网页订阅额度稳定反代成 **OpenAI 兼容 + 原生 Gemini** 接口，账号确为付费档；
它本身不是 Anthropic 兼容，但**经 llmux 的 `Back::MessagesFromChat` 内建中转，可以当 Claude Code 后端**
（工具、流式、多轮 tool 回传都已实测通过），无需另找 Mag1cFall。

## 2. 实测环境

- 镜像：`ghcr.io/zexadev/gemini-web2api-go:latest`（digest `sha256:352e1e27…`，2026-12-14 拉取）
- 容器：非 root（uid 65532），端口 `127.0.0.1:8083`；bind-mount 一次性 `cookie.txt` + 数据目录
- 配置：`strict_model: true`（关键，见 §4）、`log_requests: true`
- 账号：单 Cookie（来自用户提供，`__Secure-1PSID`/`__Secure-3PSID`/`OSID`/`SID`/`SAPISID`
  等 22 个字段齐全），导入后 `/admin/api/cookies` 显示 `status=enabled`、`health=ok`、
  `has_1psidts=true`、`has_osid=true`、10 个 key cookie 全部就位。

## 3. 可连通端点（按代码路由 + 实测标注）

| 端点 | 是否存在 | 本回合是否实测 |
|---|---|---|
| `GET  /v1/models` | 是 | ✅ 200，22 个模型（含 neon/carbon/argon/hydrogen） |
| `POST /v1/chat/completions`（非流式） | 是 | ✅ 见 §4 |
| `POST /v1/chat/completions`（流式 SSE） | 是 | ✅ 见 §5 |
| `POST /v1/responses`（OpenAI Responses 形状） | 是 | 未单独打（路由在 `app.go` 里注册） |
| `POST /v1beta/models/{model}:generateContent`（原生 Gemini） | 是 | 未单独打 |
| `GET  /v1/models/{model}:…`（google-genai 3.x action） | 是 | 未单独打 |
| `POST /mcp` | 是 | 未单独打 |
| `POST /v1/videos` | 是 | 未单独打 |
| `POST /v1/messages`（**Anthropic**） | **否** | —（`grep v1/messages\|anthropic` 全仓 0 命中） |
| `GET  /admin/api/{login,stats,cookies,usage,config,…}` | 是 | ✅ cookies / usage 打到 200 |

## 4. 关键证据：账户到底是不是付费档（strict_model 判别）

`/v1/models` 列出 neon/carbon **只证明「已登录」**——登录态会列出整张目录，不代表有该模型权限。
真正的档位要用 `strict_model` 逼出来：打开它后，若上游把请求**静默降级**成免费模型，
服务端会改回 HTTP 429（而不是 200 掩盖）。

| 请求 `model` | HTTP | 响应要点 | 判读 |
|---|---|---|---|
| `gemini-4-carbon`（=4 Argon 档，Mode 8） | **429** | `{"error":{"code":"model_downgraded","message":"requested 4 Carbon but upstream answered with 4 Hydrogen (account quota for this model is likely exhausted; strict_model is on)","type":"insufficient_quota"}}` | 上游把 4 Carbon 降成了 4 Hydrogen |
| `gemini-4-neon`（=3.1 Pro 档，Mode 3） | **200** | `content:"N_OK"`，`model:"gemini-4-neon"`，**无降级日志** | 真正拿到 3.1 Pro 档 |
| `gemini-4-hydrogen`（=4 Hydrogen，免费登录档） | **200** | `content:"H_OK"` | 免费档本身可用 |

**判读**：
- 账号确为**付费档**——至少 `gemini-4-neon`（3.1 Pro）真实可用、没被降级；匿名态拿不到它。
- `gemini-4-carbon`（4 Argon/Carbon）被降级成 4 Hydrogen。应用提示「该模型账户配额可能已耗尽」，
  但**应用无法区分**是「这个模型本档不含」还是「配额真的用完了」；两种都会表现为同一句降级。
  精确结论到此为止：该账号对 4 Carbon 当前不可用，对 3.1 Pro 可用。

## 5. 流式证据（SSE）

`POST /v1/chat/completions`，`model=gemini-3.6-flash`，`stream=true`，提示「就回 1 到 5 每行一个」：

```
data: {"choices":[{"delta":{"role":"assistant"},"finish_reason":null,...}],...}
data: {"choices":[{"delta":{"content":"1\n2\n3\n4\n5"},"finish_reason":null,...}],...}
data: {"choices":[{"delta":{},"finish_reason":"stop",...}],...}
data: [DONE]
```

SSE 逐块下发 + `[DONE]` 收尾正常。注意：**delta 内容是整段一次性给**（不是逐 token 抖动），
与上游网页一次成型的特点一致——对兼容性没影响，但别指望 token 级流式节奏。

## 6. 实测限制

1. **无 Anthropic `/v1/messages`**：这是与「直接接 Claude Code」目标最大的落差。zexadev 只有
   OpenAI Chat/Responses + 原生 Gemini + `/mcp`。llmux 自己会把 Anthropic↔OpenAI 互转，
   所以「llmux 当上游账户」这条路在协议层不是死路；但若要脱离 llmux 直连，需 Mag1cFall 之类
   带 `/v1/messages` 的实现（**本回合未测**，zexadev 已够用就没有再起第二个）。
2. **付费档模型不全**：4 Carbon/Argon 被降级；实际可用的是 3.1 Pro（neon）与免费系列。
   具体哪些模型"真可用"要逐个过 strict_model 才知道，不要按 `/v1/models` 列表下结论。
3. **凭据形态是网页 Cookie**：不是 OAuth / 不是 API key。它是**整号凭据**——泄露等于交出该
   Google 账户的网页登录态。稳定性依赖上游网页接口，随时可能因 Google 改动失效。
4. **ToS / 风控**：用订阅额度做程序化反代属预期外用法，有账号风控风险（与 llmux 接 Codex/
   Zen 私有后端的风险性质相同）。
5. **并发限速**：`/admin/api/usage` 默认 `rpm=30 / rph=80 / 并发=5`（"直连"代理组）。
6. ⚠️ **续期坑（来自项目 README，直接影响长期可用）**：新版 **Chrome/Edge** 的
   Device Bound Session Credentials 把会话绑在设备上，导致 `__Secure-1PSIDTS`
   （约 30 分钟过期的那张票）**换发会 401** —— Cookie 约半小时后会被当匿名。本次提供的
   Cookie 自带一个有效 `1PSIDTS`，实测 28 分钟内 `health=ok`；但长期续命通常需要
   **用 Firefox 重新登录再导出**，面板「保活」应能看到刷新了 `__Secure-1PSIDTS`。
   这条决定了「能不能长时间稳定吃订阅额度」，不只是能不能跑通。
   **本次实测补充**：Chrome/Edge 那份 Cookie 短时可用，且服务成功轮换了
   `__Secure-1PSIDCC / NID / SIDCC / __Secure-3PSIDCC`；但 DBSC 卡的是
   `__Secure-1PSIDTS`（~30min 票）的续期——所以「Firefox 导出」是长期续命的正解。
   这是项目 README 的结论，我**没有跨天验证** Firefox 导出的长跑；能确认的是
   Chrome 那条短时可用、长跑存疑。且无论哪个浏览器，改密 / 全设备登出 / Google
   安全事件都会直接作废会话，「长期」是月级自动续期，不是永久。
7. **一份 Cookie 只给一个服务**：服务运行期间每 ~10 分钟轮换 `__Secure-1PSIDTS`，
   同一份 Cookie 同时喂给另一个仍在跑的服务，轮换后另一方会掉线。要并行就各登一个独立会话。

## 6b. llmux 内建中转 + 工具调用实测（2026-12-14）

**链路**：Claude Code(Anthropic Messages) → llmux `/v1/messages` →`Back::MessagesFromChat`
（llmux 把 Anthropic 转 OpenAI Chat，回程再转回）→ zexadev `/v1/chat/completions` → Gemini 网页 Cookie。

**llmux 侧**（代码判据）：`crates/llmux-core/src/proxy/anthropic_openai.rs:115`
`anthropic_to_openai_request_with` 会把 `tools` / `tool_choice` / `tool_use` / `tool_result` /
`tool_calls` 全部翻译；`openai.rs` 的 `(Messages, Chat) → Back::MessagesFromChat` 负责回程。
llmux 的翻译层本身是完整的——风险只可能来自上游。

**zexadev/Gemini 网页侧实测（`gemini-4-neon`，带 `tools`）**：

| 场景 | 结果 |
|---|---|
| 非流式 `tool_choice:auto` | `finish_reason=tool_calls`，`tool_calls=[{id,type:function,function:{name:"get_weather",arguments:"{\"city\":\"Beijing\"}"}}]` |
| **流式**（SSE） | delta 里带完整 `tool_calls`（name+arguments），随后 `finish_reason:tool_calls`；另有 `reasoning_content` 思考增量 |
| **tool 结果回传**（assistant 发 call → 回 `role:tool` 结果） | `finish_reason=stop`，`content:"It's currently 5°C and clear in Beijing."` |

**结论**：工具调用不是只能聊天——上游能产出标准 OpenAI `tool_calls`，能流式下发，能接收 tool 结果续轮。
所以经 llmux 内建中转喂 Claude Code（含 Read/Edit/Bash 这类工具循环）**在协议与工具层均可行**。
仍未覆盖：高并发/parallel tool_calls/长工具链的真实 Claude Code 全流程——需接上后跑一轮 agent 任务才算终验。

**接法（账户形态，落地时用）**：llmux 新建 `custom` 账户，`openai_compatible=true`，
`base_url=http://<zexadev-host>:8083/v1`，`api_key=<zexadev sk-…>`，`chat_endpoint=/chat/completions`；
**Google Cookie 只留在 zexadev，不进 llmux**。别名绑定该账户、模型写 `gemini-4-neon`（3.1 Pro 档）。
网络：zexadev 若跑在 LAN，路由器容器回程需 `docker-to-lan-masq`（已在 `/etc/firewall.user`）。

## 6c. 本地端到端联调实测（llmux 内建中转，2026-12-14）

目标：不碰生产 router、不碰用户数据，用**临时本地 llmux**（全新 DATA_DIR，admin/admin，跑完即删）
把 zexadev 配成 `custom` OpenAI 上游，验证 Claude Code 走 `/v1/messages` 经 llmux 翻译到 Gemini。

**可复用配置与启动步骤**（就是本回合用的，照抄即可复现）：
```bash
# 1) zexadev（127.0.0.1:8083，cookie 只喂它，不进 llmux）
docker run -d --name zexadev --user “$(id -u):$(id -g)” \
  -e API_KEY=sk-<任意> -e ADMIN_TOKEN= \
  -p 127.0.0.1:8083:8083 \
  -v /path/cookie.txt:/app/cookie.txt:ro -v /path/zdata:/data \
  ghcr.io/zexadev/gemini-web2api-go:latest \
  --db /data/g.db --port 8083 --cookie-file /app/cookie.txt

# 2) 本地 llmux（临时 DATA_DIR/PORT；--no-tui 必须，且要 </dev/null，否则 TUI 报 os error 6）
DATA_DIR=/tmp/llmuxdata LOG_DIR=/tmp/llmuxlogs ./llmux start --port 18080 --no-tui </dev/null &

# 3) 经 /api 配置（首次全新库：admin/admin；会话 cookie）
POST /api/auth/login            {“username”:”admin”,”password”:”admin”}
POST /api/accounts             {“alias”:”zexadev”,”provider_id”:”custom”,”category”:”custom”,
                                “api_key”:”sk-<zexadev 的 key>”,”base_url”:”http://127.0.0.1:8083/v1”,
                                “openai_compatible”:1,”default_protocol”:”chat”,”is_active”:1,”weight”:1}
                               # base_url 末尾带 /v1，llmux 会自动拼 /chat/completions（不会出现 /v1/v1）
POST /api/models/aliases       {“alias”:”gemweb”,”target_model”:”gemini-4-neon”,
                                “provider_id”:”custom”,”upstream_api”:”chat”}
POST /api/keys                 {“name”:”cc”,”allowed_models”:”*”}   # 返回 sk-llmux-…，给 Claude Code 用

# 4) Claude Code 侧
ANTHROPIC_BASE_URL=http://127.0.0.1:18080   ANTHROPIC_API_KEY=sk-llmux-…   模型名用别名 gemweb
```
（生产落点同理：把 llmux 换成 router 的实例、zexadev 跑在 router 能回程到的地址，其余不变。）

**最终端到端结果（Firefox 新 Cookie，2026-12-14 15:16 导入，15:19 完成）**：

前置：新 Firefox Cookie 导入后，cookie 池 `status=enabled, health=unknown, last_ok=0`；
三轮 E2E 测试后 `health=ok, last_ok=1797232760`（15:19）—— 证明会话有效且服务已消费过。

| 项（全部经 llmux `/v1/messages` → `Back::MessagesFromChat` → zexadev） | 结果 |
|---|---|
| 非流式 | ✅ 200 `type=message, model=gemini-4-neon, stop_reason=end_turn, content=[{type:text,text:”M_OK”}]` |
| 流式文本 | ✅ 200 SSE 事件序 `message_start → content_block_start → content_block_delta → content_block_stop → message_delta → message_stop`，`model=gemini-4-neon`，`stop_reason=end_turn` |
| 工具调用（非流式） | ✅ 两次均 200；15:19 首跑 `stop_reason=end_turn`（`thinking`+`text` 直接作答、未调工具）；15:36 复跑（prompt 加 “Use the tool.”）`stop_reason=tool_use`，含 `tool_use get_weather {"city":"Beijing"}` —— 非流式工具路径已确认，调不调取决于提示 |
| 工具调用（流式） | ✅ `content_block_start`(tool_use, index1, name:”get_weather”) + `input_json_delta partial_json:”{\”city\”:\”Beijing\”}”` + `message_delta stop_reason=tool_use`；完整 SSE 工具调用序列 |

**付费档判定**：响应 `model` 字段是 `gemini-4-neon`（llmux 透传上游实际模型）；且同一模型在
“无 cookie / 匿名”下 zexadev 直接回 400 `…unavailable without a Google account cookie … downgraded to 3.5 Flash-Lite`——
现在返回真实内容，说明命中的确是付费登录态，不是匿名降级。免费/匿名模型不做工具调用，
流式工具用例（④）产出完整 `content_block_start(tool_use) + input_json_delta + stop_reason=tool_use`，
进一步佐证是付费档。

**工具调用行为观察（与 §6b 对照）**：
- §6b（上一轮）：zexadev 直连 `gemini-4-neon` 工具调用产出标准 `finish_reason=tool_calls` + `tool_calls=[{name:”get_weather”, arguments:”{\”city\”:\”Beijing\”}”}]`。
- **15:19 首跑 ③（经 llmux 非流式）**：模型产出 `thinking` + `text`，`stop_reason=end_turn`（**未触发 tool_use**），但给出了天气答案 —— 这是模型行为差异，不是接线问题。
- **15:19 首跑 ④（经 llmux 流式）**：工具调用完整触发，`content_block_start(tool_use, name:”get_weather”) + input_json_delta partial_json:”{\”city\”:\”Beijing\”}” + message_delta stop_reason=tool_use`。
- **15:36 复跑（同一 Firefox cookie 重新导入新容器，prompt 加 “Use the tool.”）**：③ 非流式干净返回 `stop_reason=tool_use` + `tool_use get_weather {"city":"Beijing"}`；④ 流式同样完整触发。非流式工具路径由此补齐确认。

结论：llmux 工具调用翻译路径完整（流式与非流式均有 tool_use 证据）；调不调用工具对提示敏感（温度/措辞），接线层无问题。

**15:36 复跑要点（对前述结论的精确化）**：
- **同一份 Firefox cookie 隔 ~20 分钟重新导入全新 zexadev 容器仍可用**：启动后 `health` 由 `unknown` 转 `ok`，轮换日志 `刷新了 __Secure-1PSIDTS, __Secure-3PSIDTS, __Secure-1PSIDCC`（SIDCC 保活一条 `RotateCookies 429` 限流退避 10 分钟，非致命；`1PSIDTS` 刷新成功）；整套 E2E 后仍 `health=ok fail_count=0`。这修正了早先「服务消费一次、导出就废」的过概括：**Firefox 非 DBSC cookie 的长期 `SID/SAPISID` 能在新实例重新引导出新票**；“一份只喂一个服务”真正指**不能两个活实例同时跑抢轮换**（互相作废对方票、各自 401），实例删掉后用同一导出重新 import 是可以的。
- 临时实例为全新 DB，`/admin/api/config` 读到 `strict_model=false`（§2 的 `true` 属最初调研那个旧 DB）。本节付费档判定不依赖该开关：响应 `model=gemini-4-neon` + 真实内容 + 工具调用为正证据，同日匿名态 400 为负对照。

**cookie 续期（两次实测对照，重要）**：
- Chrome/Edge Cookie：11:16 可用 → 12:45 变 `no SNlM0e`（~30min 的 `__Secure-1PSIDTS` DBSC 票过期；
  服务只能续 `SIDCC/__Secure-1PSIDCC`，续不动 `1PSIDTS`，连续 3 次失败自动停用账号）。
- **Firefox Cookie：导入即 `has_1psidts=true`、三轮 E2E 后 `health=ok`**；Firefox 不受 DBSC 绑定，
  服务能续 `1PSIDTS`，是长期保活的正确来源。结论：**长期用 Firefox 重新登录后导出的 cookie**。

## 6d. 生产接入落地（真实 llmux + 常驻 zexadev，2026-12-14）

目标（用户 Msg 5）：让 Claude Code 经**生产** llmux 的 `/v1/messages` 真正用上 gemini，zexadev 当上游常驻。
约束：只增不删、不动生产既有配置/用户/数据；Google Cookie 只留 zexadev 凭据文件，绝不进 llmux 配置/日志/提交；密钥不回显、不入仓。

### 落地形态（只增项，全部可在界面/API 删除回滚）

| 资源 | 标识 | 关键值 | 创建方式 |
|---|---|---|---|
| zexadev 常驻容器 | `zexadev` | `0.0.0.0:8083`，`--restart unless-stopped` | `docker run`（见下） |
| llmux 上游账户 | id=**72** alias=`zexadev` | `base_url=http://192.168.1.6:8083/v1`, `provider_id=custom`, `openai_compatible=1`, `default_protocol=chat`, `is_active=1` | `POST /api/accounts` |
| 模型别名 | id=**341** `gemweb` | `target_model=gemini-4-neon`, `account_ids=[72]`, `upstream_api=chat` | `POST /api/models/aliases`（带 `id`） |
| 模型别名 | id=**342** `gemfree` | `target_model=gemini-3.6-flash`, `account_ids=[72]`, `upstream_api=chat` | 同上 |
| Claude Code 用 key | `sk-llmux-d33a…`（值不回显） | `allowed_models=*` | `POST /api/keys` |

**账户必须显式绑 `account_ids=[72]`**：`provider_id=custom` 而无 `account_ids` 会在所有 custom 账户（含 Copilot）间轮转——首次创建踩了这个坑，日志显示 `account=Copilot`。绑定后固定走 72。
**更新别名必须带 `id`**：不带 `id` 的 `POST /api/models/aliases` 是「编辑别人」语义，返回 `success=None` 且不生效，还会撞「名字已被别名 #341 占用」。带 `id` 才是编辑自己。

### 网络接线（router 容器 → 本机 zexadev）

- zexadev 必须绑 `0.0.0.0:8083`（不是 `127.0.0.1`），否则 router 容器回程不可达。
- router 的 llmux 容器经 **`docker-to-lan-masq` SNAT**（`/etc/firewall.user`，`-s 172.18.0.0/16 -d 192.168.1.0/24 -o br-lan`）访问 LAN 主机 `192.168.1.6`（= home.xiaokubao.space = 本 Proxmox VM）。实测容器→`http://192.168.1.6:8083/v1/chat/completions` 返回 **HTTP 200**。
- **账户 base_url 用 LAN IP `http://192.168.1.6:8083/v1`，不用 nginx 反代路径**。原因：nginx `home.xiaokubao.space/zexadev/` 反代对 **POST** 返回 **405 Not Allowed**（GET `/zexadev/v1/models` 却 200）——未深查根因，LAN IP 直通绕过，不影响功能。nginx 配置 `/home/xiaokubao/docker/nginx/conf.d/home/zexadev.conf` 已就位（留作未来用），但当前生产账户不走它。

### 常驻容器启动方式

```bash
docker run -d --name zexadev --restart unless-stopped \
  -e API_KEY=sk-llmux-zexadev -e ADMIN_TOKEN= \
  -p 0.0.0.0:8083:8083 \
  -v ~/.config/zexadev-data/cookie.txt:/app/cookie.txt:ro \
  -v ~/.config/zexadev-data:/data \
  ghcr.io/zexadev/gemini-web2api-go:latest \
  --db /data/g.db --port 8083 --cookie-file /app/cookie.txt
```
- **以 root 跑**（去掉 `--user`）：distroless root 读不了 uid 65532 的 600 文件（`permission denied`），故凭据副本放 `~/.config/zexadev-data/cookie.txt`。
- ⚠️ 该副本是 **chmod 644（world-readable）**——为让 root 容器读到的妥协；后续应改 600 并让容器以匹配 uid 跑，或挂载时指定更严权限。
- ⚠️ 数据卷 SQLite 报 `[retention] failed: attempt to write a readonly database (8)`——`/data` 卷权限警告，**非致命**，服务正常出内容；可后续修卷属主。

### 真实生产调用确认（经 `/v1/messages`）

经生产 llmux `/v1/messages` 调 `gemweb`（→ account 72 → router 容器 → LAN IP → 常驻 zexadev → Gemini 网页 cookie）：

```
type=message  model=gemini-4-neon  stop_reason=end_turn  content=[{type:text, text:"LAN_OK"}]
```

`model=gemini-4-neon` 是上游透传的真实模型（匿名态会降级），确认命中**付费登录档**，全链路打通。

### Claude Code 接入配置（用户可直接用；key 值不回显）

```bash
ANTHROPIC_BASE_URL=https://openwrt.xiaokubao.space/llmux
ANTHROPIC_API_KEY=sk-llmux-…   # POST /api/keys 生成，仅本地保存，不入仓/不回显
# 模型名：gemweb（付费 gemini-4-neon）或 gemfree（gemini-3.6-flash）
```
Claude Code 发 Anthropic Messages → llmux `Back::MessagesFromChat` 翻 OpenAI Chat → zexadev `/v1/chat/completions` → Gemini 网页 cookie。

### 改了什么 / 如何回滚（全部只增，逐项独立可撤）

| 改动 | 回滚 |
|---|---|
| 账户 id=72 | `DELETE /api/accounts/72`（或界面删除） |
| 别名 341/342 | `DELETE /api/models/aliases/341`、`/342`（或界面删除） |
| Claude Code key | `DELETE /api/keys/<id>`（或界面删除） |
| 常驻容器 | `docker rm -f zexadev`（停掉 `--restart`）；数据卷 `~/.config/zexadev-data/` 可保留或删。当前以 `--user 1028:100` 跑（匹配文件属主） |
| nginx 反代 | 删 `/home/xiaokubao/docker/nginx/conf.d/home/zexadev.conf` + 从 `servers/home.conf` 移除 `include` 行 + `nginx -s reload`。当前生产账户走 LAN IP，不走 nginx |

**未触碰**：生产 llmux 既有账户/别名/用户/数据、Antigravity 凭据与项目、router 上任何既有配置。所有改动都是新增资源，删掉即回到接入前状态。

### 遗留项处理（2026-12-14 已修）

1. **nginx `/zexadev/` 404 根因已查清并修复**：`zexadev.conf` 文件存在但**未被 `home.conf` include**（`servers/home.conf` 的 server block 逐个 include `home/*.conf`，但列表里没有 `zexadev.conf`）。已在 `home.conf` 第 22 行加 `include /etc/nginx/conf.d/home/zexadev.conf;`，nginx reload 后 HTTPS 路径 `/zexadev/v1/chat/completions` 返回 **200**（用 `Authorization: Bearer sk-llmux-zexadev`）。
   - **注意**：nginx 只监听 443（ssl），测试时须用 `https://` + `Host: home.xiaokubao.space`，用 `http://127.0.0.1` 打 80 端口会 404（无对应 server block）。
   - 当前生产账户 base_url 仍走 LAN IP（`http://192.168.1.6:8083/v1`），nginx 路径留作备用。

2. **凭据副本权限已收紧**：`~/.config/zexadev-data/cookie.txt` 从 644 改为 **600**（`-rw-------`）。容器改为以 `--user 1028:100` 跑（匹配宿主机文件属主），不再需要 world-readable。

3. **SQLite readonly 警告已消除**：容器以 uid 1028 跑，与 `/data` 卷属主一致，日志无 `readonly database` 警告（2026-12-14 16:43 起 5 分钟内 0 次）。

**重建后验证**：经生产 llmux `/v1/messages` 调 `gemweb` 返回 `model=gemini-4-neon, content=LAN_OK`，付费档仍命中，全链路通。

### 6e. 活体复核（2026-12-14 17:19 CST）

对 §6d 落地做一次独立活体复核，全部重新取证。

**容器状态**（`docker inspect zexadev`）：
```
Status=running  StartedAt=2026-12-14T08:42:50Z
User=1028:100   Restart=unless-stopped
Binds=[.../cookie.txt:/app/cookie.txt:ro, .../zexadev-data:/data]
```
宿主卷属主 `1028:100 (xiaokubao:users)` 与容器 `User=1028:100` **一致**（只读 `g.db` 读写权限问题的根治机制）。

**经 llmux `/v1/messages` 真实调用**（全部经生产 llmux → account 72 → LAN IP → zexadev）：

| 用例 | 结果 | 关键字段 |
|---|---|---|
| 非流式 | ✅（首次瞬时失败，重试命中，见下） | `type=message model=gemini-4-neon stop=end_turn content=[text:PAID_NONSTREAM] usage={in:8,out:4}` |
| 流式 | ✅ | 事件序完整 `message_start → content_block_start → content_block_delta → content_block_stop → message_delta → message_stop`；`model=gemini-4-neon`；拼接文本 `1\n2\n3` |
| 工具调用（`tool_choice` 强制） | ✅ | `stop_reason=tool_use`；`tool_use name=get_weather input={"city":"Tokyo"}`；`model=gemini-4-neon` |

> ⚠️ **非流式首次返回**：`{"error":"upstream error: cookie 池里 1 个账号都不可用（最后一个：Get https://gemini.google.com/app: EOF）"}`。这是**瞬时** EOF——紧接着的流式请求用同一 cookie 成功，重试非流式也立即返回 `PAID_NONSTREAM`。不是凭据失效，是上游/网络单体抖动，重试即恢复。

**三个遗留项现状复核**（均仍成立）：
- nginx `/zexadev/v1/models` → **HTTP 200**（`https://` + `Host: home.xiaokubao.space`）。
- cookie 副本 `-rw-------`（600），属主 `xiaokubao:users`。
- SQLite readonly：容器启动至今 **0 次**，`[retention] failed` **0 次**。

**结论**：容器 running、属主匹配、链路通、付费档 `gemini-4-neon` 命中（非流式/流式/工具三入口），三个遗留项全部维持修复态。

## 6f. 挡位 / thinking / 上下文实测（2026-12-14 17:30 CST，直连 zexadev）

方法：直连本机常驻 zexadev `http://192.168.1.6:8083`，用一套 reasoning 题（bat-and-ball Classic）各打一次小请求，记录响应形状。以下结论范围**仅限这条网页代理路径**（`gemini.google.com` 会话），不是 Gemini 官方 API 的行为。

### 6f.1 挡位映射（见 §4，此处只补全）

§4 已有 `strict_model` 判别表：`gemini-4-neon`（3.1 Pro 档）200 未降级、`gemini-4-carbon`（4 Argon 档）429 `model_downgraded` 降成 4 Hydrogen、`gemini-4-hydrogen`（免费登录档）200。

登录态 `/v1/models` 共 22 个模型。其 `description` 字段原文给出语义（本轮实测拉取，节选）：

| ID（部分） | description 原文语义 |
|---|---|
| `gemini-4-carbon`（别名 `gemini-4-argon`） | 4 Carbon "most complex work"；PAID/Ultra；免费号被切成 4 Hydrogen |
| `gemini-4-neon`（别名 `gemini-3.1-pro`） | 4 Neon "deeper analysis"；PAID/Ultra |
| `gemini-4-hydrogen` | 免费登录档（免费号可用）；付费档额度耗尽时的落点 |
| `gemini-3.6-flash`（及 `3.7`/`3.8`） | 默认 Flash 路线，登录后实际指向 4 Hydrogen |
| `gemini-3.5-flash-lite` | 最快最轻；登录免费号时反而给 4 Hydrogen |
| `gemini-canvas` / `gemini-image` / `gemini-music` / `gemini-video` | Canvas HTML / 生图(Nano Banana) / 生乐(Lyria) / 生视频(Veo) |

### 6f.2 thinking 实测结论

同题（`A bat and a ball cost $1.10 total...`）直连三发：

| 请求 | `model` 回传 | 响应关键字段 | 内容 |
|---|---|---|---|
| A) `gemini-4-neon`（无后缀） | `gemini-4-neon` | `reasoning_content` 存在，`reasoning_tokens=9`，`content="0.05"` | 正确答案 |
| B) `gemini-4-neon-thinking`（带后缀） | `gemini-4-neon-thinking` | `reasoning_content` 存在，`reasoning_tokens=11` | 正确答案 |
| C) `gemini-4-neon` + `"reasoning_effort":"high"` | `gemini-4-neon` | 与 A 相同，无报错，`reasoning_tokens=9` | `content="$0.05"` |

判定：
1. **带不带 `-thinking` 都有内部推理回传**——A/B 均返回 `reasoning_content`，tokens 仅差 2。"没带 thinking = 不会思考" 在这条路径上**错**。网页端永远在算，只是量由模型槽位决定。
2. **思考深度的档位是模型 ID 后缀，不是参数**：无后缀=普通档、`-thinking`=High（扩展思考）、`-thinking-medium`（仅 `argon` 有）= 中档且服务端思考**不回传** `reasoning_content`。
3. **当前 neon-thinking / argon-thinking 的 High 已被上游掐掉**（`/v1/models` 描述原文：*"the request slot that stops Neon from hanging disables High"*），实际回落普通档。上表中 B 的 tokens 11 ≈ A 的 9 与之自洽。**当前真正在跑思考档的是 `gemini-4-argon-thinking-medium`。**
4. **OpenAI 的 `reasoning_effort` 参数对这条路径无效**：C 传了 `"high"`，请求不报错，但 `reasoning_tokens` 仍是 9（与 A 完全一致）。zexadev 不把它映射到网页模型槽位——要调深度就换模型 ID 后缀。

### 6f.3 上下文大小

- **zexadev 不报 `context_length`**：本轮实测 `GET /v1/models` 22 个模型**无一含该字段**（每项只有 `id`/`object`/`created`/`owned_by`/`description`）。
- **llmux 内置表也不覆盖 `gemini-4-*`**：`crates/llmux-core/src/context.rs` 只登记 `gemini-3* → 1M`。`gemini-4-neon` 等查不到 → llmux 不填 `context_length` 字段（裸模型）；`gemini-3.6-flash` 命中 `gemini-3` 显示 1M —— **那是 llmux 查表的结果，不是上游承诺**（上游没报）。
- ~~**网页代理的真实窗口上限未测**~~ → **已在 §6f.4 实测并修正**：内联窗口 ≈128KB，超过转附件。公开资料称 Gemini 3 Pro API 标称 1M 输入，但**这条 cookie 网页代理的内联窗口不是 1M**。

### 6f.4 进一步实测：挡位到底差在哪 + 真实上下文口径（2026-12-14 19:40 CST）

方法：直连本机 zexadev `http://192.168.1.6:8083`（Bearer = zexadev 内部 key），逐挡位打多类任务，读 `usage`/`model`/`reasoning_content`；上下文用「头针 + 中间针 + 尾针」埋进填充文本做召回测试；再拉代理自身 `/admin/api/*` 与解包二进制（`gemini-web2api` 2026-12-04 版）核对机制。以下结论**仅限这条网页代理路径**，不是官方 API。

#### (a) 能力差异：小任务上测不出差别，挡位差的是「权限/配额」不是「质量」

同一组题各打一遍，全挡位**答案全对**：

| 任务（标准答案） | neon | carbon | hydrogen | 3.6-flash | argon-thinking-medium | 3.5-flash-lite | neon-thinking |
|---|---|---|---|---|---|---|---|
| 火车行程分钟数（985） | 985 | 985 | 985 | 985 | 985 | 985 | — |
| CRT 同余（654） | 654 | 654 | 654 | 654 | 654 | 654 | 654 |
| 1..1,000,000 数字 7 出现次数（600000） | 600000 | 600000 | 600000 | — | — | 600000 | — |
| 多跳注入/排放求时间（45） | 45 | — | — | — | — | 45 | — |
| 长输出 1..2000 全列（8892 字符） | 完整 stop | 完整 | 完整 | — | — | 完整 | — |

- **`reasoning_tokens` 全挡位恒在 9–14**（含 `-thinking`、`-thinking-medium`）——这是网页代理回传的**被归一化过的小推理迹**，不随挡位/后缀增大。即：**无法用 `reasoning_tokens` 观察思考深度差异**，和 §6f.2 一致。
- 长输出各档都 `finish_reason=stop`、完整 8892 字符，**无输出长度截断差异**。
- 结论：这些难度下（含 CRT、计数、多跳、长输出）**各挡位输出质量无可测差异**。挡位的实质差别是**能不能拿到该模型**（entitlement）与**配额**，见下。

各挡位语义（`/v1/models` 的 `description` 原文，实测拉取）：4 Hydrogen = 免费登录档（付费额度耗尽的落点）/ 4 Neon = "deeper analysis"，PAID/Ultra（别名 3.1 Pro，上游已把 3.1 Pro 换成 4 Neon）/ 4 Carbon = "most complex work"，PAID/Ultra（别名 4 Argon，上游把 4 Argon 改名 4 Carbon；免费号被静默切 Hydrogen）/ 3.5 Flash-Lite = 最快最轻（匿名可用）。`-thinking` 后缀 = 扩展思考；但**当前 neon/argon 的 High 被上游掐掉**（描述原文 *"the request slot that stops … from hanging disables High"*），实际回落普通档；真正在跑思考档的是 `gemini-4-argon-thinking-medium`（服务端思考、不回传 `reasoning_content`）。

#### (b) 上下文口径修正：内联 ≈128KB，超过走「附件上传」，不是真 1M 内联窗口

从二进制解包核对（`gemini-web2api` 内嵌设置定义 + 日志串）：

- 设置项 `max_prompt_bytes`（"Prompt 字节上限"，默认 **128000**，可配 0–10,000,000）。其 hint 原文：*"上游的墙实测在约 13 万 UTF-8 字节，按字节算跟语言无关（同字节数下中英文表现一致，而 token 数差 1.9 倍）。不拦的话上游从尾部静默截断，被吃掉的正是刚问的那句。"*
- 本实例对**超过 128000 字节的 prompt 不回 400，而是转成 `message.txt` 附件上传**：日志 `[context] prompt N 字节超过 128000，已转成附件 message.txt`，走 `上传 start / 上传附件` 流程，模型按「读文件」处理。

所以存在**两条完全不同的路径**，我前几轮把两者混为一谈了，这里修正：

| 路径 | 触发条件 | 上限证据 |
|---|---|---|
| **内联 prompt** | ≤ `max_prompt_bytes`（默认 128000 字节 ≈ 32k 英文 token） | 上游就在 ~128KB 处从**尾部静默截断**（不拦的话） |
| **附件上传** | > 128000 字节 → `message.txt` | 本轮实测头/尾/中针在 **1,681,748 token（7.4MB）**仍全部召回；中针在 ~453k token 也召回 |

探顶实测（`gemini-4-neon`，每个尺寸把头针 `STARTCODE-ALPHA-7391` / 中间针 `MIDCODE-BRAVO-5510` / 尾针 `ENDCODE-OMEGA-2846` 埋进良性填充，要求按序复述）：

| prompt_tokens（zexadev tiktoken 口径） | 请求体 | 头/中/尾针召回 | 耗时 |
|---|---|---|---|
| 28,690 → 274,055（5 档） | ~160KB–1.1MB | 头尾全召回 | 17–38s |
| 453,497 | ~1.8MB | 头/中/尾**全召回** | 41.6s |
| 1,046,012 / 1,182,232 | 4.4 / 5.2MB | 头尾全召回 | 66–88s |
| 1,318,462 / 1,500,092 / 1,681,748 | 5.8–7.4MB | 头尾全召回 | 70–84s |

**关键判读**：这些「召回」走的是**附件路径**，证明的是「网页后端能吞下多 MB 的文本附件、且不会简单地从尾部丢内容」——**不等于内联上下文窗口有 1.6M**。真正的内联窗口仍约 128KB。注意 `prompt_tokens` 是 zexadev 用 tiktoken cl100k 计的数字（启动横幅），非 Gemini 原生分词。

#### (c) 副作用（必须记录）：本轮探顶把账号「5 小时网页用量窗口」打满

连续十几笔 MB 级附件请求后，`gemini-4-neon` 开始对**哪怕极小**的请求都回 `upstream error: upstream returned no content frame (raw ~272 bytes)`，`RotateCookies` 也 429。核对：

- `/admin/api/cookies`：账号 #1 `health":"ok"`、`fail_count:0`、`last_error:""`、`last_ok_at=19:13:38`——**cookie 未失效**。
- `/admin/api/stats?hours=1`：`gemini-4-neon` 25 次请求、`prompt_tokens=17,367,051`（1 小时）——用量异常放大。
- `/admin/api/usage`：代理自身限流未触顶（`rph 36/80`、`rpm 0/30`、`inflight 0`）。

结论：**代理限流没到，是上游 Google 按账号的网页用量窗口被打满**（代理 hint 明写「网页端用量按 5 小时窗口算」）；属**自愈**，窗口滚过后恢复，cookie 本身健康。代价：这段时间生产 `gemweb` 别名（经 llmux 打 neon）会临时 502。**测上下文时务必控量**，别拿生产账号连发大附件请求。

## 7. 与调研结论的一致性

| 调研结论（上轮） | 本回合实测 | 是否一致 |
|---|---|---|
| zexadev 是 Go 静态二进制 + SQLite + Cookie 池 + 管理面板，`--cookie-file` 播种 | 完全吻合（distroless 非 root，admin 接口齐全） | ✅ |
| 走 OpenAI 兼容 + 原生 Gemini，**不含 Anthropic** | 确认：无 `/v1/messages` | ✅（关键，影响 Claude Code 用途） |
| 免费档匿名只给 `gemini-3.6-flash`/`3.5-flash-lite`；登录后目录变大 | 登录后 22 个模型，含 neon/carbon/argon | ✅ |
| 付费档靠上游静默降级，需 `strict_model` 才能识别真实档位 | `strict_model` 逼出 429 `model_downgraded`，正是设计用途 | ✅ |
| Mag1cFall 是带 Anthropic 的备选 | 未测（zexadev 已满足 OpenAI/Gemini 需求，未触发备选） | 未验证 |

## 8. 对 llmux 的落点（建议，非本次改动）

- 若只想给 llmux 加一个「Gemini 网页订阅额度」上游账户：zexadev 的 **OpenAI `/v1/chat/completions`**
  可被 llmux 当普通 OpenAI 兼容上游接（llmux 自己再做 Anthropic↔OpenAI 翻译）。
- 但账户凭据是 Cookie，与 llmux 现有的「API key / OAuth」账户模型不同构，需要单独一类账户
  存储 Cookie 并处理续期（Cookie 会过期，`__Secure-1PSIDTS` 会轮转）。
- 直连 Claude Code（不经 llmux）则需要有 `/v1/messages` 的实现（Mag1cFall 待验证）。

## 9. 清理与当前状态

**临时验证实例（§6b/§6c）**：
- 临时本地 llmux 已停；zexadev 容器 `gce2e` 已删；端口 `:18080` 已释放。
- 临时目录 `/tmp/gce2e`（含一次性 cookie 副本、临时 DATA_DIR、证据 json）已删。

**生产落地（§6d，当前仍在跑）**：
- 常驻 zexadev 容器 `zexadev`（`0.0.0.0:8083`，`--restart unless-stopped`，`--user 1028:100`）——**故意保留**，是上游。
- 生产 llmux 资源：账户 72、别名 341/342、Claude Code key——**故意保留**，只增项。
- nginx `/zexadev/` 反代配置已就位且**已生效**（`home.conf` 已 include `zexadev.conf`），但当前生产账户仍走 LAN IP，nginx 路径留作备用。

**保留的凭据文件**：
- `~/.config/llmux-verify/gemini-cookie.txt`（chmod 600，Firefox 版本）——用户凭据原件。
- `~/.config/zexadev-data/cookie.txt`（chmod 600，已收紧）——常驻容器读的副本，容器以 `--user 1028:100` 跑匹配属主。

**未触碰**：生产 llmux 既有账户/别名/用户/数据、Antigravity 凭据与项目、router 既有配置。
所有改动都是新增资源，逐项可删回滚（见 §6d 回滚表）。
