# Google AI Pro（Antigravity）接入说明

> 判据仍是 `category='gemini-pro'`（同时设 `provider_id='gemini-pro'`）。只有显式
> 创建的这类账户走 Google AI Pro 订阅额度；普通 API-key 的 `gemini` 账户不受
> 影响，裸 `gemini-*` 模型名不会自动选中订阅账户，必须把别名显式绑定到该账户。

本实现走 **Antigravity 通道**：旧的 Gemini CLI / Code Assist
（`https://cloudcode-pa.googleapis.com/v1internal`）对个人订阅已于 2026-06-18
停止服务，Gemini 4 的 Pro/Ultra 权益在 Antigravity。账户类别与双入口保持不变，
只换凭据 client、上游主机和请求身份。

## 端点与协议

账户表单里的 base_url / 各协议 endpoint 对这类账户无效，保存时会被固定为：

| 用途 | 端点 |
|---|---|
| 非流式 | `https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent` |
| 流式 | `https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse` |
| 项目 / 套餐探测 | `:loadCodeAssist`（没有项目时走 `:onboardUser`） |
| 账户可用模型 / 配额 | `:fetchAvailableModels` |

`loadCodeAssist` / `onboardUser` 对个人账户可能返回空 `cloudaicompanionProject`，
此时用 Antigravity Hub 的公共项目 `rising-fact-p41fc` 兜底。**空 project 会以
403 `SUBSCRIPTION_REQUIRED` 失败**，这不是“账号没订阅”；不要据此判断套餐问题。

请求体是 Antigravity agent 信封（要点，不逐字列全）：

```json
{
  "project": "...",
  "requestId": "agent/<session>/<ms>/<trajectory>/0",
  "request": {
    "...": "原生 Gemini GenerateContentRequest",
    "sessionId": "...",
    "labels": { "cascade_id": "...", "model_enum": "MODEL_PLACEHOLDER_M319", "...": "..." }
  },
  "model": "gemini-4-hydrogen-xhigh",
  "userAgent": "antigravity",
  "requestType": "agent"
}
```

请求头带 `Authorization: Bearer <token>`、`Content-Type: application/json` 和
Antigravity Hub 的 `User-Agent`（`antigravity/hub/2.24.0 …`；旧的
`antigravity/cli/1.3.3` 会拿到 403 `SUBSCRIPTION_REQUIRED`）。生成请求不带 Gemini
CLI 的 `x-goog-api-client`。控制面（`loadCodeAssist` / `onboardUser`）的 metadata
是 `{"ideType":"ANTIGRAVITY"}`。响应和每条 SSE chunk 都从 `{response: ...}` 拆包后再
交给现有 Gemini 逻辑。协议强制为 Chat：即使别名写成 Responses / Messages 也不会
拼出不存在的路径。原生 `/v1beta` 入口和 OpenAI `/v1/chat/completions` 入口
（含流式、工具调用）都走这条后端。

## 登录

界面：账户页新建/编辑 Google AI Pro 账户 → “登录 / 导入”。两条路径：

1. **授权码 + PKCE**（主）：点开授权链接，用 Google AI Pro 账号同意，浏览器会
   落到 `http://localhost:51121/oauth-callback`。llmux 跑在远端 Docker，页面打不开
   属正常；复制地址栏整条 URL（或只取 `code`）粘回输入框。服务端校验 `state`，
   用内存中的 PKCE verifier 换 token；verifier / 授权码 / token 不落库、不回显、
   不进日志。设备码流程对该 OAuth client 返回 `invalid_client / Invalid client
   type`，不支持。
2. **导入凭据**（兜底）：粘贴 Antigravity 凭据文件（字段在 `token` 下）或扁平
   OAuth JSON；必须含 `access_token` 与 `refresh_token`，否则在发起任何网络请求前
   就被拒绝。导入只接受粘贴文本，不读取服务器本地文件。

登录会话只在内存，15 分钟 TTL，授权码只能提交一次；完成后回显邮箱、套餐名和项目 id。
OAuth client id / secret 只从环境变量读取：部署时必须设置
`GEMINI_OAUTH_CLIENT_ID` / `GEMINI_OAUTH_CLIENT_SECRET`（Antigravity 安装型应用的
公开常量），仓库里不保存任何值；缺失时登录与 token 刷新会明确报错，不会用空值去
请求。其中不包含任何用户凭据。
Scope 为 `cloud-platform`、`userinfo.email`、`userinfo.profile`、`aicode`、`cclog`、
`experimentsandconfigs`。

## 存储与刷新

`accounts.gemini_auth_json` 存整份 OAuth JSON 的 AES-GCM 密文；access token 同时镜像
进既有加密列 `api_key`，供传输层直接使用；`gemini_project` 存明文项目 id（非凭据）。
刷新由 `gemini_auth::ensure_fresh` 统一处理，覆盖真实流量请求前、401 后、加载模型、
拨测、别名保存校验和聚合探活；刷新时同一条 SQL 写回两列凭据，失败保留旧值。
刷新令牌轮换时保存新值。迁移 0041 把存量账户的固定端点与 provider 名称从
Gemini CLI 改到 Antigravity；迁移 0042 把 `category='gemini-pro'` 但
`provider_id='custom'` 的存量账户归一到 `gemini-pro` —— 否则拨测按 provider type
走通用 Chat 路径，会拼出不存在的 `/v1internal/chat/completions`（404）；迁移 0043
清掉旧静态目录写进 `account_model_cache` 的模型行，避免继续显示 `disabled` 的模型。

## 模型目录与风险

模型清单来自账户级 `:fetchAvailableModels`，不是静态表。同一个
`gemini-4-hydrogen` 在部分账户上是 `disabled=true`；个人订阅账户实测可调用的
是 `gemini-4-hydrogen-xhigh`、`gemini-4-hydrogen-high`、`gemini-4-hydrogen-medium`
等变体。模型页按 `disabled` 过滤并按 id 排序；拿不到清单时写 `error` 走 5 分钟
短退避，而不是回退到可能已经失效的静态表。系统不会自动创建别名，也不会把
订阅账户塞进裸模型名的候选里。

### 对外家族名与 effort 档位

模型页和别名选择器只暴露家族名（`gemini-4-hydrogen`、`gemini-3.8-flash`），
不再把 `-low/-medium/-high/-xhigh` 各列一行。别名照常绑定家族名，不需要额外
层级；真实上游 id 仍留在 `account_model_cache` 和路由内部，折叠只发生在 API
展示层。

请求发往 Antigravity 时，`code_assist::build_request` 用请求里的
`generationConfig.thinkingConfig.thinkingBudget` 选档：

| 预算 | 档位 | 上游模型 |
|---|---|---|
| 未带 | medium（默认） | `family-medium` |
| ≤ 2048 | low | `family-low` |
| ≤ 12000 | medium | `family-medium` |
| ≤ 24000 | high | `family-high` |
| > 24000 | xhigh | `family-xhigh` |

请求档位不存在时按最近的低档回落（例如只有 high/xhigh 时，low 落到 high）。
选中变体后移除 `thinkingBudget`，避免模型档位与预算双重控制；`includeThoughts`
等其它字段保留。OpenAI 入口的 `reasoning_effort` 映射为 low=1024、
medium=8192、high=16384、xhigh=32768，因此 xhigh 能与 high 区分。`sonar`、
`tiered-*` 不是 effort 档位，保持为独立模型；已经绑定具体变体的旧别名行为不变。
路由日志会打印 `🧬 [账户] 家族名 + effort 档位 → 实际变体`。`usage_logs.model`
记的也是实际变体（`ProviderRequest.upstream_model`），不是家族名；`requested_model`
仍是客户端请求的别名/模型名。客户端响应里的 `model` 字段保持请求时的家族名。

### 统一名 `gemini`：三族合一（llmux 自定别名）

gemini-4 三族（hydrogen / neon / carbon）在模型页进一步折成一个统一名
`gemini`（`gemini_catalog::UNIFIED_MODEL`）：三族变体齐备时清单只出一行
`gemini`，缺任一族则退回各自家族名，不用残缺的统一名挡住可用模型。
llmux 里需要建一条别名 `gemini` 绑该账户、target 用 `gemini-4-hydrogen`
（任一族的家族名即可当路由锚点，实际选族在请求时决定）。

请求档位到族的映射（在选族内变体之前先选族）：

| 客户端 effort | thinkingBudget | 族 | 族内变体 |
|---|---|---|---|
| 未带 / none / minimal / low | 无 / 0 / 512 / 1024 | hydrogen | low（无变体时按最近低档→高档回落） |
| medium | 8192 | hydrogen | medium |
| high | 16384 | neon | high |
| xhigh / max | 32768 | carbon | xhigh（无则回落 high） |

注意与单族家族名的差别：单族无预算默认 medium 变体，统一名无预算走
最弱的 hydrogen 族。OpenAI 入口的 `reasoning_effort` 新增 `none`/`minimal`/
`max` 映射（0/512/32768），Responses 入口的 `reasoning.effort` 在转 Gemini
body 时同样认这七档；Anthropic 入口的 `thinking.budget_tokens` 本就按数值
落档，两头一致。

输出上限：上一任务实测（`docs/gemini-cookie-proxy-verification.md` §6f.4）三族
长输出都完整返回同一篇 8892 字符文本，本地记录里各族样本最大值同为
5000 output_tokens——是样本最大值，不是上游硬上限，该文档也未给出按档
不同的数值界。故三族共用一个钳制值 `UNIFIED_MAX_OUTPUT_TOKENS = 5000`：
在 `code_assist::build_request` 里对 `generationConfig.maxOutputTokens`
只压大值、不放大、也不改写更小的请求值。独立 zexadev 账户（72，Cookie
路径）不再是这个别名的目标，统一名只走本账户的 Antigravity OAuth。

风险（用户已确认接受）：`cloud-platform` scope 较宽；这套通道依赖公开客户端身份
与私有 `v1internal` 端点，属于 Antigravity CLI 预期外用法，已有社区报告称第三方
插件触发过账号风控，存在 ToS / 封号可能。实现上只做最小暴露：凭据加密、短会话、
日志与错误体不回显任何 token / code / verifier，不向 `~/.gemini` 或任何外部系统
同步凭据。

## 仍需真实账号验收

以下只能在用户本人参与时验证，不能用测试替身代替：登录并确认邮箱/套餐/项目 id、
账户级模型清单、原生 Gemini 非流式与流式请求、OpenAI Chat 工具调用，以及订阅额度
确实被扣减（而不是 API 账单）。
