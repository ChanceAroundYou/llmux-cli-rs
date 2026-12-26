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

fn ok_result(kind: &str, summary: String, detail: String, mut windows: Value, rows: Value) -> Value {
    if let Some(items) = windows.as_array_mut() {
        for item in items {
            let label = item["label"].as_str().unwrap_or("").to_string();
            let (group, phase) = label.split_once(" · ").map_or((None, label.as_str()), |(g, p)| (Some(g), p));
            let period = if phase == "5小时" { "five_hour" }
                else if phase.contains("周") { "weekly" }
                else if phase.contains("月") { "monthly" }
                else if phase.contains("日") || phase.contains("天") { "daily" }
                else if phase.contains("滚动") { "rolling" } else { "custom" };
            if item.get("period").is_none() { item["period"] = json!(period); }
            if item.get("group").is_none() { item["group"] = json!(group); }
            if item.get("remaining_percent").is_none() && !(kind == "openai" && phase == "近30天") {
                if let Some(p) = item["percent"].as_f64() {
                    item["remaining_percent"] = json!(if kind == "opencode" { 100.0 - p } else { p });
                }
            }
        }
    }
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
        assert_eq!(windows[0]["label"], "Gemini Models · 本周");
        assert_eq!(windows[0]["percent"], 73.3);
        assert!(windows[0]["resets_at"].as_u64().unwrap() > 0);
        assert_eq!(windows[1]["exceeded"], true);
        assert_eq!(windows[2]["label"], "Claude and GPT models · 本周");
        assert_eq!(windows[2]["percent"], 100.0);
        assert!(windows[2].get("resets_at").is_none());
        let rows = out["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["value"], "本周 73.3% · 5小时 0%");
    }

    #[test]
    fn antigravity_explicit_members_only() {
        use crate::smart_route::QuotaSignal;
        let data = super::parse_antigravity_quota(&serde_json::json!({"groups":[
            {"displayName":"Gemini Models","buckets":[{"remainingFraction":0}]},
            {"modelIds":["one","two"],"buckets":[{"remainingFraction":0}]},
            {"buckets":[{"modelId":"three","remainingFraction":0.0001}]}
        ]})).unwrap();
        for name in ["one", "two"] {
            assert_eq!(QuotaSignal::from_windows(&data,name,0), QuotaSignal::ModelExhausted);
        }
        assert_eq!(QuotaSignal::from_windows(&data,"three",0), QuotaSignal::Remaining);
        assert_eq!(QuotaSignal::from_windows(&data,"gemini-pro",0), QuotaSignal::Unknown);
    }

    #[test]
    fn antigravity_unknown_period_is_not_five_hours() {
        let bucket = serde_json::json!({"window":"15h", "displayName":"15小时"});
        assert_eq!(super::antigravity_window_label(&bucket), "15小时");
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

mod antigravity;
mod deepseek;
mod copilot;
mod openrouter;
mod api123;
mod newapi;
mod teamorouter;
mod bailian;
mod commandcode;
mod opencode;
mod chatgpt;
mod openai;

pub use api123::{api123_result};
pub use newapi::{newapi_base_url, newapi_wallet_result_with_unit, newapi_wallet_result, newapi_token_result};
pub use teamorouter::{teamorouter_result};
pub use bailian::{bailian_result};
pub use commandcode::{commandcode_result};
pub use opencode::{oc_parse_subscription, oc_parse_subscription_goat, oc_parse_billing_balance, oc_parse_billing_balance_loose, oc_scan_balance_any_text};
pub use chatgpt::{chatgpt_result};
pub use openai::{openai_result};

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


use newapi::fetch_newapi;
use copilot::{fetch_copilot};
use openai::fetch_openai;
use api123::{fetch_api123};
use opencode::{fetch_opencode_by_cookie, fetch_opencode_zen, fetch_opencode_go_api};
use chatgpt::{fetch_chatgpt};
use openrouter::{fetch_openrouter};
use commandcode::{fetch_commandcode};
use teamorouter::{fetch_teamorouter};
use bailian::fetch_bailian;
use deepseek::fetch_deepseek;
use antigravity::{fetch_antigravity};
use opencode::truncate_for_err;

#[cfg(test)]
use antigravity::{antigravity_window_label, parse_antigravity_quota};
