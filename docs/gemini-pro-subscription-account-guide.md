# Google AI Pro（Gemini CLI 订阅）接入说明

> 判据是 `category='gemini-pro'`（同时设 `provider_id='gemini-pro'`）。只有显式创建的这类
> 账户才走 Google 账号订阅额度；普通 API-key 的 `gemini` 账户不受影响，裸 `gemini-*` 模型名
> 不会自动选中订阅账户，必须把别名显式绑定到该账户。

## 端点与协议

账户表单里的 base_url / 各协议 endpoint 对这类账户无效，保存时会被固定为：

| 用途 | 端点 |
|---|---|
| 非流式 | `https://cloudcode-pa.googleapis.com/v1internal:generateContent` |
| 流式 | `https://cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse` |
| 项目 / 套餐探测 | `:loadCodeAssist`（没有项目时走 `:onboardUser`） |

请求体是 Code Assist 包装：`{model, project, user_prompt_id, request: <Gemini generateContent body>}`；
响应和每条 SSE chunk 都从 `{response: ...}` 拆包后再交给现有 Gemini 逻辑。协议强制为 Chat：
即使别名写成 Responses / Messages 也不会拼出不存在的 CA 路径。原生 `/v1beta` 入口和 OpenAI
`/v1/chat/completions` 入口（含流式、工具调用）都走这条后端。

## 登录

界面：账户页新建/编辑 Google AI Pro 账户 → “登录 / 导入”。两条路径：

1. **授权码 + PKCE**（主）：点开授权链接，用 Google AI Pro 账号同意，把浏览器落到
   `https://codeassist.google.com/authcode` 后的授权码（或整条回调 URL）粘回来。服务端校验
   `state`，用内存中的 PKCE verifier 换 token；verifier / 授权码 / token 不落库、不回显、不进日志。
   设备码流程对该 OAuth client 返回 `invalid_client / Invalid client type`，不支持。
2. **导入 `oauth_creds.json`**（兜底）：粘贴 Gemini CLI 的凭据文件内容；必须含
   `access_token` 与 `refresh_token`，否则在发起任何网络请求前就被拒绝。导入只接受粘贴文本，
   不读取服务器本地文件。

登录会话只在内存，15 分钟 TTL，授权码只能提交一次；完成后回显邮箱、套餐名和项目 id。
OAuth client id / secret 是 Gemini CLI 的公开安装型应用常量，默认内置，可用
`GEMINI_OAUTH_CLIENT_ID` / `GEMINI_OAUTH_CLIENT_SECRET` 覆盖；其中不包含任何用户凭据。

## 存储与刷新

`accounts.gemini_auth_json` 存整份 OAuth JSON 的 AES-GCM 密文；access token 同时镜像进既有
加密列 `api_key`，供传输层直接使用；`gemini_project` 存明文项目 id（非凭据）。刷新由
`gemini_auth::ensure_fresh` 统一处理，覆盖真实流量请求前、401 后、加载模型、拨测、别名保存校验
和聚合探活；刷新时同一条 SQL 写回两列凭据，失败保留旧值。刷新令牌轮换时保存新值。

## 模型目录与风险

Code Assist 没有列模型接口，`gemini_catalog.rs` 是静态目录，镜像 Gemini CLI
`defaultModelConfigs.ts` 的 2026-11-30 快照（`CATALOG_DATE`）。目录换代需要人工更新并跑契约测试；
系统不会自动创建别名，也不会把订阅账户塞进裸模型名的候选里。

风险（用户已确认接受）：`cloud-platform` scope 较宽，且私有 Code Assist 端点属于 CLI 预期外
用法，存在 ToS / 账号风控可能；模型可用性和额度以 Google 侧为准。实现上只做最小暴露：
凭据加密、短会话、日志与错误体不回显任何 token / code / verifier，不向 `~/.gemini` 或任何外部
系统同步凭据。真实账号端到端验收（登录、订阅额度扣减、两种入口）尚未在生产完成。
