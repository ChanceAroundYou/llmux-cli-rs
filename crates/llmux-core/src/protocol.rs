use crate::adapters::Account;



#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Chat,
    Responses,
    Messages,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "responses" => Self::Responses,
            "messages" => Self::Messages,
            _ => Self::Chat,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownstreamMode {
    Default,
    Chat,
    Responses,
    Messages,
}

impl DownstreamMode {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "chat" => Self::Chat,
            "responses" => Self::Responses,
            "messages" => Self::Messages,
            "auto" | "default" | "" => Self::Default,
            _ => Self::Default,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }
}

/// The subset of `Account` needed to answer protocol-support questions.
///
/// Smart routing evaluates candidates before decrypting/loading full accounts,
/// so keeping this profile separate avoids loading API keys on the decision path.
#[derive(Debug, Clone, Copy)]
pub struct AccountProtocolProfile<'a> {
    pub category: &'a str,
    pub base_url: Option<&'a str>,
    pub anthropic_base_url: Option<&'a str>,
    pub chat_endpoint: Option<&'a str>,
    pub responses_endpoint: Option<&'a str>,
    pub messages_endpoint: Option<&'a str>,
    pub default_protocol: Option<&'a str>,
}

impl<'a> From<&'a Account> for AccountProtocolProfile<'a> {
    fn from(a: &'a Account) -> Self {
        Self {
            category: a.category.as_str(),
            base_url: a.base_url.as_deref(),
            anthropic_base_url: a.anthropic_base_url.as_deref(),
            chat_endpoint: a.chat_endpoint.as_deref(),
            responses_endpoint: a.responses_endpoint.as_deref(),
            messages_endpoint: a.messages_endpoint.as_deref(),
            default_protocol: a.default_protocol.as_deref(),
        }
    }
}

pub fn supports(a: &Account, p: Protocol) -> bool {
    supports_profile(&AccountProtocolProfile::from(a), p)
}

pub fn supports_profile(profile: &AccountProtocolProfile<'_>, p: Protocol) -> bool {
    endpoint_for_profile(profile, p).is_some()
}

pub fn endpoint_for(a: &Account, p: Protocol) -> Option<&str> {
    endpoint_for_profile(&AccountProtocolProfile::from(a), p)
}

pub fn endpoint_for_profile<'a>(
    profile: &AccountProtocolProfile<'a>,
    p: Protocol,
) -> Option<&'a str> {
    // 固定地址账户只有 codex：它的后端只认 Responses，地址代码里固定 ——
    // 配错只会指向不存在的容器（codex-api 那次）。zen 是普通账户同形，
    // 地址账户自配（base_url），spec §2 不许钉常量。
    //
    // codex 对 Messages 返回 None 与改动前一致：调用方据此走 OpenAI 转换分支，
    // 而不是把它当 Anthropic 端点去 POST `/v1/messages`
    // （见 `v1/anthropic.rs` 的 `anthropic_base` / `openai_base` 选择）。
    // codex 的后端只认 Responses（`…/backend-api/codex` 拼不出 chat/messages）。
    if profile.category == "codex" && p != Protocol::Messages {
        return Some(crate::codex_compat::CODEX_BACKEND_BASE);
    }
    // `generateContent` 形状。这里只声明「Chat 可用」，实际 URL/body 由
    // `code_assist::build_request`（异步读取 project）构造 —— 不要让旧的
    // base_url 把请求拼到不存在的 `/chat/completions`。
    if profile.category == "gemini-pro" {
        return match p {
            Protocol::Chat => Some(crate::gemini_auth::ANTIGRAVITY_BASE),
            _ => None,
        };
    }
    // Since 0012 every write keeps base_url = chat_endpoint, so base_url is the
    // chat source of truth; chat_endpoint remains as legacy-compat fallback
    // (e.g. clients explicitly clearing base_url while keeping chat_endpoint).
    match p {
        Protocol::Chat => profile
            .base_url
            .filter(|s| !s.is_empty())
            .or_else(|| profile.chat_endpoint.filter(|s| !s.is_empty())),
        Protocol::Responses => profile
            .responses_endpoint
            .filter(|s| !s.is_empty())
            // A mirrored Chat URL is not evidence of a Responses endpoint.
            .or_else(|| profile.base_url.filter(|s| !s.is_empty() && profile.chat_endpoint.is_none_or(str::is_empty))),
        // Messages deliberately does NOT fall back to base_url: base_url is an
        // OpenAI-compatible endpoint, and treating it as an Anthropic one would
        // make chat-only accounts POST /v1/messages blindly. Note the route
        // itself usually *does* exist on these hosts (opencode.ai/zen/go/v1/messages
        // answers JSON, not 404) — whether a given model is served there is
        // per-model, so this is about not guessing, not about the route missing.
        Protocol::Messages => profile
            .messages_endpoint
            .filter(|s| !s.is_empty())
            .or_else(|| profile.anthropic_base_url.filter(|s| !s.is_empty())),
    }
}

pub fn target_protocol(
    ingress: Protocol,
    mode: DownstreamMode,
    account: &Account,
) -> Protocol {
    target_protocol_profile(ingress, mode, &AccountProtocolProfile::from(account))
}

pub fn target_protocol_profile(
    ingress: Protocol,
    mode: DownstreamMode,
    profile: &AccountProtocolProfile<'_>,
) -> Protocol {
    // codex 原生账户只有 Responses 一种形状：它的后端是 `…/backend-api/codex`，
    // 拼 `/chat/completions` 只会 404。所以别名把 upstream_api 配成 /chat 时
    // **不能照办** —— 否则配置一错，路由就静默拼出一个不存在的路径。
    // 放在最前面：任何 mode（含 forced）都不例外，配置对 codex 不再有影响。
    if profile.category == "gemini-pro" {
        return Protocol::Chat;
    }
    if profile.category == "codex" {
        return Protocol::Responses;
    }
    match mode {
        DownstreamMode::Default => {
            if supports_profile(profile, ingress) {
                ingress
            } else {
                default_protocol_for_profile(profile)
            }
        }
        DownstreamMode::Chat => Protocol::Chat,
        DownstreamMode::Responses => Protocol::Responses,
        DownstreamMode::Messages => Protocol::Messages,
    }
}

pub fn default_protocol_for(a: &Account) -> Protocol {
    default_protocol_for_profile(&AccountProtocolProfile::from(a))
}

pub fn default_protocol_for_profile(profile: &AccountProtocolProfile<'_>) -> Protocol {
    match profile.default_protocol.unwrap_or("chat") {
        "responses" => Protocol::Responses,
        "messages" => Protocol::Messages,
        _ => Protocol::Chat,
    }
}



mod evidence;
pub(crate) use evidence::observe_probe;
pub use evidence::{protocol_evidence, invalidate_account, observe_protocol, observed_protocols, plan_profile, plan_protocols, valid_success};

/// Only a complete error envelope without execution data can authorize replay.
pub fn rejection_only(data: &serde_json::Value) -> bool {
    let Some(obj) = data.as_object() else { return false };
    if obj.iter().any(|(key, value)| !value.is_null() && match key.as_str() {
        "error" => false,
        "type" | "id" | "object" | "request_id" => !value.is_string(),
        "status" => value != "failed",
        _ => true,
    }) { return false; }
    let error = &data["error"];
    error.is_string() || error.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| {
        value.is_null() || (matches!(key.as_str(), "message" | "code" | "type" | "param" | "request_id")
            && (value.is_string() || value.is_number()))
    }))
}

pub fn definite_protocol_rejection(status: u16, data: &serde_json::Value) -> bool {
    matches!(status, 400 | 422) && data["error"]["code"] == "ModelProtocolUnsupported" && rejection_only(data)
}
