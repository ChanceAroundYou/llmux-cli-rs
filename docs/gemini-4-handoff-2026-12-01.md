# Gemini 4（账户 69 / gemini-pro / Antigravity）交接报告

> 日期：2026-12-01（CST, UTC+8）。本文只整理已有实测与配置状态，不要求任何操作。
> 涉及生产：OpenWrt 路由器上的 OpenClash（mihomo）、`openwrt.xiaokubao.space/llmux` 网关、
> 容器 `llmux`、NAS 日志 `~/HD/openwrt/log-archive/llmux/`。

## 0. 一句话结论

**Gemini 4 已能通过线上 llmux 正常使用**（账户 69，`provider_id = category = gemini-pro`，
Antigravity 渠道）。当前唯一决定"能不能通"的变量是**出口 IP**：同样的请求，SG / 日本
Akari / 美国 FDC 段回 `403 UNSUPPORTED_LOCATION`，日本 AWS 段（节点「日本高速04」）回 200。
`谷歌服务` 组目前被手动固定在「日本高速04」，Gmail / YouTube 等 Google 流量一并改道日本。

---

## 1. 当前可用状态

### 1.1 账户

| 字段 | 值 |
|---|---|
| 账户 id | 69 |
| `provider_id` / `category` | `gemini-pro` / `gemini-pro` |
| 渠道 | Antigravity：`https://daily-cloudcode-pa.googleapis.com/v1internal` |
| 项目 | `gemini_project` 非空（Code Assist 项目，非凭据） |
| 凭据 | `gemini_auth_json`（AES-GCM 密文）+ 镜像到加密列 `api_key`；刷新走 `gemini_auth::ensure_fresh` |

### 1.2 线上二进制与仓库

- 四处 md5 全等：`50b85c321bca688a4565dd7ba0289490`
  （本地 `target/release/llmux` = `deploy/llmux` = 远程 `/root/docker/llmux/llmux` =
  容器 `/usr/local/bin/llmux`）。
- 容器：`StartedAt = 2026-12-01T12:05:13Z`，`restarts = 0`（部署后检查值）。
- 仓库：采集状态时 `HEAD = origin/main = d9ccb3ed014b7c3b930c13a90a6fe58cef8e9ce6`（本轮无
  代码提交）。本文档自身是一个 docs-only 提交（不 push、不改线上 binary），因此以它之后的
  `git log` 为准时 HEAD 会比 `d9ccb3e` 多一条 `docs:` 提交；`origin/main` 仍是 `d9ccb3e`。
- 注意：`50b85c32` 与上一版 `85e40892` **源码相同**，仅 GNU build-id 的 96 字节不同
  （同尺寸 14,111,824 B，嵌入 UI 资源 hash 一致）。不要把它当成"多了新提交"。

### 1.3 已实测通过的全链路（线上）

| 场景 | 结果 | 证据 |
|---|---|---|
| 35 工具 / 517,833 B / 非流式 `/v1/chat/completions` | **200**，`content = "OK"`，耗时 9.4s | `usage_logs` **745862**：`model=gemini-4-hydrogen-high`、`requested_model=gpfam-verify`、`success=1`、`input_tokens=93157`、`output_tokens=30`、`latency_ms=9395`（21:07:25） |
| 工具调用流式 `/v1/messages` | 200，`stop_reason: tool_use`；`tool_use.id` 内携带 `__sig_` 签名段（实测 id 约 655 字符） | `usage_logs` 744659（19:28:52，`is_stream=1`，`success=1`，`model=gemini-4-hydrogen-medium`） |
| 第二轮 `tool_result` 回放（含 `thought_signature` 往返） | 200，`end_turn`，返回 "The current temperature in Paris is 18°C." | 744644（19:27:17，非流式，in 206 / out 27）；19:28:49–19:30:40 另有多次 200（如 744663 / 744669 / 744670 / 744673） |

> 时间线说明：19:27–19:30 的流式/回放验证跑在 `85e40892` 上；21:07 的 517 KB 验收跑在
> `50b85c32` 上。两者源码一致（HEAD `d9ccb3e`），因此可以合并看作"当前代码"的实测。
> 744662 那条 `truncated: done=false empty=false chunks=1` 是测试在收到 `tool_use` 后
> **主动断流**造成的记录，不是上游失败。

---

## 2. 不通的判据（核心）

### 2.1 上游原文

llmux 侧表现为 HTTP 502，body 是上游 403 原文的封装：

```json
{"error":{"code":502,"message":"Provider returned 403 Forbidden: {\n  \"error\": {\n    \"code\": 403,\n    \"message\": \"Your current account is not eligible for Gemini Code Assist for individuals because it is not currently available in your location.\",\n    \"status\": \"PERMISSION_DENIED\",\n    \"details\": [\n      {\n        \"@type\": \"type.googleapis.com/google.rpc.ErrorInfo\",\n        \"reason\": \"UNSUPPORTED_LOCATION\",\n        \"domain\": \"cloudaicompanion.googleapis.com\",\n        \"metadata\": { \"uiMessage\": \"true\", \"error_number\": \"1008\" }\n      }\n    ]\n  }\n}\n","type":"upstream_error"}}
```

判据要点：`PERMISSION_DENIED` + `reason: UNSUPPORTED_LOCATION` + `error_number: 1008`。
它**不是**协议/转换错误，发生时通常 1–5 秒内就返回、`input_tokens = 0`。

### 2.2 出口 IP 与结果（2026-12-01 实测矩阵）

同一份 517,833 B / 35 工具非流式请求，`model=gpfam-verify → account 69`：

| 出口节点（OpenClash） | 出口 IP | IP 归属 | 结果 | `usage_logs` |
|---|---|---|---|---|
| 「备用日本1」（`⚙ 谷歌自动` 选中） | `66.90.98.38` | Singapore，FDCservers（AS30058） | **403 UNSUPPORTED_LOCATION** | 20:12–20:17 的 745234–745308（8 条 403） |
| 「日本-2」 | `5.34.220.12` | Tokyo JP，Akari Networks（AS38136） | **403 UNSUPPORTED_LOCATION** | 745801（21:02:04） |
| 「美国洛杉矶01｜流媒体」 | `23.237.50.28` | Los Angeles US，FDCservers（AS30058） | **403 UNSUPPORTED_LOCATION** | 745830（21:04:02） |
| **「日本高速04｜BGP｜CUCM」** | **`52.198.23.234`** | **Tokyo JP，Amazon AWS 段** | **200** | **745862（21:07:25）** |

**结论：国家不是唯一判据。** 同样是日本：Akari 的 `5.34.220.12` 被拒，AWS 的
`52.198.23.234` 通过；美国 FDC 段也被拒。Google 的"location"判定包含 IP 段 / ASN
属性（机房、VPN、住宅等），不能只看 GeoIP 国家名。

补充：节点「备用日本1」是 CF/中转型节点，**同一个节点的出口 IP 会漂**：20:12 时是
`66.90.98.38`（SG），21:00 左右再测变成 `5.34.220.11`（Tokyo JP）。所以"某个节点能通"
不能作为长期结论，只有具体出口 IP 段可复现。

### 2.3 判据方法（可复现）

`daily-cloudcode-pa.googleapis.com` 的规则链是：

```
RuleSet google-force → 谷歌服务（Selector） → 谷歌节点（Selector） → 具体节点
```

实测 `/connections` 里该域名的 `chains` 为 `["🇯🇵 日本-2", "谷歌节点", "谷歌服务"]`。

**Google 侧实际看到的出口 IP**（与 Code Assist 走同一条链，因为该域名命中
`google-force` / GeoSite google）：

```bash
# 在路由器上执行；toolbox.googleapps.com 属于 Google，命中 google-force → 谷歌服务
curl -s -H 'content-type: application/json' \
  https://toolbox.googleapps.com/apps/browserinfo/info/
# 返回 JSON 里的 remoteAddr 就是 Google 侧看到的源 IP（本次成功时为 52.198.23.234）
```

其他对照命令（在路由器上；secret 不要打印/入库）：

```bash
SEC=$(sed -n 's/^secret:[[:space:]]*//p' /etc/openclash/main.yaml | head -1)
# 组当前选择
curl -s -H "Authorization: Bearer $SEC" http://127.0.0.1:9090/proxies \
  | python3 -c 'import sys,json;d=json.load(sys.stdin)["proxies"];print("谷歌节点:",d["谷歌节点"]["now"],"| 谷歌自动:",d["⚙ 谷歌自动"]["now"])'
# 规则里 google 相关命中
curl -s -H "Authorization: Bearer $SEC" http://127.0.0.1:9090/rules \
  | python3 -c 'import sys,json;[print(r["type"],r["payload"][:40],"->",r["proxy"]) for r in json.load(sys.stdin)["rules"] if "google" in str(r.get("payload","")).lower()]'
```

**注意**：`api.ipify.org` 命中的是 `RuleSet external-proxy-domain → 手动选择`，**不是**
Google 链路。用它测出口 IP 时，要先把 `手动选择` 临时指到 `谷歌节点` 才能代表 Code Assist
的出口；本次就是这样测的，测完已恢复 `手动选择 = 主节点`。

### 2.4 两类失败必须分开

| 类型 | 典型签名 | 判定 | 处理 |
|---|---|---|---|
| **出口位置拒绝**（当前问题） | 502 包 403；`UNSUPPORTED_LOCATION`、`error_number 1008`；1–5s 返回；`input_tokens=0` | 换出口节点/IP 段；用 §2.3 的 browserinfo 核对 Google 侧 IP | 网络侧（OpenClash），不要改转换器/重试逻辑 |
| **llmux 转换层缺陷**（已修复，勿重复排查） | `400 INVALID_ARGUMENT ... missing a thought_signature ... position N`；`400 ... Schema proto ...`；`/v1/messages` 流式 502/空响应 | 见 §3 的四个已修点与回归测试 | 代码已修，HEAD `d9ccb3e` 包含 |

---

## 3. 已经解决、不要重复排查的四个点

> 以下四点都有 commit、回归测试与线上实测。接手时如果看到相同的错误签名，先确认
> 线上 binary 是否仍是 `50b85c32…` / HEAD 是否仍是 `d9ccb3e`，再考虑是否回归。

### 3.1 Antigravity 渠道迁移（`106008c`）

- `106008c feat(core): migrate gemini-pro to Antigravity transport`（2026-11-30）。
  同期提交：`952d1a4`（server 路由）、`ed3eeda`（Hub 身份）、`4c9d723`（Gemini 4 目录）。
- 旧通道：`cloudcode-pa.googleapis.com` + Gemini CLI 客户端身份（`User-Agent` /
  `x-goog-api-client`）。`docs/gemini-pro-subscription-account-guide.md` 记：**旧
  Gemini CLI / Code Assist 通道对个人订阅于 2026-06-18 起不再服务**；实测 UA 不对时
  上游回 `403 no valid license`（另一种空 project 形态是 403 `SUBSCRIPTION_REQUIRED`）。
- 现在走 Antigravity：`daily-cloudcode-pa.googleapis.com/v1internal`，`User-Agent:
  antigravity/hub/...`，请求包 `{model, project, request}`，模型目录来自账户级
  `:fetchAvailableModels`（无静态表）。
- 判据：现在同一账户的 `:fetchAvailableModels` 与 `:generateContent` 均可 200；
  不要再把 UA 改回 Gemini CLI 形态。

### 3.2 工具 JSON Schema 清洗（`5ef4a97`）

- `5ef4a97 fix: sanitize OpenAI tool schemas for Gemini Schema proto`（16:24）。
- 症状：带 `$schema` / `$ref` / `const` / 联合类型 / `exclusiveMinimum` 等字段的
  OpenAI 工具定义被 Gemini Schema proto 拒绝，表现为 400（噪点很像上游协议问题）。
- 修复：发送前按 Gemini Schema 白名单清洗。
- 判据：本次 35 工具、517,833 B 的请求（`$schema`、`$ref`、`const`、联合类型
  `["string","null"]` 全部在场）在 `50b85c32` 上返回 **200**（745862）。若再出现
  400 schema 错误，先看是否走了别的上游（普通 `gemini` API-key 账户不走这条清洗）。

### 3.3 `/v1/messages` 流式 `gemini-pro`（`7402193`）

- `7402193 feat: stream Gemini Pro responses to /v1/messages`（16:24）。
- 症状：Anthropic 流式入口打到 Gemini 上游时返回 502 / 空流（缺 SSE → Anthropic
  转换器）。
- 修复：新增 Gemini SSE → Anthropic 事件流转换。
- 判据：744659（19:28:52，`is_stream=1`、`success=1`）拿到 `tool_use`；
  `stop_reason: tool_use`。744662 的 `truncated ... chunks=1` 是测试主动断流。

### 3.4 `thoughtSignature` 往返（`d405546`）

- `d405546 fix: carry Gemini thought signatures across tool-call turns`（18:38）。
- 症状：工具回环的第二轮报
  `400 INVALID_ARGUMENT: Function call is missing a thought_signature in functionCall
  parts ... position N`；单轮/拨测正常 → "拨测没挂但聊不了"。
- 根因：Chat/Anthropic 协议没有签名字段，客户端只回传 tool call id，签名与上游
  `functionCall.id` 一起丢失。
- 修复：上游签名 base64url 编进 `tool_use.id`（`{upstream_id}__sig_{b64}`），回程解码
  还原到 `functionCall` part；无签名历史退回上游无条件接受的占位常量
  `skip_thought_signature_validator`。实现在
  `crates/llmux-core/src/proxy/gemini_openai.rs` 的 `encode_tool_id` / `decode_tool_id`。
- 判据：回归测试 `tool_call_id_carries_signature_for_multi_turn_replay`、
  `history_without_signature_gets_the_upstream_accepted_sentinel`、
  `streaming_tool_chunk_id_carries_signature`；线上 tool_use id 含 `__sig_`，第二轮
  回放 200（744644 等）。本地全量测试：34 套 / 766 passed（HEAD `d9ccb3e`）。

---

## 4. 待处理事项（交给接手 agent）

1. **出口策略影响面**：`谷歌服务` 是路由器上所有 Google 流量的策略组，当前手动固定在
   「日本高速04｜BGP｜CUCM」。Gmail / YouTube / Google 登录等一并走日本；Google 侧看到的
   账户 69 出口地区变为日本东京（`52.198.23.234`）。这是**手动 pin**，正常 `AUTO_MODE`
   下外层组应挂 `⚙ 自动`；provider 重建（`pool_nodes`/`xh_selector`）后若该节点不在新
   表里，内核可能回落到自动组，需要复核。
2. **只给 llmux / Code Assist 定向出口**：可行方向是给
   `daily-cloudcode-pa.googleapis.com`（或整个 `cloudcode-pa`）加一条**更靠前**的规则，
   指向专用策略组（组内只放已验证出口段的节点），不影响 Gmail/YouTube。注意本项目仓库
   的既有经验：自定义规则会被 `yml_rules_change.sh` 的组名白名单过滤，必须在
   `xh_apply` 之后回注；新组必须在规则注入前已存在；改动本身属于生产网络变更，需要人批准。
   另一条路是 llmux 增加 **按账户/按上游的 egress proxy**（代码改动 + 新字段 + UI），
   当前没有这个能力。
3. **订阅额度 vs API 计费可见性**：llmux 登录时展示 `loadCodeAssist` 得到的 tier 名称
   （登录结果）；账户页的余额查询读 Antigravity `:retrieveUserQuotaSummary`（与
   `agy -p /quota` 同源，按模型组返回每周 / 5 小时剩余比例），可看到数字窗口。
   `usage_logs` 可以按账户统计请求数/ token（近 30 天账户 69：102 次请求、40 次成功，
   39.22%，口径同 `health.rs` 的 30 天窗口），但**不能**证明扣的是订阅额度而不是 API 账单。
   要确认只能登录 Google 账户的用量页人工核对（需用户本人参与）。官方文档口径：
   Google AI Pro 的 Code Assist 为 1500 请求/用户/天（2026-11-30 调研值，使用前复核）。
4. **面板本身未实测**：`/api/health` 公开、200；`/api/dashboard` 与
   `/api/models/summary` 返回 401 `{"error":"Unauthorized"}` —— 它们要求
   `llmux_session` 会话 cookie（HS256，7 天滑动），当前没有会话。已用与 `health.rs`
   相同的 SQL 直接核对口径（30 天总请求 374244、成功 351592 = 93.95%；账户 69
   102 次请求、40 次成功），数字随流量增长会漂。要真测面板，需先从 UI 登录拿 session（**不要**去读 master.key / 管理员密码
   来伪造会话，除非用户明确授权）。
5. **模型变体**：`gemini-4-hydrogen` **裸名在该账户上是 `disabled=true`**，必须落到
   `-xhigh` / `-high` / `-medium` 等变体。别名绑定家族名即可，effort 选档：
   `reasoning_effort` low→`-low`/1024、medium→`-medium`/8192、high→`-high`/16384、
   xhigh→`-xhigh`/32768（OpenAI 入口）；变体缺失时按最近低档回落。裸名直连会 404/不可用，
   不要把它当成路由 bug。
6. **OpenClash 状态回滚**：见 §5.2。当前是"成功后的保留状态"，不是原状态；要回自动组
   见 §5.2 的命令。

---

## 5. 回滚与状态快照

### 5.1 OpenClash 改动前快照（2026-12-01 21:0x 读取，CST）

原始文件曾保存在本机 `/tmp/oc_snapshot_before.json`（**重启即失**），以下为正文副本：

| 组 | type | 原始 `now` | 原始 `fixed` |
|---|---|---|---|
| 谷歌服务 | Selector | `谷歌节点` | `None` |
| 谷歌节点 | Selector | `⚙ 谷歌自动` | `None` |
| ⚙ 谷歌自动 | Fallback | `🇯🇵 备用日本1` | `''` |
| 探测谷歌 | Selector | `🇯🇵 日本-2` | `None` |
| 手动选择 | Selector | `主节点` | `None` |
| 主节点 | Selector | `⚙ 主池自动` | `None` |
| ⚙ 主池自动 | Fallback | `🇯🇵 备用日本1` | `''` |

本次改动只有一处是"保留的"：

- **`谷歌节点`：`⚙ 谷歌自动` → `🇯🇵日本高速04|BGP|CUCM`**（成功分支保留）。
- `手动选择` 曾临时指向 `谷歌节点` 用于测出口 IP，已恢复 `主节点`（复核过）。
- `探测谷歌` 未动（仍是脚本自己选的 `日本-2`）；`⚙ 谷歌自动`/`主节点`/`⚙ 主池自动` 未动。

当前（21:16）复核：

```
谷歌服务: now=谷歌节点 fixed=None
谷歌节点: now=🇯🇵日本高速04|BGP|CUCM fixed=None
⚙ 谷歌自动: now=🇯🇵 备用日本1 fixed=''
探测谷歌: now=🇯🇵 日本-2 fixed=None
手动选择: now=主节点 fixed=None
主节点: now=⚙ 主池自动 fixed=None
```

### 5.2 OpenClash 回滚命令（需要人批准后才执行）

只改运行时选择，不改文件、不重启：

```bash
# 在路由器上；把 谷歌节点 恢复挂回自动组
SEC=$(sed -n 's/^secret:[[:space:]]*//p' /etc/openclash/main.yaml | head -1)
curl -s -o /dev/null -w '%{http_code}\n' -X PUT \
  -H "Authorization: Bearer $SEC" -H 'Content-Type: application/json' \
  -d '{"name":"⚙ 谷歌自动"}' \
  'http://127.0.0.1:9090/proxies/%E8%B0%B7%E6%AD%8C%E8%8A%82%E7%82%B9'
```

恢复后应复核 `谷歌节点 now = ⚙ 谷歌自动`；若需要原出口 IP 段，注意「备用日本1」的出口
可能回到 SG（66.90.x / FDC 段）并重新触发 403。

### 5.3 deploy / 远程回滚文件与 md5

本地 `deploy/`：

| 文件 | md5 | 说明 |
|---|---|---|
| `deploy/llmux` | `50b85c321bca688a4565dd7ba0289490` | 当前线上 binary |
| `deploy/llmux.rollback` | `85e40892e0691a0a0feae626dd6060f0` | 本次部署前运行的那份（回滚锚点） |
| `deploy/llmux.rollback.pre-85e40892` | `85e40892e0691a0a0feae626dd6060f0` | 带标识副本 |
| `deploy/llmux.rollback.pre-fix-75113f0a` | `75113f0a12b9f3a9e18d534cc772b1b3` | 带标识副本 |
| `deploy/llmux.bak-20261201-164211` | `ea6e0e003c8d4ff65193602d06512ea9` | 最早一份（用户预期锚点） |
| `deploy/llmux.bak-20261201-191806` | `75113f0a12b9f3a9e18d534cc772b1b3` | 部署脚本备份 |
| `deploy/llmux.bak-20261201-200152` | `85e40892e0691a0a0feae626dd6060f0` | 部署脚本备份 |

远程 `/root/docker/llmux/`：

| 文件 | md5 |
|---|---|
| `llmux` | `50b85c321bca688a4565dd7ba0289490` |
| `llmux.rollback` | `85e40892e0691a0a0feae626dd6060f0` |
| `llmux.rollback.pre-85e40892` | `85e40892e0691a0a0feae626dd6060f0` |
| `llmux.rollback.pre-fix-75113f0a` | `75113f0a12b9f3a9e18d534cc772b1b3` |
| `llmux.rollback.pre-antigravity` | `0b91e0e24ff9c06917e8b539be71f945`（11-30 旧锚点） |
| `llmux.bak-20261201-164211` | `ea6e0e003c8d4ff65193602d06512ea9` |
| `llmux.bak-20261201-191806` | `75113f0a12b9f3a9e18d534cc772b1b3` |
| `llmux.bak-20261201-200152` | `85e40892e0691a0a0feae626dd6060f0` |

另有更早的 `llmux.cache-diagnostics-20261014`、`llmux.new-20261012-1655`（未参与本次）。

回滚命令（需人批准）：

```bash
ssh router 'cd /root/docker/llmux && cp llmux.rollback llmux && docker compose build && docker compose up -d'
```

### 5.4 别名与 usage_logs 现状

- 别名总数 **9**；`gpfam%` **0**（临时验证别名 337/338 均已删除，0 行）。
- usage_logs 清理（2026-12-01，单事务，断言通过）：
  - 删除 5 行：`736737`、`736738`、`736740`、`736741`（`gpfam-verify`）、`737283`（`gpfam-logcheck`）。
  - **保留 `736739`**：账户 63、`requested_model = 'os'`，不是验证记录。
  - 删除时断言：总行数 `374077 → 374072`，账户 69 `103 → 98`。
  - 报告时（21:16）总行数 `374773`、账户 69 `105`（之后的真实流量与本次 3 次验收尝试）。
- `model_test_results`、账户配置、凭据、别名配置均未改动。

---

## 6. 接手 agent 的硬边界

- **不得**改订阅 URL / 订阅内容、防火墙、DNS 规则、密钥；**不得**重启 OpenClash 或
  llmux（需要人批准）；**不得**删除数据（usage_logs 行、别名、账户）未经批准。
- 换出口、对外发布、部署、push 均需当次人批准。本仓库**禁止开 PR**；允许的 push 只有
  用户授权的 fork（`origin = ChanceAroundYou/llmux-cli-rs`），不推 upstream。
- **不做伪装类手段**：不伪造 header、不改 geo、不伪装客户端身份来过位置检查。
- 改动 OpenClash 只用运行时选择（`PUT /proxies/<组>`），不改文件、不 reload；改完必须
  复核 `now`/`fixed` 并记录。
- 任何 403 `UNSUPPORTED_LOCATION` 先按 §2.3 核对 Google 侧出口 IP，再决定是否换节点；
  不要先改 llmux 代码或加超时。

---

## 7. 证据索引（便于复核）

- `usage_logs`：745862（200 / 93157 in / 30 out / `gemini-4-hydrogen-high`）、
  745801 与 745830（403）、745234–745308（SG 段 403）、744644/744659/744658–744673
  （工具流式与回放）。
- 生产日志：`~/HD/openwrt/log-archive/llmux/llmux.log.<日期>-<后缀>`（按小时，旧小时
  已 gzip，用 `zgrep`）。
- 代码：`crates/llmux-core/src/proxy/gemini_openai.rs`（`encode_tool_id`/`decode_tool_id`）、
  `crates/llmux-core/src/code_assist.rs`、`crates/llmux-core/src/gemini_catalog.rs`。
- 设计文档：`docs/gemini-pro-subscription-account-guide.md`（Antigravity 迁移、变体选档、
  风险与"仍需真实账号验收"清单）。