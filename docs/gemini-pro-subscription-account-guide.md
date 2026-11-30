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
  "model": "gemini-4-neon",
  "userAgent": "antigravity",
  "requestType": "agent"
}
```

请求头带 `Authorization: Bearer <token>`、`Content-Type: application/json` 和公开的
Antigravity 客户端 `User-Agent`；不再发送 Gemini CLI 的 `x-goog-api-client`。
控制面（`loadCodeAssist` / `onboardUser`）的 metadata 是
`{"ideType":"ANTIGRAVITY"}`。响应和每条 SSE chunk 都从 `{response: ...}` 拆包后再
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
OAuth client id / secret 是公开的 Antigravity 安装型应用常量，默认内置，可用
`GEMINI_OAUTH_CLIENT_ID` / `GEMINI_OAUTH_CLIENT_SECRET` 覆盖；其中不包含任何用户凭据。
Scope 为 `cloud-platform`、`userinfo.email`、`userinfo.profile`、`aicode`、`cclog`、
`experimentsandconfigs`。

## 存储与刷新

`accounts.gemini_auth_json` 存整份 OAuth JSON 的 AES-GCM 密文；access token 同时镜像
进既有加密列 `api_key`，供传输层直接使用；`gemini_project` 存明文项目 id（非凭据）。
刷新由 `gemini_auth::ensure_fresh` 统一处理，覆盖真实流量请求前、401 后、加载模型、
拨测、别名保存校验和聚合探活；刷新时同一条 SQL 写回两列凭据，失败保留旧值。
刷新令牌轮换时保存新值。迁移 0041 把存量账户的固定端点与 provider 名称从
Gemini CLI 改到 Antigravity。

## 模型目录与风险

Antigravity 没有对第三方稳定开放的列模型接口，`gemini_catalog.rs` 是静态目录：
Gemini 4 Neon / Carbon / Hydrogen 及其高推理档，按 2026-11-30 官方模型页与社区
registry 镜像（`CATALOG_DATE`）。Argon 于同日下线，不列入。目录换代需要人工更新并
跑契约测试；系统不会自动创建别名，也不会把订阅账户塞进裸模型名的候选里。

风险（用户已确认接受）：`cloud-platform` scope 较宽；这套通道依赖公开客户端身份
与私有 `v1internal` 端点，属于 Antigravity CLI 预期外用法，已有社区报告称第三方
插件触发过账号风控，存在 ToS / 封号可能。实现上只做最小暴露：凭据加密、短会话、
日志与错误体不回显任何 token / code / verifier，不向 `~/.gemini` 或任何外部系统
同步凭据。

## 仍需真实账号验收

以下只能在用户本人参与时验证，不能用测试替身代替：登录并确认邮箱/套餐/项目 id、
静态模型清单、原生 Gemini 非流式与流式请求、OpenAI Chat 工具调用，以及订阅额度
确实被扣减（而不是 API 账单）。本轮只做本地实现，不部署、不发起真实账号登录。
