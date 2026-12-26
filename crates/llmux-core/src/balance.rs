//! Account balance / usage probing for upstream providers.
//!
//! Ported (protocol logic) from steipete/CodexBar's per-provider fetchers:
//! DeepSeek balance API, GitHub Copilot internal quota, OpenRouter credits,
//! CommandCode billing cookies, OpenCode `_server` private RPC.
//!
//! Auth lives in the existing encrypted `api_key` column: Bearer keys for
//! deepseek/openrouter/copilot(GitHub OAuth token), raw `Cookie:` header
//! strings for commandcode/opencode.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use base64::Engine;
use hmac::{Hmac, Mac};
use sha1::Sha1;

/// How long a single upstream probe may take (per request).
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Which balance backend an account speaks, detected from its endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceKind {
    DeepSeek,
    Copilot,
    OpenRouter,
    CommandCode,
    OpenCode,
    OpenCodeGo,
    OpenCodeZen,
    Api123,
    Teamorouter,
    Bailian,
    ChatGPT,
    OpenAI,
    NewApi,
    /// Google AI Pro subscription (`category=gemini-pro`) via Antigravity.
    Antigravity,
}

impl BalanceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::Copilot => "copilot",
            Self::OpenRouter => "openrouter",
            Self::CommandCode => "commandcode",
            Self::OpenCode => "opencode",
            Self::OpenCodeGo => "opencode-go",
            Self::OpenCodeZen => "opencode-zen",
            Self::Api123 => "api123",
            Self::Teamorouter => "teamorouter",
            Self::Bailian => "bailian",
            Self::ChatGPT => "chatgpt",
            Self::OpenAI => "openai",
            Self::NewApi => "newapi",
            Self::Antigravity => "antigravity",
        }
    }
}

/// Resolve which balance backend to use for an account. The explicit
/// `balance_provider` column (set from the account form dropdown) wins; host
/// sniffing is only a fallback so pre-existing accounts keep working.
pub fn detect_kind(provider_id: &str, endpoints: &[&str], balance_provider: &str) -> Option<BalanceKind> {
    let explicit = balance_provider.trim().to_lowercase();
    // Explicit form choice is authoritative — including "none" (= probing disabled),
    // which must not fall through to host sniffing.
    if !explicit.is_empty() {
        return match explicit.as_str() {
            "deepseek" => Some(BalanceKind::DeepSeek),
            "copilot" => Some(BalanceKind::Copilot),
            "openrouter" => Some(BalanceKind::OpenRouter),
            "commandcode" => Some(BalanceKind::CommandCode),
            "opencode" => Some(BalanceKind::OpenCode),
            "opencode-go" | "opencode_go" => Some(BalanceKind::OpenCodeGo),
            "opencode-zen" | "opencode_zen" | "zen" => Some(BalanceKind::OpenCodeZen),
            "api123" => Some(BalanceKind::Api123),
            "teamorouter" => Some(BalanceKind::Teamorouter),
            "bailian" | "dashscope" | "aliyun" | "aliyun-bailian" => Some(BalanceKind::Bailian),
            "chatgpt" | "chatgpt-plus" | "codex" => Some(BalanceKind::ChatGPT),
            "openai" | "openai-api" => Some(BalanceKind::OpenAI),
            "newapi" | "new-api" | "new_api" => Some(BalanceKind::NewApi),
            "antigravity" | "gemini-pro" | "gemini_pro" | "agy" => Some(BalanceKind::Antigravity),
            _ => None, // "none"/unknown → disabled
        };
    }
    // Fallback for pre-existing accounts: provider_id first, then endpoint hosts.
    let pid = provider_id.trim().to_lowercase();
    match pid.as_str() {
        "deepseek" => Some(BalanceKind::DeepSeek),
        "copilot" | "github-copilot" => Some(BalanceKind::Copilot),
        "openrouter" => Some(BalanceKind::OpenRouter),
        "commandcode" | "command-code" => Some(BalanceKind::CommandCode),
        "opencode" => Some(BalanceKind::OpenCode),
        "opencode-go" | "opencode_go" | "go" => Some(BalanceKind::OpenCodeGo),
        "chatgpt" | "chatgpt-plus" | "codex" => Some(BalanceKind::ChatGPT),
        "openai" => Some(BalanceKind::OpenAI),
        "gemini-pro" | "gemini_pro" | "antigravity" | "agy" => Some(BalanceKind::Antigravity),
        // Host sniffing: the UI creates accounts with provider_id='custom',
        // so the endpoint host is the real signal.
        _ => endpoints.iter().find_map(|ep| {
            let host = url::Url::parse(ep)
                .ok()?
                .host_str()
                .map(|h| h.to_lowercase())?;
            let low = ep.to_lowercase();
            match host.as_str() {
                h if h.contains("deepseek.com") => Some(BalanceKind::DeepSeek),
                h if h.contains("api.github.com") || h.contains("copilot") => {
                    Some(BalanceKind::Copilot)
                }
                h if h.contains("openrouter.ai") => Some(BalanceKind::OpenRouter),
                h if h.contains("commandcode.ai") => Some(BalanceKind::CommandCode),
                h if h.contains("opencode.ai") => {
                    if low.contains("/go") || low.contains("/zen/go") {
                        Some(BalanceKind::OpenCodeGo)
                    } else {
                        Some(BalanceKind::OpenCode)
                    }
                }
                h if h.contains("api123go.com") => Some(BalanceKind::Api123),
                h if h.contains("teamorouter.cn") => Some(BalanceKind::Teamorouter),
                h if h.contains("dashscope.aliyuncs.com")
                    || h.contains("bailian.aliyuncs.com")
                    || h.contains("aliyuncs.com")
                    || h.contains("maas.aliyuncs.com") =>
                {
                    Some(BalanceKind::Bailian)
                }
                // ChatGPT 订阅用量（wham/usage）与 OpenAI 管理 API（organization/costs）
                // 分居两个主机，按 host 分派。detect 的 explicit 分支「none 也算显式」
                // 语义不变：只有 balance_provider 为空时才会走到这里。
                h if h.contains("chatgpt.com") => Some(BalanceKind::ChatGPT),
                h if h.contains("api.openai.com") => Some(BalanceKind::OpenAI),
                h if h.contains("cloudcode-pa.googleapis.com") => Some(BalanceKind::Antigravity),
                _ => None,
            }
        }),
    }
}

// ─── Normalized result shape ────────────────────────────────────────────────
// {
//   "provider": "deepseek", "ok": true,
//   "summary": "¥123.45",              ← headline string
//   "detail": "Paid ¥100.00 / Granted ¥23.45",
//   "windows": [ {"label":"Premium","percent":43.2,"resets_in_sec":3600,"resets_at":1790000000000} ],
//   "rows": [ {"label":"Used","value":"$12.00"} ]
// }

fn ok_result(kind: &str, summary: String, detail: String, windows: Value, rows: Value) -> Value {
    json!({
        "provider": kind,
        "ok": true,
        "summary": summary,
        "detail": detail,
        "windows": windows,
        "rows": rows,
    })
}

fn err_result(kind: &str, msg: &str) -> Value {
    json!({ "provider": kind, "ok": false, "error": msg })
}

/// Pick the credential for balance probing: the dedicated balance-auth field
/// (cookie/token for Copilot/CommandCode/OpenCode) wins; the account's upstream
/// API key is the fallback. Caller must decrypt before calling.
pub fn balance_credential<'a>(balance_auth_decrypted: &'a str, api_key_decrypted: &'a str) -> &'a str {
    if balance_auth_decrypted.is_empty() {
        api_key_decrypted
    } else {
        balance_auth_decrypted
    }
}

/// 选凭据时该用 `api_key` 还是 `balance_auth`（cookie/token）？两种情况用 key：
///
/// 1. **cookie 为空** —— 只能用它，即 `balance_credential` 原本的回落语义；
/// 2. **opencode-go 且 key 是 `sk-` 形态** —— Go usage API（`/zen/go/v1/usage`）是 Go
///    额度的权威源。cookie 只是「只能网页登录」账号的兜底：它的 `_server` subscription
///    RPC 对部分账号返回 `null`，会掉进 billing 的 lite 兜底，把有额度的 Go 账号误报成
///    按量计费账号。
///
/// ponytail: 这就是「cookie 优先、空则回落 key」的完整判据。调用方**不要**再自己写一遍
/// 回落 —— 2026-09-15 漏掉第 1 条导致 5 个 auth 为空的账号拿着空凭据探测，静默返回空余额。
pub fn balance_uses_api_key(kind: BalanceKind, balance_auth: &str, api_key: &str) -> bool {
    balance_auth.is_empty() || (matches!(kind, BalanceKind::OpenCodeGo) && looks_like_api_key(api_key))
}

/// Fetch and normalize the balance for one account. Never fails with Err on
/// upstream problems — those become `{"ok":false,"error":...}` payloads so the
/// caller can still cache them.
///
/// `use_api_key` records **where the credential came from** (`balance_uses_api_key`),
/// not what it looks like: New API reads the wallet with a user access token and
/// token quota with an account API key, and both may share a prefix. Other kinds
/// ignore it.
pub async fn fetch_balance(
    kind: BalanceKind,
    credential: &str,
    use_api_key: bool,
    endpoints: &[String],
) -> Value {
    match kind {
        BalanceKind::DeepSeek => fetch_deepseek(credential).await,
        BalanceKind::Copilot => fetch_copilot(credential).await,
        BalanceKind::OpenRouter => fetch_openrouter(credential, endpoints).await,
        BalanceKind::CommandCode => fetch_commandcode(credential).await,
        BalanceKind::OpenCode => fetch_opencode_by_cookie(credential, BalanceKind::OpenCode).await,
        BalanceKind::OpenCodeGo => {
            if looks_like_api_key(credential) {
                // Try Go API first; on any error fall back to Cookie path.
                match fetch_opencode_go_api(credential).await {
                    Ok(v) => Ok(v),
                    Err(_) => fetch_opencode_by_cookie(credential, BalanceKind::OpenCodeGo).await,
                }
            } else {
                fetch_opencode_by_cookie(credential, BalanceKind::OpenCodeGo).await
            }
        }
        BalanceKind::OpenCodeZen => fetch_opencode_zen(credential).await,
        BalanceKind::Api123 => fetch_api123(credential, endpoints).await,
        BalanceKind::Teamorouter => fetch_teamorouter(credential, endpoints).await,
        BalanceKind::Bailian => fetch_bailian(credential, endpoints).await,
        BalanceKind::ChatGPT => fetch_chatgpt(credential, endpoints).await,
        BalanceKind::OpenAI => fetch_openai(credential, endpoints).await,
        BalanceKind::NewApi => fetch_newapi(credential, use_api_key, endpoints).await,
        BalanceKind::Antigravity => fetch_antigravity(credential).await,
    }
    .unwrap_or_else(|e| err_result(kind.as_str(), &e.to_string()))
}

fn looks_like_api_key(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.contains('=') || t.starts_with("Fe26.") || t.starts_with("auth=") {
        return false;
    }
    // op_*/sk-* and similar; bare tokens are long.
    (t.starts_with("op_") || t.starts_with("sk-") || t.len() > 28) && !t.contains(' ')
}

/// Normalize a raw balance-auth input into a proper `Cookie:` header value.
///
/// - If the user pasted a bare `__Secure-…=VALUE`, this preserves it verbatim.
/// - If they pasted a full `Cookie:` multi-pair string, it is preserved.
/// - If they pasted just the raw value (no `=`), it is wrapped as
///   `__Secure-commandcode_prod_.session_token=<value>` for CommandCode or
///   `auth=<value>` for OpenCode/Go/Zen (detected from `kind`).
pub fn normalize_credential_for_kind(kind: BalanceKind, raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.contains('=') {
        return t.to_string();
    }
    match kind {
        BalanceKind::CommandCode => {
            format!("__Secure-commandcode_prod_.session_token={t}")
        }
        BalanceKind::OpenCode | BalanceKind::OpenCodeGo | BalanceKind::OpenCodeZen => format!("auth={t}"),
        _ => t.to_string(),
    }
}

/// Codex OAuth access_token（`~/.codex/auth.json` 的 `tokens.access_token`）是
/// Header.Payload.Signature 三段 JWT；ChatGPT 网页登录拿到的 next-auth session
/// token 是单段 opaque。两者都要能当 Bearer 用，但 JWT 段才能顺便解出
/// `ChatGPT-Account-Id`（payload 里的 `https://api.openai.com/auth` →
/// `chatgpt_account_id`），Cookie 兜底路径没有这个头。
fn looks_like_jwt(s: &str) -> bool {
    let t = s.trim().trim_start_matches("Bearer ").trim_start_matches("bearer ").trim();
    let mut parts = t.split('.');
    let (Some(a), Some(b), Some(_c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !a.is_empty() && !b.is_empty()
}

/// 从 Codex JWT 的 payload 解出 `chatgpt_account_id`。解析失败一律返回 None ——
/// 这个头只是锦上添花（wham/usage 不带它也能用），不值得为它 fail 整次探测。
fn jwt_chatgpt_account_id(token: &str) -> Option<String> {
    use base64::Engine as _;
    let t = token.trim().trim_start_matches("Bearer ").trim_start_matches("bearer ").trim();
    let payload = t.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload))
        .ok()?;
    let v: Value = serde_json::from_slice(&decoded).ok()?;
    let auth_obj = v.get("https://api.openai.com/auth")?;
    auth_obj
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn looks_like_jwt_detection() {
        use super::looks_like_jwt;
        assert!(looks_like_jwt("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sig"));
        assert!(looks_like_jwt("Bearer eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sig"));
        assert!(!looks_like_jwt("sess_abc123"));
        assert!(!looks_like_jwt("__Secure-next-auth.session-token=abc"));
        assert!(!looks_like_jwt(""));
        assert!(!looks_like_jwt("only.two"));
    }

    #[test]
    fn jwt_account_id_extraction() {
        use super::jwt_chatgpt_account_id;
        use base64::Engine as _;
        // 构造一个含 https://api.openai.com/auth.chatgpt_account_id 的 payload
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc_xyz"}}"#);
        let token = format!("header.{payload}.sig");
        assert_eq!(jwt_chatgpt_account_id(&token).as_deref(), Some("acc_xyz"));
        assert_eq!(jwt_chatgpt_account_id("Bearer eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.sig"), None);
        assert_eq!(jwt_chatgpt_account_id("not.a.jwt"), None);
    }

    #[test]
    fn parse_antigravity_quota_maps_groups_and_windows() {
        use super::parse_antigravity_quota;
        let v = serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [
                        {"window": "weekly", "displayName": "Weekly Limit Remaining",
                         "resetTime": "2026-12-20T06:05:46Z", "remainingFraction": 0.73349},
                        {"window": "5h", "displayName": "Five Hour Limit Remaining",
                         "resetTime": "2026-12-14T00:24:37Z", "remainingFraction": 0.0}
                    ]
                },
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        {"window": "weekly", "displayName": "Weekly Limit Remaining",
                         "remainingFraction": 1.0},
                        {"window": "5h", "displayName": "Five Hour Limit Remaining",
                         "remainingFraction": 1.0}
                    ]
                }
            ]
        });
        let out = parse_antigravity_quota(&v).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["provider"], "antigravity");
        assert_eq!(out["summary"], "Gemini Models · 5小时 0%");
        let windows = out["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0]["label"], "Gemini Models · 每周");
        assert_eq!(windows[0]["percent"], 73.3);
        assert!(windows[0]["resets_at"].as_u64().unwrap() > 0);
        assert_eq!(windows[1]["exceeded"], true);
        assert_eq!(windows[2]["label"], "Claude and GPT models · 每周");
        assert_eq!(windows[2]["percent"], 100.0);
        assert!(windows[2].get("resets_at").is_none());
        let rows = out["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["value"], "每周 73.3% · 5小时 0%");
    }

    #[test]
    fn parse_antigravity_quota_rejects_missing_groups() {
        use super::parse_antigravity_quota;
        assert!(parse_antigravity_quota(&serde_json::json!({})).is_err());
        assert!(parse_antigravity_quota(&serde_json::json!({"groups": []})).is_err());
    }
}

async fn get_json(
    url: &str,
    headers: &[(&str, String)],
) -> Result<(reqwest::StatusCode, Value)> {
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    let v = serde_json::from_str(&text)
        .map_err(|e| anyhow!("invalid JSON (HTTP {}): {e}", status.as_u16()))?;
    Ok((status, v))
}

async fn post_json(
    url: &str,
    headers: &[(&str, String)],
    body: Value,
) -> Result<(reqwest::StatusCode, Value)> {
    let req = crate::adapters::ProviderRequest {
        method: "POST".to_string(),
        url: url.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        body,
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    let v = serde_json::from_str(&text)
        .map_err(|e| anyhow!("invalid JSON (HTTP {}): {e}", status.as_u16()))?;
    Ok((status, v))
}

// ─── Antigravity (Google AI Pro) ─────────────────────────────────────────────

/// `:retrieveUserQuotaSummary` 是 Antigravity 客户端 `/quota` 命令的数据源。
/// 它在同一个 base 上与 `:fetchAvailableModels` 并列，返回按模型组分组的
/// 每周 / 5 小时窗口：
///
/// ```json
/// {"groups":[{"displayName":"Gemini Models","buckets":[
///   {"window":"weekly","displayName":"Weekly Limit Remaining",
///    "resetTime":"2026-12-20T06:05:46Z","remainingFraction":0.733},
///   {"window":"5h","displayName":"Five Hour Limit Remaining",
///    "resetTime":"2026-12-14T00:24:37Z","remainingFraction":0}]}]}
/// ```
///
/// 不要改成 `:retrieveUserQuota`：那个只回每模型一条当前窗口，没有每周窗口。
async fn fetch_antigravity(credential: &str) -> Result<Value> {
    let token = credential.trim();
    let token = token
        .strip_prefix("Bearer ")
        .or_else(|| token.strip_prefix("bearer "))
        .unwrap_or(token)
        .trim();
    if token.is_empty() {
        return Err(anyhow!("缺少 Antigravity 访问令牌"));
    }
    let url = format!(
        "{}:retrieveUserQuotaSummary",
        crate::gemini_auth::ANTIGRAVITY_BASE
    );
    let headers = [
        ("content-type", "application/json".to_string()),
        ("authorization", format!("Bearer {token}")),
        (
            "user-agent",
            crate::gemini_auth::ANTIGRAVITY_USER_AGENT.to_string(),
        ),
    ];
    let (status, v) = post_json(&url, &headers, json!({})).await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "Antigravity 凭据无效或已过期（HTTP {}）",
            status.as_u16()
        ));
    }
    if !status.is_success() {
        let msg = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("上游返回非 JSON 错误");
        return Err(anyhow!(
            "Antigravity 额度查询失败（HTTP {}）：{msg}",
            status.as_u16()
        ));
    }
    parse_antigravity_quota(&v)
}

fn antigravity_window_label(bucket: &Value) -> String {
    let window = bucket
        .get("window")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let display = bucket
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if window.contains("week") || display.to_lowercase().contains("week") {
        "每周".to_string()
    } else if window.contains("5") || display.to_lowercase().contains("five") {
        "5小时".to_string()
    } else if !display.is_empty() {
        display.to_string()
    } else {
        "额度".to_string()
    }
}

fn parse_antigravity_quota(v: &Value) -> Result<Value> {
    let groups = v
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Antigravity 额度响应缺少 groups"))?;
    let mut windows = Vec::new();
    let mut rows = Vec::new();
    let mut lowest: Option<(f64, String)> = None;
    for group in groups {
        let group_name = group
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity");
        let mut parts = Vec::new();
        for bucket in group
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let frac = bucket
                .get("remainingFraction")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let pct = (frac * 1000.0).round() / 10.0;
            let window_label = antigravity_window_label(bucket);
            let label = format!("{group_name} · {window_label}");
            let mut w = json!({
                "label": label,
                "percent": pct,
                "exceeded": frac <= 0.0,
            });
            if let Some(ms) = bucket.get("resetTime").and_then(parse_time_val) {
                w["resets_at"] = json!(ms);
            }
            windows.push(w);
            parts.push(format!("{window_label} {pct}%"));
            if lowest.as_ref().map(|(f, _)| frac < *f).unwrap_or(true) {
                lowest = Some((frac, format!("{label} {pct}%")));
            }
        }
        rows.push(json!({
            "label": group_name,
            "value": parts.join(" · "),
        }));
    }
    if windows.is_empty() {
        return Err(anyhow!("Antigravity 额度响应没有任何窗口"));
    }
    let summary = lowest
        .map(|(_, label)| label)
        .unwrap_or_else(|| "Antigravity".to_string());
    Ok(ok_result(
        BalanceKind::Antigravity.as_str(),
        summary,
        "模型组共享每周 / 5 小时额度".to_string(),
        Value::Array(windows),
        Value::Array(rows),
    ))
}

// ─── DeepSeek ────────────────────────────────────────────────────────────────

fn looks_like_deepseek_platform_token(s: &str) -> bool {
    let t = s.trim().trim_start_matches("Bearer ").trim_start_matches("bearer ").trim();
    // Platform Bearer from get_user_summary: not sk-*, contains +/ and length ~44
    !t.is_empty() && !t.starts_with("sk-") && (t.contains('+') || t.contains('/') || t.len() >= 40)
}

async fn fetch_deepseek(key: &str) -> Result<Value> {
    // Platform Bearer (platform.deepseek.com) carries daily/monthly via
    //   GET /api/v0/users/get_user_summary  +  /api/v0/usage/by_api_key/cost?start=&end=&tz=
    // If the credential looks like a platform token, try that first; on failure fall back to api.deepseek.com.
    if looks_like_deepseek_platform_token(key) {
        if let Ok(v) = fetch_deepseek_platform(key).await {
            return Ok(v);
        }
    }
    let (_, v) = get_json(
        "https://api.deepseek.com/user/balance",
        &[
            ("authorization", format!("Bearer {key}")),
            ("accept", "application/json".into()),
        ],
    )
    .await?;

    let is_available = v.get("is_available").and_then(Value::as_bool).unwrap_or(false);
    let infos = v
        .get("balance_infos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Prefer funded USD, then any funded currency; never hide a positive CNY
    // behind an empty USD row (CodexBar parity).
    struct Bal {
        currency: String,
        total: f64,
        granted: f64,
        topped: f64,
    }
    let parse = |item: &Value| -> Option<Bal> {
        let num = |s: Option<&str>| s.and_then(|s| s.trim().parse::<f64>().ok());
        Some(Bal {
            currency: item.get("currency")?.as_str()?.to_string(),
            total: num(item.get("total_balance").and_then(Value::as_str))?,
            granted: num(item.get("granted_balance").and_then(Value::as_str))
                .unwrap_or(0.0),
            topped: num(item.get("topped_up_balance").and_then(Value::as_str))
                .unwrap_or(0.0),
        })
    };
    let parsed: Vec<Bal> = infos.iter().filter_map(parse).collect();
    let selected = parsed
        .iter()
        .find(|b| b.currency == "USD" && b.total > 0.0)
        .or_else(|| parsed.iter().find(|b| b.total > 0.0))
        .or_else(|| parsed.iter().find(|b| b.currency == "USD"))
        .or_else(|| parsed.first());

    let Some(b) = selected else {
        return Ok(ok_result("deepseek", "无余额信息".into(), String::new(), json!([]), json!([])));
    };
    let symbol = if b.currency == "CNY" { "¥" } else { "$" };
    let summary = format!("{}{:.2}", symbol, b.total);
    let cum_used = (b.topped + b.granted - b.total).max(0.0);
    let detail = if !is_available {
        "余额不可用于 API 调用".to_string()
    } else {
        format!("累计已用 {}{:.2} · 日/月明细仅控制台可见（platform.deepseek.com/usage）", symbol, cum_used)
    };
    Ok(ok_result(
        "deepseek",
        summary,
        detail,
        json!([]),
        json!([
            {"label": "本日已用", "value": format!("{symbol}0.00")},
            {"label": "本月已用", "value": format!("{symbol}0.00")},
            {"label": "累计已用", "value": format!("{symbol}{:.2}", cum_used)},
        ]),
    ))
}

async fn fetch_deepseek_platform(token: &str) -> Result<Value> {
    let bearer = token.trim().trim_start_matches("Bearer ").trim_start_matches("bearer ").trim();
    if bearer.is_empty() { return Err(anyhow!("缺少 Bearer Token")); }
    let auth = format!("Bearer {bearer}");
    let common = [
        ("authorization", auth.clone()),
        ("accept", "application/json".into()),
        ("user-agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36".into()),
        ("referer", "https://platform.deepseek.com/usage".into()),
        ("origin", "https://platform.deepseek.com".into()),
    ];
    let (_, v) = get_json("https://platform.deepseek.com/api/v0/users/get_user_summary", &common).await?;
    if v.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(anyhow!("get_user_summary: {}", truncate_for_err(&v.to_string())));
    }
    let biz = v.get("data").and_then(|d| d.get("biz_data")).ok_or_else(|| anyhow!("缺少 biz_data"))?;
    let wallets = biz.get("normal_wallets").and_then(Value::as_array).cloned().unwrap_or_default();
    let total_costs = biz.get("total_costs").and_then(Value::as_array).cloned().unwrap_or_default();
    // Prefer CNY wallet
    let bal_str = wallets.iter().find(|w| w.get("currency").and_then(Value::as_str) == Some("CNY"))
        .or_else(|| wallets.first())
        .and_then(|w| w.get("balance").and_then(Value::as_str))
        .ok_or_else(|| anyhow!("缺少钱包余额"))?;
    let bal: f64 = bal_str.parse().unwrap_or(0.0);
    let cum_str = total_costs.iter().find(|c| c.get("currency").and_then(Value::as_str) == Some("CNY"))
        .and_then(|c| c.get("amount").and_then(Value::as_str))
        .unwrap_or("0");
    let cum: f64 = cum_str.parse().unwrap_or(0.0);

    // Daily/monthly via cost buckets (same auth, Bearer only is enough — probe verified)
    let tz: i64 = 28800;
    let (day_start, day_end) = deepseek_day_range_sec(tz);
    let (mon_start, mon_end) = deepseek_month_range_sec(tz);
    let mut daily: f64 = 0.0;
    let mut monthly: f64 = 0.0;

    // Helper to sum cost buckets
    async fn sum_cost(token: &str, start: u64, end: u64, tz: i64) -> Option<f64> {
        let auth = format!("Bearer {}", token.trim().trim_start_matches("Bearer ").trim_start_matches("bearer ").trim());
        let headers = [
            ("authorization", auth),
            ("accept", "application/json".into()),
            ("user-agent", "Mozilla/5.0".into()),
            ("referer", "https://platform.deepseek.com/usage".into()),
            ("origin", "https://platform.deepseek.com".into()),
        ];
        let url = format!("https://platform.deepseek.com/api/v0/usage/by_api_key/cost?start={start}&end={end}&tz={tz}");
        let (_, v) = get_json(&url, &headers).await.ok()?;
        if v.get("code").and_then(Value::as_i64) != Some(0) { return None; }
        let data = v.get("data").and_then(|d| d.get("biz_data"))?;
        let arr = data.get("data").and_then(Value::as_array)?;
        let mut sum = 0.0;
        for entry in arr {
            let series = entry.get("series").and_then(Value::as_array)?;
            for s in series {
                let buckets = s.get("buckets").and_then(Value::as_array)?;
                for b in buckets {
                    let c = b.get("cost").and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                    sum += c;
                }
            }
        }
        Some(sum)
    }
    // Daily sum is single-day bucket; monthly sum is whole month
    if let Some(s) = sum_cost(bearer, day_start, day_end, tz).await { daily = s; }
    if let Some(s) = sum_cost(bearer, mon_start, mon_end, tz).await { monthly = s; }

    Ok(ok_result(
        "deepseek",
        format!("¥{bal:.2}"),
        format!("累计已用 ¥{cum:.2}"),
        json!([]),
        json!([
            {"label": "本日已用", "value": format!("¥{daily:.2}")},
            {"label": "本月已用", "value": format!("¥{monthly:.2}")},
            {"label": "累计已用", "value": format!("¥{cum:.2}")},
        ]),
    ))
}

fn deepseek_day_range_sec(tz: i64) -> (u64, u64) {
    let off = ::time::UtcOffset::from_hms((tz/3600) as i8, 0, 0).unwrap_or(::time::UtcOffset::UTC);
    let now_cst = ::time::OffsetDateTime::now_utc().to_offset(off);
    let d = ::time::Date::from_calendar_date(now_cst.year(), now_cst.month(), now_cst.day()).unwrap();
    let start = d.with_time(::time::Time::MIDNIGHT).assume_offset(off).unix_timestamp() as u64;
    (start, start + 86400)
}
fn deepseek_month_range_sec(tz: i64) -> (u64, u64) {
    let off = ::time::UtcOffset::from_hms((tz/3600) as i8, 0, 0).unwrap_or(::time::UtcOffset::UTC);
    let now_cst = ::time::OffsetDateTime::now_utc().to_offset(off);
    let d1 = ::time::Date::from_calendar_date(now_cst.year(), now_cst.month(), 1).unwrap().with_time(::time::Time::MIDNIGHT).assume_offset(off).unix_timestamp() as u64;
    let (y2, m2) = if now_cst.month() as u8 == 12 { (now_cst.year()+1, ::time::Month::January) } else { (now_cst.year(), now_cst.month().next()) };
    let d2 = ::time::Date::from_calendar_date(y2, m2, 1).unwrap().with_time(::time::Time::MIDNIGHT).assume_offset(off).unix_timestamp() as u64;
    (d1, d2)
}

// ─── GitHub Copilot ──────────────────────────────────────────────────────────

async fn fetch_copilot(token: &str) -> Result<Value> {
    // Must hit api.github.com with the OAuth token (not a Copilot token) plus
    // VS Code impersonation headers, or GitHub answers 404/401.
    let (_, v) = get_json(
        "https://api.github.com/copilot_internal/user",
        &[
            ("authorization", format!("token {token}")),
            ("accept", "application/json".into()),
            ("editor-version", "vscode/1.96.2".into()),
            ("editor-plugin-version", "copilot-chat/0.26.7".into()),
            ("user-agent", "GitHubCopilotChat/0.26.7".into()),
            ("x-github-api-version", "2025-04-01".into()),
        ],
    )
    .await?;

    let snapshots = v.get("quota_snapshots");
    let mut windows: Vec<Value> = Vec::new();
    for (key, label) in [("premium_interactions", "高级请求"), ("chat", "Chat")] {
        let Some(s) = snapshots.and_then(|q| q.get(key)) else {
            continue;
        };
        if s.get("unlimited").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        // Placeholder snapshots (zero entitlement/remaining, no real percent)
        // mean token-based billing — no usable quota signal.
        let entitlement = s.get("entitlement").and_then(Value::as_f64);
        let remaining = s.get("remaining").and_then(Value::as_f64);
        let pct = s.get("percent_remaining").and_then(Value::as_f64);
        let has_pct = pct.is_some();
        let derived = match (pct, entitlement, remaining) {
            (Some(p), _, _) => Some(p.clamp(0.0, 100.0)),
            (None, Some(e), Some(r)) if e > 0.0 => Some(((r / e) * 100.0).clamp(0.0, 100.0)),
            _ => None,
        };
        let Some(percent_remaining) = derived else { continue };
        if !has_pct
            && entitlement == Some(0.0)
            && remaining == Some(0.0)
        {
            continue;
        }
        // 显示剩余百分比（与 Go/Command 保持一致）；透支时 clamp 到 0%
        let remain = percent_remaining.clamp(0.0, 100.0);
        let mut w = json!({
            "label": label,
            "percent": (remain * 10.0).round() / 10.0,
        });
        if remain <= 0.5 { w["exceeded"] = json!(true); }
        // 优先用 quota_reset_date（ISO 字符串/epoch），回落 quota_id，再回落 snapshot 内 reset 字段
        let mut reset_ms: Option<u64> = None;
        for key in ["quota_reset_date", "quotaResetDate", "reset_date", "resetDate"] {
            if let Some(ms) = v.get(key).and_then(parse_time_val) { reset_ms = Some(ms); break; }
        }
        if reset_ms.is_none() {
            if let Some(s) = s.get("quota_id").and_then(Value::as_str).and_then(parse_rfc3339_ms) { reset_ms = Some(s); }
        }
        if reset_ms.is_none() {
            for key in ["resetAt", "resetsAt", "reset_at", "resets_at", "quota_id"] {
                if let Some(ms) = s.get(key).and_then(parse_time_val) { reset_ms = Some(ms); break; }
            }
        }
        // 兜底：个人版 Copilot 按月 1 日 00:00 UTC 重置（GitHub Docs），企业版同组织账期但多数亦为 1 日
        if reset_ms.is_none() {
            reset_ms = Some(next_month_first_utc_ms());
        }
        if let Some(ms) = reset_ms { w["resets_at"] = json!(ms); }
        windows.push(w);
    }

    let plan = v
        .get("copilot_plan")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let summary = if windows.is_empty() {
        format!("Copilot {}", plan)
    } else {
        windows
            .iter()
            .map(|w| {
                format!(
                    "{} {:.0}%",
                    w["label"].as_str().unwrap_or("?"),
                    w["percent"].as_f64().unwrap_or(0.0)
                )
            })
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let detail = {
        let raw_reset = v.get("quota_reset_date").and_then(Value::as_str);
        let computed = windows
            .first()
            .and_then(|w| w.get("resets_at").and_then(Value::as_u64))
            .map(format_abs_ms);
        match (raw_reset, computed) {
            (Some(s), _) => format!("计划 {} · 重置 {}", plan, s),
            (None, Some(cs)) => format!("计划 {} · 重置 {}（按每月 1 日 00:00 UTC 推算）", plan, cs),
            (None, None) => format!("计划 {} · 重置 {}", plan, "?"),
        }
    };
    Ok(ok_result(
        "copilot",
        summary,
        detail,
        json!(windows),
        json!([]),
    ))
}

// ─── OpenRouter ──────────────────────────────────────────────────────────────

async fn fetch_openrouter(key: &str, endpoints: &[String]) -> Result<Value> {
    // Credits live on openrouter.ai itself; a proxied chat endpoint won't serve them.
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("openrouter.ai") {
                // origin() serializes as scheme://host[:port]
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://openrouter.ai".into());
    let base = format!("{base}/api/v1");

    let (_, credits) = get_json(
        &format!("{base}/credits"),
        &[("authorization", format!("Bearer {key}"))],
    )
    .await?;
    let data = credits
        .get("data")
        .ok_or_else(|| anyhow!("credits 响应缺少 data"))?;
    let total_credits = data
        .get("total_credits")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("缺少 total_credits"))?;
    let total_usage = data
        .get("total_usage")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("缺少 total_usage"))?;
    let balance = (total_credits - total_usage).max(0.0);

    // 对齐 DeepSeek：折叠剩余（$），展开 本日/本月/累计 三行
    // OpenRouter 官方仅返回 total_credits/total_usage（累计），无日/月细分；日月取 0 占位
    let rows = vec![
        json!({"label": "本日已用", "value": format!("${:.2}", 0.0)}),
        json!({"label": "本月已用", "value": format!("${:.2}", 0.0)}),
        json!({"label": "累计已用", "value": format!("${total_usage:.2}")}),
    ];

    Ok(ok_result(
        "openrouter",
        format!("${balance:.2}"),
        format!("累计已用 ${total_usage:.2}"),
        json!([]),
        json!(rows),
    ))
}

// ─── Api123 (api123go.com) ───────────────────────────────────────────────────

async fn fetch_api123(key: &str, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("api123go.com") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api123go.com".into());
    let url = format!("{}/v1/usage", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", key.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    // 非 2xx 也是 JSON（401 API_KEY_REQUIRED / Cloudflare 错误页都有 body），照常解析会得到
    // 「窗口为空但 ok:true」的假余额 —— 用户看到的就是一个没有数字的卡片，看不出失败。
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("API Key 无效或已过期（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string())));
    }
    Ok(api123_result(&v))
}

fn api123_next_midnight_cst_ms() -> Option<u64> {
    let off = ::time::UtcOffset::from_hms(8, 0, 0).ok()?;
    let now = ::time::OffsetDateTime::now_utc().to_offset(off);
    let today = ::time::Date::from_calendar_date(now.year(), now.month(), now.day()).ok()?;
    let tomorrow = today + ::time::Duration::days(1);
    let odt = tomorrow.with_time(::time::Time::MIDNIGHT).assume_offset(off);
    Some((odt.unix_timestamp() as u64) * 1000)
}

/// Pure: build api123 balance result from `GET /v1/usage` payload. Exposed for contract tests.
pub fn api123_result(v: &Value) -> Value {
    let plan_name = v
        .get("planName")
        .and_then(Value::as_str)
        .unwrap_or("api123")
        .to_string();
    let sub = v.get("subscription");
    let daily_limit = sub
        .and_then(|s| s.get("daily_limit_usd"))
        .and_then(Value::as_f64);
    let daily_usage = sub
        .and_then(|s| s.get("daily_usage_usd"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let weekly_limit = sub
        .and_then(|s| s.get("weekly_limit_usd"))
        .and_then(Value::as_f64);
    let weekly_usage = sub
        .and_then(|s| s.get("weekly_usage_usd"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let expires_at = sub
        .and_then(|s| s.get("expires_at"))
        .and_then(Value::as_str);
    let weekly_start = sub
        .and_then(|s| s.get("weekly_window_start"))
        .and_then(Value::as_str);

    let expires_ms = expires_at.and_then(parse_rfc3339_ms);
    let weekly_start_ms = weekly_start.and_then(parse_rfc3339_ms);

    struct Win {
        label: &'static str,
        remaining: f64,
        reset_ms: Option<u64>,
        exceeded: bool,
    }
    let mut wins: Vec<Win> = Vec::new();
    if let Some(limit) = daily_limit {
        if limit > 0.0 {
            let remaining = ((1.0 - daily_usage / limit) * 100.0).clamp(0.0, 100.0);
            let exceeded = remaining <= 0.5;
            let reset_ms = api123_next_midnight_cst_ms();
            wins.push(Win {
                label: "每日",
                remaining,
                reset_ms,
                exceeded,
            });
        }
    }
    if let Some(limit) = weekly_limit {
        if limit > 0.0 {
            let remaining = ((1.0 - weekly_usage / limit) * 100.0).clamp(0.0, 100.0);
            let exceeded = remaining <= 0.5;
            let reset_ms = weekly_start_ms
                .map(|ms| ms + 7 * 24 * 3600 * 1000);
            wins.push(Win {
                label: "每周",
                remaining,
                reset_ms,
                exceeded,
            });
        }
    }
    wins.sort_by_key(|w| match w.label {
        "每日" => 0,
        "每周" => 1,
        _ => 2,
    });

    let mut windows_json: Vec<Value> = Vec::new();
    for w in &wins {
        let mut obj = json!({ "label": w.label, "percent": w.remaining });
        if let Some(ms) = w.reset_ms.or(expires_ms) {
            obj["resets_at"] = json!(ms);
            if w.reset_ms.is_none() { obj["time_kind"] = json!("expiry"); }
        }
        if w.exceeded {
            obj["exceeded"] = json!(true);
        }
        windows_json.push(obj);
    }

    let detail = if let Some(ms) = expires_ms {
        format!("{} · 过期于 {}", plan_name, format_abs_ms(ms))
    } else {
        plan_name.clone()
    };
    let summary = if wins.is_empty() {
        detail.clone()
    } else {
        wins.iter()
            .map(|w| format!("{} {:.0}%", w.label, w.remaining))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    ok_result("api123", summary, detail, json!(windows_json), json!([]))
}

// ─── New API / 驭风 ─────────────────────────────────────────────────────────

// Contract boundary (checked against QuantumNous/new-api public source,
// 2026-11-08: controller/user.go, controller/token.go, middleware/auth.go,
// router/api-router.go). That proves upstream's shape at that commit, not any
// particular deployment's version or customization. Update this single
// contract and its synthetic fixtures rather than trying multiple endpoints.
const NEWAPI_TOKEN_USAGE_PATH: &str = "/api/usage/token/";
const NEWAPI_WALLET_PATH: &str = "/api/user/self";
const NEWAPI_STATUS_PATH: &str = "/api/status";

/// Fetch the wallet/money conversion factor from the public status endpoint.
///
/// `GET /api/status` is public — no credential required — and carries
/// `data.quota_per_unit`. It is the upstream's own factor (`quota / unit` is
/// the USD figure its front end shows), so it is the only source we convert
/// from. Returns None whenever the endpoint is unreachable or the factor is
/// missing/invalid: the balance then stays in raw quota instead of guessing a
/// unit. The credential is never sent to this endpoint.
async fn fetch_newapi_quota_unit(base: &str) -> Option<f64> {
    let url = format!("{base}{NEWAPI_STATUS_PATH}");
    let (status, payload) = get_json(&url, &[("Accept", "application/json".into())])
        .await
        .ok()?;
    if !status.is_success() {
        return None;
    }
    newapi_data(&payload)
        .ok()
        .and_then(|data| newapi_num(data, "quota_per_unit"))
        .filter(|n| *n > 0.0)
}

/// Derive the New API deployment base from an account endpoint.
///
/// Account endpoints point at the OpenAI-compatible surface: the deployment
/// root, a `/v1` suffix, or a full `/v1/...` path. New API's management routes
/// live at the deployment root, so strip only that API surface and keep any
/// deployment sub-path in front of it (`https://host/newapi/v1` →
/// `https://host/newapi`). Anything else is a hard error — never fall back to
/// a hard-coded host.
pub fn newapi_base_url(endpoint: &str) -> Result<String> {
    let url = url::Url::parse(endpoint).map_err(|e| anyhow!("无效的 New API 地址: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!("New API 地址必须是 http(s)"));
    }
    let mut path = url.path().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/completions", "/messages", "/responses", "/embeddings", "/models"] {
        if let Some(rest) = path.strip_suffix(suffix) {
            path = rest.to_string();
            break;
        }
    }
    if path == "/v1" {
        path.clear();
    } else if let Some(rest) = path.strip_suffix("/v1") {
        path = rest.to_string();
    }
    Ok(format!("{}{}", url.origin().ascii_serialization(), path))
}

async fn fetch_newapi(credential: &str, use_api_key: bool, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .filter_map(|endpoint| newapi_base_url(endpoint).ok())
        .next()
        .ok_or_else(|| anyhow!("无法从账户端点确定 New API 地址"))?;
    let path = if use_api_key {
        NEWAPI_TOKEN_USAGE_PATH
    } else {
        NEWAPI_WALLET_PATH
    };
    let url = format!("{base}{path}");
    let (status, payload) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", credential.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("New API 凭据无效或无权限（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&payload.to_string())));
    }
    match path {
        NEWAPI_TOKEN_USAGE_PATH => {
            let mut parsed = newapi_token_result(&payload);
            if let Some(unit) = fetch_newapi_quota_unit(&base).await {
                parsed["quota_per_unit"] = json!(unit);
                parsed = newapi_token_result(&with_unit(&payload, unit));
            }
            Ok(parsed)
        }
        _ => {
            let mut parsed = newapi_wallet_result(&payload);
            if let Some(unit) = fetch_newapi_quota_unit(&base).await {
                parsed["quota_per_unit"] = json!(unit);
                parsed = newapi_wallet_result_with_unit(&with_unit(&payload, unit));
            }
            Ok(parsed)
        }
    }
}

/// Return a copy of `payload` with the conversion factor attached at the top
/// level, the shape the `*_with_unit` parsers read. The original response is
/// never mutated (parsers take `&Value`).
fn with_unit(payload: &Value, unit: f64) -> Value {
    let mut copy = payload.clone();
    if let Some(object) = copy.as_object_mut() {
        object.insert("quota_per_unit".to_string(), json!(unit));
    }
    copy
}

fn newapi_num(v: &Value, key: &str) -> Option<f64> {
    v.get(key)
        .and_then(Value::as_f64)
        .or_else(|| v.get(key).and_then(Value::as_str).and_then(|s| s.trim().parse().ok()))
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)
}

/// Accept the successful envelope of either New API handler: `/api/user/self`
/// answers `{"success": true, ...}` while `/api/usage/token/` answers
/// `{"code": true, ...}`. An explicit `false` on either flag is a failure.
fn newapi_data(v: &Value) -> Result<&Value> {
    if v.get("code").and_then(Value::as_bool) == Some(false)
        || v.get("success").and_then(Value::as_bool) == Some(false)
    {
        return Err(anyhow!("上游返回失败"));
    }
    if v.get("success").and_then(Value::as_bool) != Some(true)
        && v.get("code").and_then(Value::as_bool) != Some(true)
    {
        return Err(anyhow!("响应缺少成功标记"));
    }
    v.get("data").ok_or_else(|| anyhow!("响应缺少 data"))
}

/// Extract a wallet-balance `quota_per_unit` attached to an upstream response.
///
/// `GET /api/user/self` does not carry the factor, but the public
/// `GET /api/status` response does as `data.quota_per_unit` (no auth needed).
/// The caller in `fetch_newapi` attaches it as a top-level key before parsing,
/// so a response that already carries one — or a synthetic fixture — parses
/// the same way. Only a finite positive number counts; anything else leaves
/// the raw quota unconverted instead of guessing a unit.
pub fn newapi_wallet_result_with_unit(v: &Value) -> Value {
    let data = match newapi_data(v) {
        Ok(data) => data,
        Err(e) => return err_result("newapi", &e.to_string()),
    };
    let Some(quota) = newapi_num(data, "quota") else {
        return err_result("newapi", "缺少有效 quota");
    };
    let Some(used) = newapi_num(data, "used_quota") else {
        return err_result("newapi", "缺少有效 used_quota");
    };
    // New API's user quota is remaining; used_quota is cumulative, not a deduction.
    let rows = json!([
        {"label": "可用 quota", "value": format_quota(quota)},
        {"label": "累计已用 quota", "value": format_quota(used)},
    ]);
    let unit = v
        .get("quota_per_unit")
        .and_then(Value::as_f64)
        .filter(|n: &f64| n.is_finite() && *n > 0.0);
    match unit {
        Some(unit) => ok_result(
            "newapi",
            format!("${:.2}", quota / unit),
            format!("钱包余额：{:.0} quota ÷ quota_per_unit={unit}", quota),
            json!([]),
            rows,
        ),
        None => ok_result(
            "newapi",
            format_quota(quota),
            "钱包余额（未取到 QuotaPerUnit，显示原始 quota）".to_string(),
            json!([]),
            rows,
        ),
    }
}

/// Parse the user-level wallet/quota response without assuming a currency unit.
pub fn newapi_wallet_result(v: &Value) -> Value {
    newapi_wallet_result_with_unit(v)
}

/// Parse a token-level quota response.
///
/// Upstream's usage endpoint optionally nests `user_quota` — the wallet balance
/// of the token's owner — whenever the token has `allow_user_quota_query` (the
/// default for newly created tokens; it can be switched off per token). When
/// present, the wallet figure is what the user wants and it is shown as such;
/// a token without it only ever shows its own token quota, which is never
/// presented as money. `quota_per_unit` (see `fetch_newapi`) may be attached
/// as a top-level key by the fetch layer; when present the wallet figure is
/// converted to USD with it.
pub fn newapi_token_result(v: &Value) -> Value {
    let data = match newapi_data(v) {
        Ok(data) => data,
        Err(e) => return err_result("newapi", &e.to_string()),
    };
    if let Some(wallet) = data.get("user_quota") {
        let Some(available) = newapi_num(wallet, "total_available") else {
            return err_result("newapi", "缺少有效 user_quota.total_available");
        };
        let Some(used) = newapi_num(wallet, "total_used") else {
            return err_result("newapi", "缺少有效 user_quota.total_used");
        };
        let rows = json!([
            {"label": "钱包可用 quota", "value": format_quota(available)},
            {"label": "钱包累计已用 quota", "value": format_quota(used)},
        ]);
        let unit = v
            .get("quota_per_unit")
            .and_then(Value::as_f64)
            .filter(|n: &f64| n.is_finite() && *n > 0.0);
        return match unit {
            Some(unit) => ok_result(
                "newapi",
                format!("${:.2}", available / unit),
                format!("钱包余额：{:.0} quota ÷ quota_per_unit={unit}", available),
                json!([]),
                rows,
            ),
            None => ok_result(
                "newapi",
                format_quota(available),
                "钱包余额（未取到 QuotaPerUnit，显示原始 quota）".to_string(),
                json!([]),
                rows,
            ),
        };
    }
    if data.get("unlimited_quota").and_then(Value::as_bool) == Some(true) {
        return ok_result("newapi", "无限(令牌无限制)".to_string(), "Token 令牌本身无限制；未允许查询钱包余额".to_string(), json!([]), json!([]));
    }
    let Some(remain) = newapi_num(data, "total_available") else {
        return err_result("newapi", "缺少有效 total_available");
    };
    let Some(used) = newapi_num(data, "total_used") else {
        return err_result("newapi", "缺少有效 total_used");
    };
    ok_result(
        "newapi",
        format!("Token 剩余 {}", format_quota(remain)),
        format!("Token 配额，非钱包余额；已用 {}", format_quota(used)),
        json!([]),
        json!([
            {"label": "Token 剩余 quota", "value": format_quota(remain)},
            {"label": "Token 已用 quota", "value": format_quota(used)},
        ]),
    )
}

fn format_quota(value: f64) -> String {
    if value.fract() == 0.0 { format!("{value:.0}") } else { format!("{value:.4}") }
}


/// 预付费 USD 钱包（无订阅窗口），`GET /v1/billing/me/balance` 用账户自己的
/// `sk-teamo-…` key 直接鉴权 —— 不需要 cookie，所以走 `balance_uses_api_key` 的
/// 「cookie 为空 → 用 key」分支即可，无需特判。
async fn fetch_teamorouter(key: &str, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("teamorouter.cn") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api.teamorouter.cn".into());
    let url = format!("{}/v1/billing/me/balance", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", key.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("API Key 无效或已过期（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!(
            "HTTP {}: {}",
            status.as_u16(),
            truncate_for_err(&v.to_string())
        ));
    }
    Ok(teamorouter_result(&v))
}

/// Pure: build the TeamoRouter balance result from the `GET /v1/billing/me/balance`
/// payload. Exposed for contract tests.
///
/// 金额字段同时有字符串（`available_balance`）与数值（`availableBalance`）两种形态，
/// 数值优先、字符串兜底 —— 字符串兜底是为了防上游某天只回其中一种。
pub fn teamorouter_result(v: &Value) -> Value {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = v.get("message").and_then(Value::as_str).unwrap_or("未知错误");
            return err_result("teamorouter", &format!("上游返回 code={code}: {msg}"));
        }
    }
    let data = match v.get("data") {
        Some(d) => d,
        None => return err_result("teamorouter", "响应缺少 data"),
    };

    let num = |camel: &str, snake: &str| -> Option<f64> {
        data.get(camel).and_then(Value::as_f64).or_else(|| {
            data.get(snake)
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<f64>().ok())
        })
    };

    let Some(available) = num("availableBalance", "available_balance") else {
        return err_result("teamorouter", "缺少 available_balance");
    };
    let frozen = num("frozenBalance", "frozen_balance").unwrap_or(0.0);
    let spent = num("lifetimeSpent", "lifetime_spent").unwrap_or(0.0);
    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("USD");

    let rows = vec![
        json!({"label": "可用余额", "value": format!("{:.2} {currency}", available)}),
        json!({"label": "冻结", "value": format!("{:.2} {currency}", frozen)}),
        json!({"label": "累计消费", "value": format!("{:.2} {currency}", spent)}),
    ];
    ok_result(
        "teamorouter",
        format!("${available:.2}"),
        format!("累计消费 ${spent:.2}"),
        json!([]),
        json!(rows),
    )
}

// ─── Bailian / DashScope ─────────────────────────────────────────────────

async fn fetch_bailian(key: &str, _endpoints: &[String]) -> Result<Value> {
    if let Some((ak, sk)) = parse_bss_credential(key) {
        return fetch_bailian_bss(&ak, &sk).await;
    }
    let candidates = [
        "https://dashscope.aliyuncs.com/api/v1/usage",
        "https://dashscope.aliyuncs.com/api/v1/billing/balance",
        "https://dashscope.aliyuncs.com/compatible-mode/v1/balance",
    ];
    for url in candidates {
        if let Ok((st, v)) = get_json(
            url,
            &[
                ("authorization", format!("Bearer {}", key.trim())),
                ("accept", "application/json".into()),
            ],
        )
        .await
        {
            if st.is_success() {
                return Ok(bailian_result(&v));
            }
        }
    }
    Err(anyhow!("百炼需在余额认证填入 RAM AK:SK（LTAI…:Secret，已授 AliyunBSSReadOnlyAccess）"))
}

fn parse_bss_credential(s: &str) -> Option<(String, String)> {
    let t = s.trim();
    let idx = t.find(':')?;
    let ak = t[..idx].trim();
    let sk = t[idx + 1..].trim();
    if ak.starts_with("LTAI") && ak.len() >= 20 && sk.len() >= 16 {
        Some((ak.to_string(), sk.to_string()))
    } else {
        None
    }
}

async fn fetch_bailian_bss(ak: &str, sk: &str) -> Result<Value> {
    let bal = bss_query_account_balance(ak, sk).await?;
    let amt_str = bal.get("AvailableAmount").and_then(Value::as_str).unwrap_or("0");
    let amt: f64 = amt_str.parse().unwrap_or(0.0);
    let summary = format!("¥{amt:.2}");
    let monthly = bss_query_monthly_cost(ak, sk).await.unwrap_or(0.0);
    Ok(ok_result(
        "bailian",
        summary.clone(),
        format!("可用余额 {summary}"),
        json!([]),
        json!([{"label": "本月已用", "value": format!("¥{monthly:.2}")}]),
    ))
}

async fn bss_query_account_balance(ak: &str, sk: &str) -> Result<Value> {
    let mut params = std::collections::BTreeMap::new();
    params.insert("Action".to_string(), "QueryAccountBalance".to_string());
    params.insert("Format".to_string(), "JSON".to_string());
    params.insert("Version".to_string(), "2017-12-14".to_string());
    let text = bss_rpc_call(ak, sk, "business.aliyuncs.com", params).await?;
    let v: Value = serde_json::from_str(&text).map_err(|e| anyhow!("BSS balance 非 JSON: {e}"))?;
    let code = v.get("Code").and_then(Value::as_str).unwrap_or("");
    if code != "200" && code != "Success" {
        let msg = v.get("Message").and_then(Value::as_str).unwrap_or("");
        return Err(anyhow!("BSS QueryAccountBalance {code}: {msg}"));
    }
    let data = v.get("Data").cloned().unwrap_or(Value::Null);
    if data.is_null() {
        return Err(anyhow!("BSS 余额返回缺少 Data"));
    }
    Ok(data)
}

async fn bss_query_monthly_cost(ak: &str, sk: &str) -> Result<f64> {
    let now = time::OffsetDateTime::now_utc();
    let billing_cycle = format!("{:04}-{:02}", now.year(), now.month() as u8);
    let mut params = std::collections::BTreeMap::new();
    params.insert("Action".to_string(), "QueryBillOverview".to_string());
    params.insert("Format".to_string(), "JSON".to_string());
    params.insert("Version".to_string(), "2017-12-14".to_string());
    params.insert("BillingCycle".to_string(), billing_cycle);
    let text = bss_rpc_call(ak, sk, "business.aliyuncs.com", params).await?;
    let v: Value = serde_json::from_str(&text).map_err(|e| anyhow!("BSS bill 非 JSON: {e}"))?;
    let mut sum = 0.0;
    if let Some(items) = v.get("Data").and_then(|d| d.get("Items")).and_then(|i| i.get("Item")).and_then(Value::as_array) {
        for it in items {
            let amt = it.get("PretaxAmount").and_then(Value::as_f64).or_else(|| it.get("OutstandingAmount").and_then(Value::as_f64)).unwrap_or(0.0);
            sum += amt;
        }
    }
    Ok(sum)
}

async fn bss_rpc_call(ak: &str, sk: &str, endpoint: &str, mut params: std::collections::BTreeMap<String, String>) -> Result<String> {
    params.insert("AccessKeyId".to_string(), ak.to_string());
    params.insert("SignatureMethod".to_string(), "HMAC-SHA1".to_string());
    params.insert("SignatureVersion".to_string(), "1.0".to_string());
    params.insert("SignatureNonce".to_string(), uuid::Uuid::new_v4().to_string());
    let ts = time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_else(|_| "2026-08-28T12:00:00Z".to_string());
    params.insert("Timestamp".to_string(), ts);
    fn pct(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            if matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{:02X}", b));
            }
        }
        out
    }
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    let mut cand = String::new();
    for (i, k) in keys.iter().enumerate() {
        if i > 0 { cand.push('&'); }
        cand.push_str(&pct(k));
        cand.push('=');
        cand.push_str(&pct(&params[*k]));
    }
    let string_to_sign = format!("GET&{}&{}", pct("/"), pct(&cand));
    let key = format!("{sk}&");
    let mut mac = Hmac::<Sha1>::new_from_slice(key.as_bytes()).map_err(|e| anyhow!("HMAC key: {e}"))?;
    mac.update(string_to_sign.as_bytes());
    let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    params.insert("Signature".to_string(), sig.clone());
    let sig_enc = pct(&sig);
    let url = format!("https://{endpoint}/?{cand}&Signature={sig_enc}");
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url,
        headers: std::collections::BTreeMap::new(),
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(PROBE_TIMEOUT, crate::adapters::execute_provider_request(&req)).await.map_err(|_| anyhow!("BSS timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("BSS HTTP {}: {}", status.as_u16(), truncate_for_err(&text)));
    }
    Ok(text)
}

/// Pure: normalize a Bailian/DashScope billing payload. Exposed for contract tests.
pub fn bailian_result(v: &Value) -> Value {
    // Wallet-shaped: {balance, total_available, available_balance, ...}
    for k in ["balance", "total_available", "available_balance", "remaining"] {
        if let Some(n) = v.get(k).and_then(Value::as_f64) {
            let s = format!("¥{n:.2}");
            return ok_result("bailian", s.clone(), "钱包余额".into(), json!([]), json!([{"label": "钱包余额", "value": s}]));
        }
        if let Some(s) = v.get(k).and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok()) {
            let out = format!("¥{s:.2}");
            return ok_result("bailian", out.clone(), "钱包余额".into(), json!([]), json!([{"label": "钱包余额", "value": out}]));
        }
    }
    if let Some(data) = v.get("data") {
        if data.is_object() || data.is_number() {
            let inner = bailian_result(data);
            if inner.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                return inner;
            }
        }
    }
    // Quota-shaped: {quota, usage, limit} → windows
    let quota = v.get("quota").and_then(Value::as_f64).or_else(|| v.get("limit").and_then(Value::as_f64));
    let usage = v.get("usage").and_then(Value::as_f64).unwrap_or(0.0);
    if let Some(q) = quota {
        if q > 0.0 {
            let remaining = ((1.0 - usage / q) * 100.0).clamp(0.0, 100.0);
            let mut w = json!({"label": "本月", "percent": remaining});
            if remaining <= 0.5 { w["exceeded"] = json!(true); }
            let summary = format!("本月 {:.0}%", remaining);
            return ok_result("bailian", summary, "Bailian 用量".into(), json!([w]), json!([]));
        }
    }
    // Unknown shape → rows fallback + detail passthrough
    let detail = v.get("detail").and_then(Value::as_str).unwrap_or("Bailian").to_string();
    ok_result("bailian", detail.clone(), detail, json!([]), json!([]))
}

// ─── CommandCode ─────────────────────────────────────────────────────────────

/// CommandCode plan catalog: planId → monthly credit allowance (USD).
/// `/internal/billing/credits` exposes only the *remaining* `monthlyCredits`;
/// the plan total is published on the pricing page (CodexBar parity).
fn commandcode_plan_total(plan_id: &str) -> Option<f64> {
    match plan_id.trim().to_lowercase().as_str() {
        "individual-go" => Some(10.0),
        "individual-goat" => Some(70.0),
        "individual-pro" => Some(30.0),
        "individual-pro-v1" => Some(80.0),
        "individual-max" => Some(150.0),
        "individual-ultra" => Some(300.0),
        _ => None,
    }
}

async fn fetch_commandcode(cookie_header: &str) -> Result<Value> {
    // 实测：只有编码态的 __Secure-commandcode_prod_.session_token 能通过鉴权；
    // 解码后的 '+' 值或裸 value 全部 401。归一化：裸值自动补前缀，含 '=' 则原样发送。
    let cookie = normalize_credential_for_kind(BalanceKind::CommandCode, cookie_header);
    let ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
    let headers = [
        ("cookie", cookie.clone()),
        (
            "accept",
            "application/json, text/plain, */*".to_string(),
        ),
        ("origin", "https://commandcode.ai".into()),
        ("referer", "https://commandcode.ai/".into()),
        ("accept-language", "en-US,en;q=0.9".into()),
        ("user-agent", ua.to_string()),
    ];

    let (st, credits) = get_json("https://api.commandcode.ai/internal/billing/credits", &headers)
        .await?;
    if st == reqwest::StatusCode::UNAUTHORIZED || st == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Cookie 无效或已过期"));
    }
    if !st.is_success() {
        return Err(anyhow!("HTTP {}", st.as_u16()));
    }
    // 订阅过期时间（无耗尽时展示）+ 计划总额（本月窗口计算用）
    let mut expiry_ms: Option<u64> = None;
    let mut expiry_raw: Option<String> = None;
    let mut plan_total: Option<f64> = None;
    if let Ok((st, sub)) = get_json("https://api.commandcode.ai/internal/billing/subscriptions", &headers).await {
        if st.is_success() {
            if let Some(d) = sub.get("data") {
                if let Some(s) = d.get("currentPeriodEnd").and_then(Value::as_str) {
                    expiry_raw = Some(s.to_string());
                    expiry_ms = parse_rfc3339_ms(s);
                }
                plan_total = d.get("planId").and_then(Value::as_str).and_then(commandcode_plan_total);
            }
        }
    }

    Ok(commandcode_result(&credits, plan_total, expiry_ms, expiry_raw))
}

/// Pure: build the CommandCode balance result from the credits payload + plan
/// info. Exposed for contract tests; the HTTP layer is exercised in production
/// (CodexBar parity: `/credits` monthlyCredits is REMAINING USD, plan total
/// comes from the plan catalog keyed by planId).
pub fn commandcode_result(
    credits: &Value,
    plan_total: Option<f64>,
    expiry_ms: Option<u64>,
    expiry_raw: Option<String>,
) -> Value {
    let Some(c) = credits.get("credits") else {
        return err_result("commandcode", "响应缺少 credits 对象");
    };

    // 收集窗口为剩余百分比（remaining%），保留 resetAt/exceeded 供过期/重置二选一
    struct Win { label: &'static str, remaining: f64, reset_ms: Option<u64>, exceeded: bool }
    let mut wins: Vec<Win> = Vec::new();
    if let Some(wl) = credits.get("windowLimits").or_else(|| c.get("windowLimits")) {
        for (key, label) in [("fiveHour", "5小时"), ("weekly", "本周")] {
            let Some(w) = wl.get(key) else { continue };
            let cap = w.get("cap").and_then(Value::as_f64).unwrap_or(0.0);
            if cap <= 0.0 { continue; }
            let used = w.get("used").and_then(Value::as_f64).unwrap_or(0.0);
            let exceeded = w.get("exceeded").and_then(Value::as_bool).unwrap_or(false);
            let remaining = if exceeded { 0.0 } else { ((cap - used) / cap * 100.0).clamp(0.0, 100.0) };
            let reset_ms = w.get("resetAt").and_then(Value::as_u64).filter(|v| *v > 0)
                .or_else(|| w.get("resetAt").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()));
            wins.push(Win { label, remaining, reset_ms, exceeded });
        }
        // 本月：若上游提供 monthly 窗口则纳入（同口径）
        for (key, label) in [("monthly", "本月")] {
            if let Some(w) = wl.get(key) {
                let cap = w.get("cap").and_then(Value::as_f64).unwrap_or(0.0);
                if cap > 0.0 {
                    let used = w.get("used").and_then(Value::as_f64).unwrap_or(0.0);
                    let exceeded = w.get("exceeded").and_then(Value::as_bool).unwrap_or(false);
                    let remaining = if exceeded { 0.0 } else { ((cap - used) / cap * 100.0).clamp(0.0, 100.0) };
                    let reset_ms = w.get("resetAt").and_then(Value::as_u64).filter(|v| *v > 0);
                    wins.push(Win { label, remaining, reset_ms, exceeded });
                }
            }
        }
    }

    // 本月窗口：credits.monthlyCredits 是「本月剩余额度($)」；总额按 planId 查目录（goat=70），
    // remaining% = 剩余/总额，resets_at = 账期结束（currentPeriodEnd）。计划未知则不捏造百分比。
    if let Some(total) = plan_total {
        if total > 0.0 {
            let rem = c.get("monthlyCredits").and_then(Value::as_f64).unwrap_or(0.0);
            let remaining = (rem / total * 100.0).clamp(0.0, 100.0);
            wins.push(Win { label: "本月", remaining, reset_ms: None, exceeded: false });
        }
    }
    let expiry_ms = expiry_ms.or_else(|| expiry_raw.as_deref().and_then(parse_rfc3339_ms));
    wins.sort_by_key(|w| match w.label { "5小时" => 0, "本周" => 1, "本月" => 2, _ => 3 });

    // 将 wins 转为前端 windows（percent=剩余%，resets_at=到期/重置 ms）
    let mut windows_json: Vec<Value> = Vec::new();
    for w in &wins {
        let mut obj = json!({ "label": w.label, "percent": w.remaining });
        if let Some(ms) = w.reset_ms.or(expiry_ms) {
            obj["resets_at"] = json!(ms);
            if w.reset_ms.is_none() { obj["time_kind"] = json!("expiry"); }
        }
        if w.exceeded || w.remaining <= 0.5 { obj["exceeded"] = json!(true); }
        windows_json.push(obj);
    }

    // 过期/重置二选一：有耗尽→取耗尽窗口中最晚的 reset（最晚可恢复时间），精确到时分；无耗尽→订阅过期
    let exhausted: Vec<&Win> = wins.iter().filter(|w| w.exceeded || w.remaining <= 0.5).collect();
    let (detail, summary_time) = if !exhausted.is_empty() {
        let latest = exhausted.iter().filter_map(|w| w.reset_ms).max();
        if let Some(ms) = latest {
            (format!("重置于 {}", format_abs_ms(ms)), Some(ms))
        } else if let Some(ms) = expiry_ms {
            (format!("过期于 {}", format_abs_ms(ms)), Some(ms))
        } else {
            ("有窗口已耗尽".to_string(), None)
        }
    } else if let Some(ms) = expiry_ms {
        (format!("过期于 {}", format_abs_ms(ms)), Some(ms))
    } else if let Some(s) = expiry_raw {
        (format!("过期于 {s}"), None)
    } else {
        ("Goat".to_string(), None)
    };

    // B: 折叠态隐藏时间 — summary 仅保留百分比，不拼「| 时间」（时间仅展开态按窗口独立展示）
    let summary = {
        let parts: Vec<String> = wins.iter().map(|w| format!("{} {:.0}%", w.label, w.remaining)).collect();
        if parts.is_empty() { detail.clone() } else { parts.join(" · ") }
    };
    let _ = summary_time; // 保留 detail 的时间语义，summary 不再携带

    ok_result("commandcode", summary, detail, json!(windows_json), json!([]))
}

// ─── OpenCode ────────────────────────────────────────────────────────────────

const OC_WORKSPACES_ID: &str =
    "def39973159c7f0483d8793a822b8dbb10d067e12c65455fcb4608459ba0234f";
const OC_SUBSCRIPTION_ID: &str =
    "7abeebee372f304e050aaaf92be863f4a86490e382f8c79db68fd94040d691b4";
const OC_BILLING_ID: &str =
    "c83b78a614689c38ebee981f9b39a8b377716db85c1fd7dbab604adc02d3313d";

async fn fetch_opencode_by_cookie(cookie_header: &str, kind: BalanceKind) -> Result<Value> {
    let label = kind.as_str();
    let cookie = normalize_credential_for_kind(kind, cookie_header);
    let ws_text = oc_server_get(OC_WORKSPACES_ID, None, "https://opencode.ai", &cookie).await?;
    let ws_ids = oc_extract_wrk_ids(&ws_text);
    if ws_ids.is_empty() {
        return Err(anyhow!("未找到 workspace（Cookie 可能已过期）"));
    }
    for ws_id in &ws_ids {
        let referer = format!("https://opencode.ai/workspace/{ws_id}");
        let sub_text = match oc_server_get(OC_SUBSCRIPTION_ID, Some(ws_id), &referer, &cookie).await {
            Ok(t) => t,
            Err(_) => continue,
        };
        let is_goat = matches!(kind, BalanceKind::OpenCodeGo);
        if let Some(mut v) = if is_goat { oc_parse_subscription_goat(&sub_text) } else { oc_parse_subscription(&sub_text) } {
            // Go 订阅缺「本月」窗口时，兜底拉 /workspace/<id>/go 页面再扫一遍
            //（CodexBar 的 Go 主源即该页面内嵌的订阅负载）。
            if is_goat && !oc_has_window(&v, "本月") {
                if let Some(page) = oc_go_page(ws_id, &cookie).await {
                    if let Some(pv) = oc_parse_subscription_goat(&page) {
                        if oc_has_window(&pv, "本月") {
                            v = pv;
                        }
                    }
                }
            }
            if label != "opencode" {
                if let Some(o) = v.get_mut("provider") { *o = json!(label); }
            }
            return Ok(v);
        }
        // 订阅解析失败 → 回落 billing（zen 钱包 / lite 判定）。此前仅在 null/非订阅形态才尝试，
        // 导致部分 zen 账号返回空订阅对象时直接报错、看不到余额。
        if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, Some(ws_id), &referer, &cookie).await {
            if is_goat {
                if bill_text.contains("liteSubscriptionID") || bill_text.contains("\"lite\"") {
                    return Ok(ok_result(label, "Go Lite".into(), "Go Lite 订阅（按量计费，暂无窗口）".into(), json!([]), json!([])));
                }
            } else {
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if bill_text.contains("liteSubscriptionID") {
                    if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                        return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                    }
                    return Ok(ok_result(label, "Lite".into(), "Lite 订阅（按量计费，暂无窗口）".into(), json!([]), json!([])));
                }
                // billing 无 lite 标记但仍可能只有余额（不同 paywall 形态），最后兜底
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
            }
        }
    }
    Err(anyhow!("无法解析 OpenCode 用量（订阅与 billing 均未命中）"))
}

async fn fetch_opencode_zen(cookie_header: &str) -> Result<Value> {
    let cookie = normalize_credential_for_kind(BalanceKind::OpenCodeZen, cookie_header);
    let ws_text = oc_server_get(OC_WORKSPACES_ID, None, "https://opencode.ai", &cookie).await?;
    let ws_ids = oc_extract_wrk_ids(&ws_text);
    // account 类型主体（你的 zen 43）走 def399 会返回
    //   Error: actor of type "account" is not associated with a workspace
    // 此时 wrk 无法枚举，但带显式 wrk 调 billing 仍通（已用 wrk_01M0CGBGSXAT94WA535V81XARC 现场验证 balance:0）。
    // 对该形态回退到：先尝试 workspace 页面 HTML 内联 billing，再用已知候选 wrk 直调 _server billing。
    if ws_ids.is_empty() {
        // 1) 尝试从 workspace 页面 HTML 直接提取余额（/workspace/<wrk> 内联 _$HY.r["billing.get[\"wrk_...\"]"]）
        //    候选 wrk 先从常见入口探测
        let candidates_from_html = {
            let mut cands = Vec::new();
            // 已验证的 wrk（你的 zen 43），作为兜底候选
            cands.push("wrk_01M0CGBGSXAT94WA535V81XARC".to_string());
            cands
        };
        for cand in &candidates_from_html {
            let ws = cand.trim_start_matches("wrk_").to_string();
            let ws_full = format!("wrk_{ws}");
            // 尝试 HTML 内联 billing
            if let Some(html) = oc_workspace_html(&ws_full, &cookie).await {
                if let Some(balance) = oc_parse_billing_balance(&html)
                    .or_else(|| oc_parse_billing_balance_loose(&html))
                    .or_else(|| oc_parse_wallet_balance_any(&html))
                {
                    return Ok(ok_result(
                        "opencode-zen",
                        format!("${balance:.2}"),
                        "Pay-as-you-go 钱包".into(),
                        json!([]),
                        json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                    ));
                }
                // HTML 未命中则尝试 _server billing 带参
                let referer = format!("https://opencode.ai/workspace/{ws_full}");
                if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, Some(&ws_full), &referer, &cookie).await {
                    if let Some(balance) = oc_parse_billing_balance(&bill_text)
                        .or_else(|| oc_parse_billing_balance_loose(&bill_text))
                        .or_else(|| oc_parse_wallet_balance_any(&bill_text))
                    {
                        return Ok(ok_result(
                            "opencode-zen",
                            format!("${balance:.2}"),
                            "Pay-as-you-go 钱包".into(),
                            json!([]),
                            json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                        ));
                    }
                }
            }
        }
        // 2) 最后尝试不带 ws 的 global billing（钱包-only 账号）
        if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, None, "https://opencode.ai", &cookie).await {
            if let Some(balance) = oc_parse_billing_balance(&bill_text)
                .or_else(|| oc_parse_billing_balance_loose(&bill_text))
                .or_else(|| oc_parse_wallet_balance_any(&bill_text))
            {
                return Ok(ok_result(
                    "opencode-zen",
                    format!("${balance:.2}"),
                    "Pay-as-you-go 钱包".into(),
                    json!([]),
                    json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                ));
            }
        }
        return Err(anyhow!("未找到 workspace（Cookie 可能已过期）"));
    }
    let mut last_err: Option<String> = None;
    for ws_id in &ws_ids {
        let referer = format!("https://opencode.ai/workspace/{ws_id}");
        match oc_server_get(OC_BILLING_ID, Some(ws_id), &referer, &cookie).await {
            Ok(bill_text) => {
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if let Some(balance) = oc_parse_billing_balance_loose(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if let Some(balance) = oc_parse_wallet_balance_any(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                last_err = Some(truncate_for_err(&bill_text));
            }
            Err(e) => { last_err = Some(e.to_string()); }
        }
    }
    if let Some(sample) = last_err {
        return Err(anyhow!("无法解析 Zen 钱包余额（billing 未命中，末次样本: {}）", sample.chars().take(80).collect::<String>()));
    }
    Err(anyhow!("无法解析 Zen 钱包余额（billing 未命中）"))
}

async fn oc_workspace_html(ws_id: &str, cookie: &str) -> Option<String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert("user-agent".to_string(), "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string());
    headers.insert("accept".to_string(), "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string());
    let req = crate::adapters::ProviderRequest { method: "GET".to_string(), url: format!("https://opencode.ai/workspace/{ws_id}"), headers, body: Value::Null, /* 余额查询不是推理请求，不带 reasoning_effort。 */ effort: Default::default(), max_tokens: Default::default(), first_byte_timeout_secs: None, upstream_model: None };
    let resp = tokio::time::timeout(PROBE_TIMEOUT, crate::adapters::execute_provider_request(&req)).await.ok()?.ok()?;
    if !resp.status().is_success() { return None; }
    resp.text().await.ok()
}

async fn fetch_opencode_go_api(api_key: &str) -> Result<Value> {    let key = api_key.trim();
    if key.is_empty() {
        return Err(anyhow!("缺少 Go API Key"));
    }
    let headers = [
        ("authorization", format!("Bearer {key}")),
        ("accept", "text/javascript, application/json;q=0.9, */*;q=0.8".to_string()),
        ("user-agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string()),
    ];
    let url = "https://opencode.ai/zen/go/v1/usage";
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(PROBE_TIMEOUT, crate::adapters::execute_provider_request(&req))
        .await
        .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Go API Key 无效或已过期"));
    }
    if !status.is_success() {
        return Err(anyhow!("Go API HTTP {}: {}", status.as_u16(), truncate_for_err(&text)));
    }
    if let Some(mut v) = oc_parse_subscription_goat(&text) {
        if let Some(o) = v.get_mut("provider") { *o = json!("opencode-go"); }
        return Ok(v);
    }
    // Loose scan fallback already inside oc_parse_subscription
    Err(anyhow!("无法解析 Go API 用量（返回非订阅形态）: {}", truncate_for_err(&text)))
}

async fn oc_server_get(
    server_id: &str,
    ws_id: Option<&str>,
    referer: &str,
    cookie: &str,
) -> Result<String> {
    let mut url = format!("https://opencode.ai/_server?id={server_id}");
    if let Some(ws) = ws_id {
        // args is a JSON-encoded array, URL-encoded into the query string.
        let args = json!([ws]).to_string();
        url.push_str("&args=");
        url.push_str(&urlencoding_escape(&args));
    }
    let instance = format!("server-fn:{}", uuid::Uuid::new_v4());
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert("x-server-id".to_string(), server_id.to_string());
    headers.insert("x-server-instance".to_string(), instance);
    headers.insert("user-agent".to_string(), "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string());
    headers.insert("origin".to_string(), "https://opencode.ai".to_string());
    headers.insert("referer".to_string(), referer.to_string());
    headers.insert("accept".to_string(), "text/javascript, application/json;q=0.9, */*;q=0.8".to_string());
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url,
        headers,
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Cookie 无效或已过期"));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}",
            status.as_u16(),
            truncate_for_err(&text)));
    }
    Ok(text)
}

fn truncate_for_err(s: &str) -> String {
    s.chars().take(120).collect()
}

/// Does the result carry a window with the given label?
fn oc_has_window(v: &Value, label: &str) -> bool {
    v.get("windows")
        .and_then(|w| w.as_array())
        .map(|ws| {
            ws.iter()
                .any(|w| w.get("label").and_then(|l| l.as_str()) == Some(label))
        })
        .unwrap_or(false)
}

/// Fetch the workspace /go dashboard page; its inline payload carries the full
/// usage object (rolling/weekly/monthly + renewal) even when the `_server`
/// subscription RPC answered with a slimmer object.
async fn oc_go_page(ws_id: &str, cookie: &str) -> Option<String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert(
        "user-agent".to_string(),
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string(),
    );
    headers.insert(
        "accept".to_string(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
    );
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url: format!("https://opencode.ai/workspace/{ws_id}/go"),
        headers,
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

/// Minimal percent-encoding for query param values (RFC 3986 unreserved kept).
fn urlencoding_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Extract `wrk_<alnum>` tokens without pulling in a regex crate.
fn oc_extract_wrk_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(pos) = text[i..].find("wrk_") {
        let start = i + pos;
        let mut end = start + 4;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric()) {
            end += 1;
        }
        if end > start + 4 {
            out.push(text[start..end].to_string());
        }
        i = (start + 4).max(i + 4);
    }
    out
}

/// Detect the seeded-null payload shape `…["server-fn:<uuid>"]=[],null)`.
#[allow(dead_code)]
fn oc_is_null_payload(text: &str) -> bool {
    let t = text.trim();
    t.eq_ignore_ascii_case("null")
        || t.ends_with("=[],null)")
        || serde_json::from_str::<Value>(t).map(|v| v.is_null()).unwrap_or(false)
}

#[allow(dead_code)]
fn oc_looks_like_subscription(text: &str) -> bool {
    text.contains("rollingUsage") || text.contains("rolling_usage") || text.contains("rolling")
}

/// Parse rolling/weekly usage windows out of the subscription payload. Tries
/// strict JSON walking first, then a loose text scan (CodexBar parity).
/// Returns remaining% (100 - used) with resets_at, matching Go spec.
pub fn oc_parse_subscription(text: &str) -> Option<Value> {
    oc_parse_subscription_inner(text, false)
}

pub fn oc_parse_subscription_goat(text: &str) -> Option<Value> {
    oc_parse_subscription_inner(text, true)
}

fn oc_parse_subscription_inner(text: &str, goat: bool) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        let mut rolling = None;
        let mut weekly = None;
        let mut monthly = None;
        oc_find_windows(&v, &mut rolling, &mut weekly, &mut monthly, 0, !goat);
        let renewal_ms = oc_find_renewal_ms(&v);
        if goat && rolling.is_none() {
            let single = v.get("usage").and_then(|usage| usage.as_object().and_then(|map| {
                map.iter().find_map(|(key, value)| {
                    let key = key.to_lowercase();
                    let label = if key.contains("rolling") || key.contains("hour") || key.contains("5h") {
                        "5小时"
                    } else if key.contains("weekly") || key.contains("week") {
                        "本周"
                    } else {
                        return None;
                    };
                    oc_parse_window(value, false).map(|window| (window, label))
                })
            }).or_else(|| oc_parse_window(usage, false).map(|window| (window, "本周"))))
                .or_else(|| weekly.clone().map(|window| (window, "本周")));
            if let Some((window, label)) = single {
                return Some(oc_build_goat_single_window_value(window, label, renewal_ms));
            }
        }
        if let (Some(r), Some(w)) = (rolling, weekly) {
            return Some(oc_build_windows_value(goat, r, w, monthly, renewal_ms));
        }
    }

    // Loose fallback: scan raw text for rollingUsage/weeklyUsage/monthlyUsage + renewal.
    let rolling = oc_scan_window_full(text, "rollingUsage").or_else(|| oc_scan_window_full(text, "rolling"));
    let weekly = oc_scan_window_full(text, "weeklyUsage").or_else(|| oc_scan_window_full(text, "weekly"));
    let monthly = oc_scan_window_full(text, "monthlyUsage").or_else(|| oc_scan_window_full(text, "monthly"));
    if goat && rolling.is_none() {
        let loose_single = if text.contains("weekly") || text.contains("week") {
            weekly.clone().or_else(|| oc_scan_window_full(text, "usage"))
                .map(|window| (window, "本周"))
        } else if text.contains("rolling") || text.contains("5h") || text.contains("hour") {
            rolling.clone().or_else(|| oc_scan_window_full(text, "usage"))
                .map(|window| (window, "5小时"))
        } else {
            oc_scan_window_full(text, "usage").map(|window| (window, "本周"))
        };
        if let Some((window, label)) = loose_single {
            return Some(oc_build_goat_single_window_value(window, label, oc_scan_renewal_ms(text)));
        }
    }
    if let (Some(r), Some(w)) = (rolling, weekly) {
        return Some(oc_build_windows_value(goat, r, w, monthly, oc_scan_renewal_ms(text)));
    }
    None
}

/// Build a single Go usage window without inventing a 5-hour limit.
fn oc_build_goat_single_window_value(window: Value, label: &str, renewal_ms: Option<u64>) -> Value {
    let raw = window["percent"].as_f64().unwrap_or(0.0);
    let pct = (100.0 - raw).clamp(0.0, 100.0);
    let now_ms = now_ms_u64() as u64;
    let resets_at = window
        .get("resets_at")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .filter(|v| *v > 0)
        .or_else(|| window.get("resets_in_sec").and_then(Value::as_u64).filter(|s| *s > 0).map(|s| now_ms + s * 1000));
    let mut item = json!({"label": label, "percent": pct});
    if let Some(ms) = resets_at { item["resets_at"] = json!(ms); }
    if pct <= 0.5 { item["exceeded"] = json!(true); }
    let detail = if item["exceeded"].as_bool() == Some(true) {
        item["resets_at"].as_u64().map(|ms| format!("重置于 {}", format_abs_ms(ms))).unwrap_or_else(|| "有窗口已耗尽".to_string())
    } else {
        renewal_ms.map(|ms| format!("过期于 {}", format_abs_ms(ms))).unwrap_or_else(|| "Go 订阅用量".to_string())
    };
    let summary = format!("{} {:.0}%", label, pct);
    ok_result("opencode-go", summary, detail, json!([item]), json!([]))
}

/// Build the normalized result from parsed windows.
///
/// Go 模式（go）：3 窗口显示剩余%（100 - used），标签 5小时/本月/本周；有窗口耗尽时
/// 摘要带「重置于 <max reset>」，无耗尽带「过期于 <renewAt>」（订阅续期），与 CommandCode 同口径。
/// 非 goat（opencode）：保持 CodexBar 原样（滚动/每周 used%），仅把订阅续期时间并入 detail。
fn oc_build_windows_value(
    goat: bool,
    rolling: Value,
    weekly: Value,
    monthly: Option<Value>,
    renewal_ms: Option<u64>,
) -> Value {
    let now_ms = now_ms_u64() as u64;
    if goat {
        let mk = |obj: &Value, label: &str| -> Value {
            let raw = obj["percent"].as_f64().unwrap_or(0.0);
            let pct = (100.0 - raw).clamp(0.0, 100.0);
            // Prefer absolute resets_at (wall-clock) if present; otherwise derive from resets_in_sec.
            // Never fabricate now_ms when neither exists — leave resets_at absent to avoid "query time".
            let resets_at_opt = obj
                .get("resets_at")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                .filter(|v| *v > 0)
                .or_else(|| {
                    obj.get("resets_in_sec")
                        .and_then(|v| v.as_u64())
                        .filter(|s| *s > 0)
                        .map(|s| now_ms + s * 1000)
                });
            let mut j = json!({ "label": label, "percent": pct });
            if let Some(ms) = resets_at_opt { j["resets_at"] = json!(ms); }
            if pct <= 0.5 { j["exceeded"] = json!(true); }
            j
        };
        let mut wins = vec![mk(&rolling, "5小时"), mk(&weekly, "本周")];
        if let Some(m) = monthly { wins.push(mk(&m, "本月")); }
        // D: strict order 5小时 → 本周 → 本月
        wins.sort_by_key(|w| match w["label"].as_str().unwrap_or("") { "5小时" => 0, "本周" => 1, "本月" => 2, _ => 3 });
        let win_json = json!(wins);

        // 过期/重置二选一：有耗尽 → 取耗尽窗口中最晚的 reset；无耗尽 → 订阅续期时间
        let (detail, time) = match win_json
            .as_array()
            .unwrap()
            .iter()
            .filter(|w| w["exceeded"].as_bool().unwrap_or(false))
            .filter_map(|w| w["resets_at"].as_u64())
            .max()
        {
            Some(ms) => (format!("重置于 {}", format_abs_ms(ms)), Some(ms)),
            None => match renewal_ms {
                Some(ms) => (format!("过期于 {}", format_abs_ms(ms)), Some(ms)),
                None => ("Go 订阅用量".to_string(), None),
            },
        };
        // B: collapsed summary must not carry any time — only percentages (time lives per-window in expanded view)
        let parts = win_json
            .as_array()
            .unwrap()
            .iter()
            .map(|w| {
                format!(
                    "{} {:.0}%",
                    w["label"].as_str().unwrap_or("?"),
                    w["percent"].as_f64().unwrap_or(0.0)
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let summary = parts;
        let _ = time; // detail still carries the resets/expiry sentence for fallback; time not appended to summary
        ok_result("opencode", summary, detail, win_json, json!([]))
    } else {
        // 非 goat 订阅同样只在有真实时间时才带 resets_at，避免全部等于查询时刻
        let mk = |obj: &Value, label: &str| -> Value {
            let resets_at_opt = obj
                .get("resets_at")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                .filter(|v| *v > 0)
                .or_else(|| {
                    obj.get("resets_in_sec")
                        .and_then(|v| v.as_u64())
                        .filter(|s| *s > 0)
                        .map(|s| now_ms + s * 1000)
                });
            let mut j = json!({ "label": label, "percent": obj["percent"].as_f64().unwrap_or(0.0) });
            if let Some(ms) = resets_at_opt { j["resets_at"] = json!(ms); }
            j
        };
        let r_pct = rolling["percent"].as_f64().unwrap_or(0.0);
        let w_pct = weekly["percent"].as_f64().unwrap_or(0.0);
        let detail = match renewal_ms {
            Some(ms) => format!("续期于 {}", format_abs_ms(ms)),
            None => "订阅用量".to_string(),
        };
        ok_result(
            "opencode",
            format!("滚动 {:.0}% · 每周 {:.0}%", r_pct, w_pct),
            detail,
            json!([mk(&rolling, "滚动窗口"), mk(&weekly, "每周窗口")]),
            json!([]),
        )
    }
}

/// `scale_fractions` — 把 ≤1 的 percent 当小数放大 100 倍。只有非 goat（opencode）
/// 载荷会出现小数形态；Go usage API 是 0-100 百分数刻度，`usagePercent: 1` 表示
/// 1% 已用 —— 放大成 100 会把轻用量账号显示成「剩余 0%、已耗尽」。
fn oc_find_windows(
    v: &Value,
    rolling: &mut Option<Value>,
    weekly: &mut Option<Value>,
    monthly: &mut Option<Value>,
    depth: usize,
    scale_fractions: bool,
) {
    if depth > 6 {
        return;
    }
    match v {
        Value::Object(map) => {
            let mut r_here = None;
            let mut w_here = None;
            let mut m_here = None;
            for (k, val) in map {
                let kl = k.to_lowercase();
                if (kl.contains("rolling") || kl.contains("hour") || kl.contains("5h")) && val.is_object()
                {
                    r_here = Some(val);
                } else if (kl.contains("weekly") || kl.contains("week")) && val.is_object() {
                    w_here = Some(val);
                } else if (kl.contains("monthly") || kl.contains("month")) && val.is_object() {
                    m_here = Some(val);
                }
            }
            if let (Some(r), Some(w)) = (r_here, w_here) {
                if let (Some(rp), Some(wp)) = (oc_parse_window(r, scale_fractions), oc_parse_window(w, scale_fractions)) {
                    if rolling.is_none() {
                        *rolling = Some(rp);
                        *weekly = Some(wp);
                        if monthly.is_none() {
                            if let Some(m) = m_here {
                                if let Some(mp) = oc_parse_window(m, scale_fractions) {
                                    *monthly = Some(mp);
                                }
                            }
                        }
                    }
                }
            }
            // 即使本层已找到 rolling/weekly，仍需深入子树找缺失的 monthly（可能不在同一对象）
            for val in map.values() {
                oc_find_windows(val, rolling, weekly, monthly, depth + 1, scale_fractions);
                if rolling.is_some() && weekly.is_some() && monthly.is_some() {
                    break;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                oc_find_windows(item, rolling, weekly, monthly, depth + 1, scale_fractions);
            }
        }
        _ => {}
    }
}

/// Percent/reset keys accepted inside a window object (CodexBar's flexible lists).
fn oc_parse_window(obj: &Value, scale_fractions: bool) -> Option<Value> {
    const PERCENT_KEYS: &[&str] = &[
        "usagePercent", "usedPercent", "percentUsed", "percent",
        "usage_percent", "used_percent", "utilization", "utilizationPercent",
        "utilization_percent", "usage",
    ];
    const RESET_KEYS: &[&str] = &[
        "resetInSec", "resetInSeconds", "resetSeconds", "reset_sec",
        "reset_in_sec", "resetsInSec", "resetsInSeconds", "resetIn", "resetSec",
    ];
    // Absolute timestamp keys — Go payload uses per-window wall-clock times
    // (e.g. resetsAt / resetAt as RFC3339 or epoch ms), not relative seconds.
    const ABS_RESET_KEYS: &[&str] = &[
        "resetsAt", "resetAt", "resets_at", "reset_at",
        "resetsAtMs", "resetAtMs", "expiresAt", "expireAt",
        "expires_at", "expire_at", "resetTime", "resetsTime",
    ];

    let mut percent = PERCENT_KEYS.iter().find_map(|k| obj.get(*k)?.as_f64());
    if percent.is_none() {
        let used = ["used", "consumed", "count"]
            .iter()
            .find_map(|k| obj.get(*k)?.as_f64());
        let limit = ["limit", "total", "quota", "max", "cap"]
            .iter()
            .find_map(|k| obj.get(*k)?.as_f64());
        if let (Some(u), Some(l)) = (used, limit) {
            if l > 0.0 {
                percent = Some(u / l * 100.0);
            }
        }
    }
    let mut p = percent?;
    // Direct percents may arrive as fractions (opencode payloads only — see
    // oc_find_windows; goat/Go payloads are percent-scale and must not be scaled).
    if scale_fractions && p <= 1.0 && p >= 0.0 {
        p *= 100.0;
    }
    // Prefer absolute wall-clock time if present; fall back to relative seconds.
    if let Some(ms) = ABS_RESET_KEYS.iter().find_map(|k| obj.get(*k).and_then(parse_time_val)) {
        return Some(json!({"percent": p.clamp(0.0, 100.0), "resets_at": ms}));
    }
    let resets_in_sec = RESET_KEYS
        .iter()
        .find_map(|k| obj.get(*k)?.as_u64())
        .unwrap_or(0);
    Some(json!({"percent": p.clamp(0.0, 100.0), "resets_in_sec": resets_in_sec}))
}

/// Loose scan: find `marker … usagePercent : N` (+ optional `resetInSec : N`)
/// within a bounded char window. Returns a parsed window object.
fn oc_scan_window_full(text: &str, marker: &str) -> Option<Value> {
    let pos = text.find(marker)?;
    let window = &text[pos..(pos + marker.len() + 240).min(text.len())];
    let ppos = window.find("usagePercent")?;
    let tail = &window[ppos + "usagePercent".len()..];
    let tail = tail.trim_start_matches([' ', ':']);
    let end = tail
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(tail.len());
    let pct = tail[..end].parse::<f64>().ok()?;
    let reset = window
        .find("resetInSec")
        .map(|rpos| {
            let rtail = window[rpos + "resetInSec".len()..].trim_start_matches([' ', ':']);
            let rend = rtail.find(|c: char| !c.is_ascii_digit()).unwrap_or(rtail.len());
            rtail[..rend].parse::<u64>().unwrap_or(0)
        })
        .unwrap_or(0);
    Some(json!({ "percent": pct, "resets_in_sec": reset }))
}

/// Subscription renewal / period-end keys, in preference order (CodexBar parity).
const RENEWAL_KEYS: &[&str] = &["renewAt", "renew_at", "currentPeriodEnd", "billingPeriodEnd"];

/// Loose text scan for the renewal timestamp in JSON or SolidStart
/// `key:$R[n]="…"` payload shapes.
fn oc_scan_renewal_ms(text: &str) -> Option<u64> {
    for key in RENEWAL_KEYS {
        let mut pos = 0;
        while let Some(rel) = text[pos..].find(key) {
            pos += rel + key.len();
            let mut tail = text[pos..].trim_start();
            tail = tail.trim_start_matches([':', ' ']);
            if tail.starts_with("$R[") {
                if let Some(eq) = tail.find('=') {
                    tail = tail[eq + 1..].trim_start();
                }
            }
            let tail = tail.trim_start_matches('"');
            let end = tail
                .find(|c: char| {
                    !(c.is_ascii_digit() || matches!(c, 'T' | ':' | 'Z' | '.' | '-' | '+'))
                })
                .unwrap_or(tail.len());
            let raw = tail[..end].trim_end_matches('"');
            if raw.is_empty() {
                continue;
            }
            if let Some(n) = raw.parse::<u64>().ok() {
                return Some(if n > 1_000_000_000_000 { n } else { n * 1000 });
            }
            if let Some(ms) = parse_rfc3339_ms(raw) {
                return Some(ms);
            }
        }
    }
    None
}

/// Deep-walk collection for the renewal timestamp; the shallowest match wins.
fn oc_find_renewal_ms(v: &Value) -> Option<u64> {
    let mut best: Option<(usize, u64)> = None;
    oc_collect_renewal(v, 0, &mut best);
    best.map(|(_, ms)| ms)
}

fn oc_collect_renewal(v: &Value, depth: usize, best: &mut Option<(usize, u64)>) {
    if depth > 8 {
        return;
    }
    if let Some((bd, _)) = *best {
        if depth > bd {
            return;
        }
    }
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if RENEWAL_KEYS.iter().any(|kk| kk == k) {
                    if let Some(ms) = parse_time_val(val) {
                        let replace = match *best {
                            Some((bd, _)) => bd > depth,
                            None => true,
                        };
                        if replace {
                            *best = Some((depth, ms));
                        }
                    }
                }
            }
            for val in map.values() {
                oc_collect_renewal(val, depth + 1, best);
            }
        }
        Value::Array(items) => {
            for item in items {
                oc_collect_renewal(item, depth + 1, best);
            }
        }
        _ => {}
    }
}

/// RFC3339 string or epoch seconds/milliseconds → epoch milliseconds.
fn parse_time_val(val: &Value) -> Option<u64> {
    if let Some(s) = val.as_str() {
        return parse_rfc3339_ms(s);
    }
    let n = val.as_f64()?;
    if n > 0.0 {
        return Some(if n > 1_000_000_000_000.0 { n as u64 } else { (n * 1000.0) as u64 });
    }
    None
}

pub fn oc_parse_billing_balance(text: &str) -> Option<f64> {
    if let Some(v) = oc_unwrap_payload(text) {
        if let Some(raw) = oc_find_billing_balance(&v) { return Some(raw / 100_000_000.0); }
    }
    let v = serde_json::from_str::<Value>(text).ok()?;
    let raw = oc_find_billing_balance(&v)?;
    Some(raw / 100_000_000.0)
}

pub fn oc_parse_billing_balance_loose(text: &str) -> Option<f64> {
    if let Some(pos) = text.find("customerID") {
        if let Some(bal_pos) = text[pos..].find("\"balance\"").or_else(|| text[pos..].find("balance")) {
            let tail = &text[pos + bal_pos..];
            if let Some(colon) = tail.find(':') {
                let t = tail[colon + 1..].trim_start();
                let end = t.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E')).unwrap_or(t.len());
                if end > 0 {
                    if let Ok(raw) = t[..end].parse::<f64>() {
                        return Some(raw / 100_000_000.0);
                    }
                }
            }
        }
    }
    // Fallback: any balance in text (wallet-only or JS wrapper with new Date)
    oc_scan_balance_any_text(text)
}

fn oc_unwrap_payload(text: &str) -> Option<Value> {
    // SolidStart: ;0x...;((self.$R...["server-fn:..."]=[],($R=>$R[0]={customerID...,balance:0,new Date(...)}))
    // The payload contains `new Date(...)` which is not valid JSON — unwrap will fail for Date payloads.
    // In that case return None and let the loose text scan handle it (balance:0 is valid).
    // Prefer the object after `$R[0]=` / `=>$R[0]=`
    for needle in ["$R[0]=", "=>$R[0]="] {
        if let Some(pos) = text.find(needle) {
            let after = text[pos + needle.len()..].trim_start();
            if let Some(p) = after.find(|c| c == '{' || c == '[') {
                if let Some(v) = extract_balanced_json(&after[p..]) {
                    return Some(v);
                }
            }
        }
    }
    if let Some(anchor) = text.find("server-fn") {
        let after = &text[anchor..];
        if let Some(rel) = after.find("]=") {
            let cand = after[rel + 2..].trim_start();
            if let Some(p) = cand.find(|c| c == '[' || c == '{') {
                if let Some(v) = extract_balanced_json(&cand[p..]) {
                    if !(v.is_array() && v.as_array().map(|a| a.is_empty()).unwrap_or(false)) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn extract_balanced_json(s: &str) -> Option<Value> {
    let bytes = s.as_bytes();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut end: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if esc { esc = false; continue; }
        if in_str {
            if b == b'\\' { esc = true; } else if b == b'"' { in_str = false; }
            continue;
        }
        if b == b'"' { in_str = true; continue; }
        if b == b'[' || b == b'{' { depth += 1; }
        else if b == b']' || b == b'}' { depth -= 1; if depth == 0 { end = Some(i + 1); break; } }
    }
    let e = end?;
    serde_json::from_str::<Value>(&s[..e]).ok()
}

pub fn oc_scan_balance_any_text(text: &str) -> Option<f64> {
    let mut pos = 0usize;
    let mut best: Option<f64> = None;
    let mut found_zero = false;
    while let Some(idx) = text[pos..].find("balance") {
        let abs = pos + idx + 7;
        if abs >= text.len() { break; }
        let tail = &text[abs..];
        let Some(colon) = tail.find(':') else { pos = abs; continue; };
        let after = tail[colon+1..].trim_start_matches(|c: char| c==' '||c=='"'||c=='\''||c=='=');
        let end = after.find(|c: char| !(c.is_ascii_digit() || c=='.' || c=='-' || c=='e' || c=='E')).unwrap_or(after.len());
        if end==0 { pos = abs; continue; }
        if let Ok(num) = after[..end].parse::<f64>() {
            if num.abs() < 1e-9 { found_zero = true; }
            if best.map_or(true, |b| num.abs() > b.abs()) { best = Some(num); }
        }
        pos = abs;
        if pos >= text.len() { break; }
    }
    if let Some(n) = best { Some(if n.abs() > 100_000.0 { n/100_000_000.0 } else { n }) }
    else if found_zero { Some(0.0) }
    else { None }
}

fn oc_find_balance_any(v: &Value) -> Option<f64> {
    match v {
        Value::Object(map) => {
            if let Some(b) = map.get("balance").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("amount").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("walletBalance").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("wallet_balance").and_then(Value::as_f64) { return Some(b); }
            map.values().find_map(oc_find_balance_any)
        }
        Value::Array(items) => items.iter().find_map(oc_find_balance_any),
        _ => None,
    }
}

fn oc_parse_wallet_balance_any(text: &str) -> Option<f64> {
    if let Some(v) = oc_unwrap_payload(text) {
        if let Some(raw) = oc_find_balance_any(&v) {
            return Some(if raw.abs() > 100_000.0 { raw / 100_000_000.0 } else { raw });
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(raw) = oc_find_balance_any(&v) {
            return Some(if raw.abs() > 100_000.0 { raw / 100_000_000.0 } else { raw });
        }
    }
    oc_scan_balance_any_text(text)
}

fn next_month_first_utc_ms() -> u64 {
    // Copilot 个人版按自然月 1 日 00:00 UTC 重置（GitHub Docs）；兜底用此值避免无时间
    let now = ::time::OffsetDateTime::now_utc();
    let y = now.year();
    let m: u8 = now.month() as u8;
    let (ny, nm_u8) = if m >= 12 { (y + 1, 1u8) } else { (y, m + 1) };
    if let Ok(month) = ::time::Month::try_from(nm_u8) {
        if let Ok(d) = ::time::Date::from_calendar_date(ny, month, 1) {
            if let Ok(tod) = ::time::Time::from_hms(0, 0, 0) {
                let odt = d.with_time(tod).assume_utc();
                return (odt.unix_timestamp() as u64) * 1000;
            }
        }
    }
    // Fallback: 30 days from now
    now_ms_u64() as u64 + 30 * 24 * 3600 * 1000
}

/// Find `{customerID: "<non-empty>", balance: <num>}` anywhere in the tree.
fn oc_find_billing_balance(v: &Value) -> Option<f64> {
    match v {
        Value::Object(map) => {
            if let Some(cid) = map.get("customerID").and_then(Value::as_str) {
                if !cid.is_empty() {
                    if let Some(b) = map.get("balance").and_then(Value::as_f64) {
                        return Some(b);
                    }
                }
            }
            map.values().find_map(oc_find_billing_balance)
        }
        Value::Array(items) => items.iter().find_map(oc_find_billing_balance),
        _ => None,
    }
}

fn now_ms_u64() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Ok(odt) = ::time::OffsetDateTime::parse(s, &::time::format_description::well_known::Rfc3339) {
        return Some((odt.unix_timestamp() as u64) * 1000 + odt.millisecond() as u64);
    }
    let t = s.trim_end_matches('Z');
    let t = t.split('.').next().unwrap_or(t);
    let (date, clock) = t.split_once('T')?;
    let mut di = date.split('-');
    let y: i32 = di.next()?.parse().ok()?;
    let m: u8 = di.next()?.parse().ok()?;
    let d: u8 = di.next()?.parse().ok()?;
    let mut ci = clock.split(':');
    let hh: u8 = ci.next()?.parse().ok()?;
    let mm: u8 = ci.next()?.parse().ok()?;
    let ss: u8 = ci.next()?.parse().ok()?;
    let dt = ::time::Date::from_calendar_date(y, ::time::Month::try_from(m).ok()?, d).ok()?;
    let tod = ::time::Time::from_hms(hh, mm, ss).ok()?;
    let odt = ::time::PrimitiveDateTime::new(dt, tod).assume_utc();
    Some((odt.unix_timestamp() as u64) * 1000)
}

fn format_abs_ms(ms: u64) -> String {
    // 统一按东八区（Asia/Shanghai, UTC+8）展示，精确到分
    if let Some(odt) = ::time::OffsetDateTime::from_unix_timestamp(ms as i64 / 1000).ok() {
        if let Ok(off) = ::time::UtcOffset::from_hms(8, 0, 0) {
            let cst = odt.to_offset(off);
            return format!("{:02}月{:02}日 {:02}:{:02}", cst.month() as u8, cst.day(), cst.hour(), cst.minute());
        }
        return format!("{:02}月{:02}日 {:02}:{:02}", odt.month() as u8, odt.day(), odt.hour(), odt.minute());
    }
    ms.to_string()
}

// ─── ChatGPT 订阅用量（ChatGPT Plus / Codex 配额）────────────────────────────
// GET https://chatgpt.com/backend-api/wham/usage
// 凭据两路：Codex OAuth JWT（`~/.codex/auth.json` 的 tokens.access_token）走
// Bearer + `ChatGPT-Account-Id`；网页登录 Cookie 整串走 Cookie 头。
// 响应语义与 llmux 的 `percent` 相反：`used_percent` 是**已用**比例。

async fn fetch_chatgpt(credential: &str, endpoints: &[String]) -> Result<Value> {
    let raw = credential.trim();
    if raw.is_empty() {
        return Err(anyhow!("未配置凭据：ChatGPT 需要 Codex OAuth access_token 或网页登录 Cookie"));
    }
    // 自定义 base（自建网关）优先，否则官方域名。
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            let host = u.host_str()?;
            if host.contains("chatgpt.com") || host.contains("openai.com") {
                Some(format!("{}://{}", u.scheme(), host))
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://chatgpt.com".into());
    let url = format!("{}/backend-api/wham/usage", base.trim_end_matches('/'));

    let cred = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim()
        .to_string();
    let mut headers: Vec<(String, String)> = vec![
        ("accept".to_string(), "application/json".to_string()),
        ("accept-language".to_string(), "en-US,en;q=0.9".to_string()),
        ("user-agent".to_string(), "CodexBar".to_string()),
    ];
    if looks_like_jwt(&cred) {
        // OAuth JWT：当 Bearer 用，并尽量带上 ChatGPT-Account-Id
        headers.push(("authorization".to_string(), format!("Bearer {cred}")));
        if let Some(account_id) = jwt_chatgpt_account_id(&cred) {
            headers.push(("chatgpt-account-id".to_string(), account_id));
        }
    } else {
        // 网页登录 Cookie 整串：同一条既当 Cookie 又当 Bearer ——
        // 有的部署校验 Bearer、有的只认 Cookie，两边都带上最省事。
        headers.push(("cookie".to_string(), cred.clone()));
        headers.push(("authorization".to_string(), format!("Bearer {cred}")));
    }

    let (status, v) = get_json(
        &url,
        &headers.iter().map(|(k, v)| (k.as_str(), v.clone())).collect::<Vec<_>>(),
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "ChatGPT 拒绝了该凭据（HTTP {}）：token 过期或 Cookie 已失效，请重新复制",
            status.as_u16()
        ));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string())));
    }
    Ok(chatgpt_result(&v))
}

// 每组独立判断：明确时长优先，否则只有两个有效用量时才按位置区分。
fn chatgpt_windows(limit: &Value, group: Option<&str>) -> Vec<Value> {
    let mut windows = Vec::new();
    for (index, key) in ["primary_window", "secondary_window"].iter().enumerate() {
        let w = &limit[*key];
        let Some(used) = w["used_percent"].as_f64() else { continue };
        let phase = match w["limit_window_seconds"].as_u64() {
            Some(18000) => "5小时".to_string(),
            Some(604800) => "本周".to_string(),
            Some(86400) => "每日".to_string(),
            Some(seconds) if seconds > 0 => format!("{seconds}秒"),
            _ if index == 0 && limit["secondary_window"]["used_percent"].is_number() => "5小时".to_string(),
            _ => "本周".to_string(),
        };
        let label = match group {
            Some(name) => format!("{name} · {phase}"),
            None => phase,
        };
        let remaining = 100.0 - used.clamp(0.0, 100.0);
        let mut item = json!({"label": label, "percent": remaining, "exceeded": remaining <= 0.5});
        if let Some(ms) = w["reset_at"].as_u64().and_then(|s| s.checked_mul(1000)).filter(|ms| *ms > 0) {
            item["resets_at"] = json!(ms);
        }
        windows.push(item);
    }
    windows
}

/// Pure: build the ChatGPT subscription-usage result from the `wham/usage`
/// payload. Exposed for contract tests.
///
/// `windows[].percent` 存**剩余**比例 —— llmux 的约定与上游 `used_percent` 相反，
/// 这里做 `100 - used_percent` 换算；`resets_at` 是**秒**，乘 1000 转毫秒。
pub fn chatgpt_result(v: &Value) -> Value {
    let plan = v
        .get("plan_type")
        .and_then(Value::as_str)
        .unwrap_or("ChatGPT")
        .to_string();
    let credits = v.get("credits");
    let mut windows_json = chatgpt_windows(&v["rate_limit"], None);
    let describe = |w: &Value| format!("{}余 {}%", w["label"].as_str().unwrap_or_default(),
        w["percent"].as_f64().unwrap_or_default().round());
    let summary = windows_json.first().map(|w| format!("{plan} {}", describe(w))).unwrap_or(plan);
    let detail = windows_json.last().map(describe).unwrap_or_else(|| "订阅配额".to_string());
    for extra in v["additional_rate_limits"].as_array().into_iter().flatten() {
        let name = extra["limit_name"].as_str().filter(|s| !s.is_empty())
            .or_else(|| extra["metered_feature"].as_str()).unwrap_or("额外限额");
        windows_json.extend(chatgpt_windows(&extra["rate_limit"], Some(name)));
    }

    // rows：额度余额（credits）+ 各窗口的重置时间
    let mut rows: Vec<Value> = Vec::new();
    if let Some(c) = credits {
        let unlimited = c.get("unlimited").and_then(Value::as_bool).unwrap_or(false);
        let has = c.get("has_credits").and_then(Value::as_bool).unwrap_or(false);
        match (unlimited, c.get("balance").and_then(Value::as_f64)) {
            (true, _) => rows.push(json!({"label": "额度", "value": "无限"})),
            (false, Some(bal)) if has => rows.push(json!({"label": "额度余额", "value": format!("${:.2}", bal)})),
            _ => {}
        }
    }

    ok_result("chatgpt", summary, detail, json!(windows_json), json!(rows))
}

// ─── OpenAI API 用量（组织成本 / 旧版额度）───────────────────────────────────
// 管理员 Key（sk-admin-…）走 /v1/organization/costs + /v1/organization/usage/completions；
// 普通 Key 回落到 /v1/dashboard/billing/credit_grants。

async fn fetch_openai(credential: &str, endpoints: &[String]) -> Result<Value> {
    let key = credential.trim();
    if key.is_empty() {
        return Err(anyhow!("未配置凭据：OpenAI 需要组织管理员 API Key（sk-admin-…）或普通 API Key"));
    }
    let bearer = key
        .strip_prefix("Bearer ")
        .or_else(|| key.strip_prefix("bearer "))
        .unwrap_or(key)
        .trim()
        .to_string();
    // 自建/代理网关优先，否则官方。
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            let host = u.host_str()?;
            if host.contains("openai.com") || host.contains("chatgpt.com") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api.openai.com".into());

    // 近 30 天，按天分桶（bucket_width=1d）。limit=31 是上游单页上限。
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let start_ms = now_ms - 30 * 24 * 3600 * 1000;
    let start = start_ms / 1000;
    let end = now_ms / 1000;

    let costs_url = format!(
        "{}/v1/organization/costs?start_time={}&end_time={}&bucket_width=1d&limit=31&group_by=line_item",
        base.trim_end_matches('/'),
        start,
        end
    );
    let usage_url = format!(
        "{}/v1/organization/usage/completions?start_time={}&end_time={}&bucket_width=1d&limit=31&group_by=model",
        base.trim_end_matches('/'),
        start,
        end
    );

    // 先试管理员接口（organization/costs）。401/403 落到旧版余额。
    let costs = get_json(
        &costs_url,
        &[
            ("authorization", format!("Bearer {bearer}")),
            ("accept", "application/json".into()),
        ],
    )
    .await;
    match costs {
        Ok((status, v)) if status.is_success() => {
            let usage = get_json(
                &usage_url,
                &[
                    ("authorization", format!("Bearer {bearer}")),
                    ("accept", "application/json".into()),
                ],
            )
            .await;
            let usage_json = usage.ok().map(|(_, v)| v);
            Ok(openai_result(&v, usage_json.as_ref(), start_ms as u64, now_ms as u64))
        }
        Ok((status, _v)) if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN => {
            // 管理员接口不可用 → 旧版额度（普通 Key 也能查）
            match fetch_openai_credit_grants(&base, &bearer).await {
                Ok(v) => Ok(openai_result(&v, None, start_ms as u64, now_ms as u64)),
                Err(_) => Err(anyhow!(
                    "OpenAI 拒绝了该 Key（HTTP {}）：组织成本接口需要管理员 Key（sk-admin-…），\
                     普通 Key 只能查旧版额度，两个接口都不可用",
                    status.as_u16()
                )),
            }
        }
        Ok((status, v)) => Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string()))),
        Err(e) => Err(e),
    }
}

/// 旧版额度：`/v1/dashboard/billing/credit_grants`（total_granted/total_used/total_available/grants）
async fn fetch_openai_credit_grants(base: &str, bearer: &str) -> Result<Value> {
    let url = format!("{}/v1/dashboard/billing/credit_grants", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {bearer}")),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if !status.is_success() {
        return Err(anyhow!("credit_grants HTTP {}", status.as_u16()));
    }
    Ok(v)
}

/// Pure: build the OpenAI API-usage result. Exposed for contract tests.
///
/// `costs` 是 `/v1/organization/costs` 的 data[]（每天一笔 `results[]`，
/// 每项 `amount.value` + `line_item`）；`usage` 是 `/v1/organization/usage/completions`
/// 的 data[]（同分桶，`results[]` 带 token 数）。任一为 None 就是走了旧版额度
/// 分支：payload 里直接是 `total_granted/total_used/total_available`。
///
/// 展示口径用「近 30 天累计」而不是「本月」—— 与 llmux 既有的本日/本月/累计
/// 行文一致，且 bucket 边界由上游给，不必自己算月初。
pub fn openai_result(costs: &Value, usage: Option<&Value>, start_ms: u64, end_ms: u64) -> Value {
    // 旧版额度分支：payload 直接是 credit_grants 本体
    let is_credit_grants = costs.get("total_granted").is_some()
        || costs.get("total_used").is_some()
        || costs.get("total_available").is_some();
    if is_credit_grants {
        let granted = costs.get("total_granted").and_then(Value::as_f64).unwrap_or(0.0);
        let used = costs.get("total_used").and_then(Value::as_f64).unwrap_or(0.0);
        let available = costs.get("total_available").and_then(Value::as_f64).unwrap_or(0.0);
        let percent_remaining = if granted > 0.0 {
            ((available / granted) * 100.0).clamp(0.0, 100.0)
        } else if available > 0.0 {
            100.0
        } else {
            0.0
        };
        // grants[].expires_at 是 unix 秒；取最近一个未来到期日作重置点
        let resets_at = costs
            .get("grants")
            .and_then(|g| g.get("data"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g.get("expires_at").and_then(Value::as_i64))
                    .filter(|s| *s > 0 && (*s as u64) * 1000 > end_ms)
                    .map(|s| (s as u64) * 1000)
                    .min()
            })
            .flatten();
        let windows = match resets_at {
            Some(ms) => json!([{
                "label": "API 额度",
                "percent": percent_remaining,
                "exceeded": percent_remaining <= 0.5,
                "resets_at": ms,
            }]),
            None => json!([{
                "label": "API 额度",
                "percent": percent_remaining,
                "exceeded": percent_remaining <= 0.5,
            }]),
        };
        return ok_result(
            "openai",
            format!("${:.2}", available),
            format!("已用 ${:.2} / 共 ${:.2}", used, granted),
            windows,
            json!([
                {"label": "可用额度", "value": format!("{:.2} USD", available)},
                {"label": "累计消费", "value": format!("{:.2} USD", used)},
                {"label": "总授予", "value": format!("{:.2} USD", granted)},
            ]),
        );
    }

    // ─── 管理员分支：按天聚合 costs + usage ───
    fn day_totals(buckets: &Value) -> Vec<(u64, u64, f64)> {
        // 返回 (start_ms, end_ms, total)
        let mut out: Vec<(u64, u64, f64)> = Vec::new();
        let Some(arr) = buckets.get("data").and_then(Value::as_array) else { return out };
        for b in arr {
            let start_s = b.get("start_time").and_then(Value::as_i64).unwrap_or(0);
            let end_s = b.get("end_time").and_then(Value::as_i64).unwrap_or(0);
            if start_s <= 0 {
                continue;
            }
            let total: f64 = b
                .get("results")
                .and_then(Value::as_array)
                .map(|rs| {
                    rs.iter()
                        .map(|r| {
                            r.get("amount")
                                .and_then(|a| a.get("value"))
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0)
                        })
                        .sum()
                })
                .unwrap_or(0.0);
            out.push((start_s as u64 * 1000, end_s as u64 * 1000, total));
        }
        out.sort_by_key(|d| d.0);
        out
    }

    let cost_days = day_totals(costs);
    let today_total = cost_days
        .last()
        .map(|(s, e, t)| {
            let _ = s;
            if *e >= end_ms {
                (*t).max(0.0)
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);
    // 窗口内累计（前端按 30 天拉的区间，start_ms 起）
    // 负零要 clamp：`format!("${:.2}", -0.0)` 会打出「$-0.00」（浮点 -0.0 无法避免，
    // 上游金额是整数所以默认就是 0，但防御性 clamp 一行搞定）。
    let window_total: f64 = cost_days
        .iter()
        .filter(|(s, _, _)| *s >= start_ms)
        .map(|(_, _, t)| *t)
        .sum::<f64>()
        .max(0.0);

    // token / 请求数来自 usage/completions（可选）
    let mut tokens: i64 = 0;
    let mut requests: i64 = 0;
    if let Some(u) = usage {
        if let Some(arr) = u.get("data").and_then(Value::as_array) {
            for b in arr {
                let Some(results) = b.get("results").and_then(Value::as_array) else { continue };
                for r in results {
                    let input = r.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let cached = r.get("input_cached_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let output = r.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let audio_in = r.get("input_audio_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let audio_out = r.get("output_audio_tokens").and_then(Value::as_i64).unwrap_or(0);
                    tokens += input + cached + output + audio_in + audio_out;
                    requests += r.get("num_model_requests").and_then(Value::as_i64).unwrap_or(0);
                }
            }
        }
    }

    let mut rows = vec![
        json!({"label": "今日消费", "value": format!("${:.2}", today_total)}),
        json!({"label": "近30天累计", "value": format!("${:.2}", window_total)}),
    ];
    if tokens > 0 {
        rows.push(json!({"label": "近30天 Tokens", "value": tokens.to_string()}));
        rows.push(json!({"label": "近30天请求数", "value": requests.to_string()}));
    }

    // 管理员接口没有「剩余比例」语义：给一个占位 window（percent=100），
    // UI 只把它当进度条画。真正信息量在 rows。
    let windows = json!([{
        "label": "近30天",
        "percent": if window_total > 0.0 { 100.0 } else { 0.0 },
    }]);

    ok_result(
        "openai",
        format!("30天 ${:.2}", window_total),
        format!("今日 ${:.2}", today_total),
        windows,
        json!(rows),
    )
}
