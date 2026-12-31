//! 统一的上游能力探测（拨测 / 聚合探活 / 别名保存校验都用这一份）。
//!
//! 设计要点：
//! * **并行探测** chat / messages / responses 三个端点，各自独立发一次请求。
//!   不像早期那样「先试一个、失败再试下一个」—— 那样只能得到「第一个能用的」，
//!   而 UI 要展示「这个模型支持的全部协议」。并发发起，总耗时 = 最慢的那个。
//! * **每个协议独立判定**：一次 2xx 即认为该协议可用。互不影响。
//! * 结果**全部写回** `model_test_results`（协议集合与成败同表），供 UI 角标、
//!   health 的「最近一次状态」与下次探测参考。
//! * **优先级 chat > messages > responses**：仅用于「首选/回显」的排序，不用于
//!   剪枝 —— 三个都探，不做短路，否则角标就不完整了。
//! * 缓存**不参与路由**：线上走哪个协议由别名配置决定，探测与配置不一致时只
//!   返回提示，绝不静默改路由。
//!
//! 探测请求的构造只有这一处，任何新增的“测试/拨测”入口都应调用本模块，
//! 不要再自己拼 URL/header —— 历史上每多一处手拼就多一次选错端点的事故。

use serde_json::json;
use std::collections::BTreeMap;

use crate::adapters::{build_passthrough_with_beta, Account, ProviderRequest};
use crate::protocol::{endpoint_for, target_protocol, DownstreamMode, Protocol};

/// 探测请求的输出上限。**必须 ≥ 16**：Console Go 的 `/v1/responses` 对
/// `max_output_tokens < 16` 直接 400 `invalid_request_error`，会让 Responses
/// 探测假失败。只是个上限、不是预留额度，模型答完 "OK" 就停。
pub const PROBE_MAX_TOKENS: i64 = 50;

/// 探测用的提示词。要极短 —— 每次探测会并发发出三个请求。
const PROBE_PROMPT: &str = "Say exactly: OK";

/// 探测优先级：多协议都可用时按此排序取首选。**唯一事实来源**，
/// 别处不要再写一份顺序（历史上来回改过几轮）。
pub const PROTOCOL_PRIORITY: [Protocol; 3] =
    [Protocol::Chat, Protocol::Messages, Protocol::Responses];

/// 单个协议的一次探测结果。
#[derive(Debug, Clone)]
pub struct ProtocolProbe {
    pub protocol: Protocol,
    pub ok: bool,
    pub status: u16,
    /// 失败时的错误摘要（成功为空）。
    pub error: String,
    /// 原始响应体，供拨测接口回显（成功时是模型应答）。
    pub body: String,
    pub latency_ms: i64,
}

impl ProtocolProbe {
    /// 本次探测真实消耗的 (input_tokens, output_tokens)。
    ///
    /// 上游没给 usage 或体解析不出来时返回 (0, 0) —— 调用方据此落账，
    /// 宁可不记也不能瞎猜。失败探测一律 (0, 0)：错误体里没有 usage。
    pub fn usage(&self) -> (i64, i64) {
        if !self.ok || self.body.is_empty() {
            return (0, 0);
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&self.body) else {
            return (0, 0);
        };
        usage_from_body(&v)
    }
}

/// 从四家上游的响应体里取 (input, output) token。
///
/// 三个字段形状各写一处就够，别处不要再写：
/// * OpenAI Chat —— `usage.prompt_tokens` / `usage.completion_tokens`
/// * Anthropic Messages / OpenAI Responses —— `usage.input_tokens` / `usage.output_tokens`
/// * Gemini `generateContent` —— `usageMetadata.promptTokenCount` / `candidatesTokenCount`
///   （native 探活的体形状，见 `native_probe`）
///
/// 前两者都要容忍对方字段名：真实上游（Console Go 等）同一路径两种命名都出现过。
fn usage_from_body(v: &serde_json::Value) -> (i64, i64) {
    let g = |path: &str| -> Option<i64> { v.pointer(path).and_then(|x| x.as_i64()) };

    // Gemini：先判 key，避免把不存在的 usageMetadata 误当 0。
    if v.get("usageMetadata").is_some() {
        return (
            g("/usageMetadata/promptTokenCount").unwrap_or(0),
            g("/usageMetadata/candidatesTokenCount").unwrap_or(0),
        );
    }
    let input = g("/usage/prompt_tokens")
        .or_else(|| g("/usage/input_tokens"))
        .unwrap_or(0);
    let output = g("/usage/completion_tokens")
        .or_else(|| g("/usage/output_tokens"))
        .unwrap_or(0);
    (input, output)
}

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    /// 该 provider 用自己的端点形式（anthropic 的 /v1/messages、gemini 的
    /// `?key=`），不属于 chat/messages/responses 三选一，`protocols` 只会有
    /// 一项且 `protocol` 字段无意义。
    pub native: bool,
    /// 三个协议各自的结果（native 时只有一项）。
    pub protocols: Vec<ProtocolProbe>,
    /// 可用的协议，按 `PROTOCOL_PRIORITY` 排序。
    pub supported: Vec<Protocol>,
    /// 探测结果与别名配置的协议不一致时为 Some(配置的那个)。仅为提示。
    pub mismatched_config: Option<Protocol>,
}

impl ProbeOutcome {
    pub fn success(&self) -> bool {
        // native 探活（anthropic/gemini 原生端点）不经过三协议列表，
        // `protocols` 才是它的结果来源；看 `supported` 会把成功判成失败。
        if self.native {
            self.protocols.iter().any(|p| p.ok)
        } else {
            !self.supported.is_empty()
        }
    }

    /// 首选协议（chat > messages > responses）。
    pub fn preferred(&self) -> Option<Protocol> {
        self.supported.first().copied()
    }

    /// 实际采用的那条路径，用于日志。
    pub fn via_label(&self) -> String {
        if self.native {
            return "provider-native".to_string();
        }
        match self.supported.as_slice() {
            [] => "none".to_string(),
            [only] => only.as_str().to_string(),
            many => many
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join("+"),
        }
    }

    pub fn latency_ms(&self) -> i64 {
        self.protocols.iter().map(|p| p.latency_ms).max().unwrap_or(0)
    }

    pub fn status(&self) -> u16 {
        self.protocols.first().map(|p| p.status).unwrap_or(0)
    }

    /// 首个失败原因（全挂时给上层当错误信息）。
    pub fn error_summary(&self) -> String {
        self.protocols
            .iter()
            .find(|p| !p.ok)
            .map(|p| p.error.clone())
            .unwrap_or_default()
    }

    /// 本轮探测**全部成功协议**真实消耗的 (input_tokens, output_tokens) 之和。
    ///
    /// 一次 run_probe 会并发探 chat/messages/responses 三个端点，所以这是三次
    /// 真实生成的合计 —— 拨测落账要用这个数，不是单个协议的数。失败协议不计入
    /// （没拿到 usage）。native provider 只有一个协议，自然就是它自己。
    pub fn total_usage(&self) -> (i64, i64) {
        self.protocols
            .iter()
            .filter(|p| p.ok)
            .fold((0, 0), |acc, p| {
                let (i, o) = p.usage();
                (acc.0 + i, acc.1 + o)
            })
    }
}

/// 该账户对某协议是否配了端点（探测只打配了的，避免无谓请求）。
fn probeable(account: &Account, p: Protocol) -> bool {
    // codex 原生账户只有 Responses 一种形状 —— 遗留的 chat 端点曾让 chat 成为候选，
    // 那一发正是打到已退役 sidecar 的请求（2026-10-13）。
    //
    // zen 是普通账户同形：读 base_url，哪种能通 per-model，由探测决定。
    // spec §2：go 账户是 custom，天然走不到 zen 分支。
    if crate::adapters::is_codex_native(account) {
        return p == Protocol::Responses;
    }
    endpoint_for(account, p).is_some()
}

/// 按协议构造一次探测请求。
pub fn build_probe_request(account: &Account, model: &str, protocol: Protocol) -> ProviderRequest {
    let chat_body = json!({
        "model": model,
        "messages": [{"role": "user", "content": PROBE_PROMPT}],
        "max_tokens": PROBE_MAX_TOKENS
    });
    // 每个协议要发**它自己形状**的请求体。探 /v1/messages 却发 OpenAI 体
    // 会被上游按形状拒掉（command: "Model X must be called via
    // /provider/v1/messages (Anthropic Messages shape)"），误报成模型不可用。
    let body = match protocol {
        Protocol::Responses => crate::proxy::responses::chat_to_responses(&chat_body, model),
        // Anthropic Messages 形状：top-level max_tokens + system 可选。
        Protocol::Messages => json!({
            "model": model,
            "max_tokens": PROBE_MAX_TOKENS,
            "messages": [{"role": "user", "content": PROBE_PROMPT}]
        }),
        Protocol::Chat => chat_body,
    };
    build_passthrough_with_beta(account, protocol, &body, None)
}

/// A 2xx body that still reports an upstream failure.
///
/// Codex/Responses backends signal capacity errors as HTTP 200 with
/// `{"status":"failed","error":{...}}`. A normal Responses body carries
/// `"error": null`, and Chat/Messages bodies carry no `error` field at all —
/// so a non-null `error` or `status:"failed"` is an unambiguous failure.
fn body_reports_failure(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    crate::proxy::upstream_failure(&v)
}

// Codex requires streaming even for probes. Only a complete terminal event
// establishes success; a truncated stream or an error event must stay red.
fn responses_stream_result(body: &str) -> Option<Result<serde_json::Value, String>> {
    let mut buffer = body.as_bytes().to_vec();
    let events = crate::proxy::anthropic_openai::parse_sse_chunks(&mut buffer, 0);
    let mut terminal = None;
    for event in events {
        let Some(data) = crate::proxy::anthropic_openai::sse_data_payload(&event) else { continue };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else { continue };
        let kind = value.get("type").and_then(|v| v.as_str()).or_else(|| {
            event.lines().find_map(|line| line.strip_prefix("event:").map(str::trim))
        });
        let response = value.get("response").unwrap_or(&value);
        if matches!(kind, Some("response.failed" | "response.error" | "error")) {
            return Some(Err(crate::proxy::upstream_failure(response)
                .or_else(|| crate::proxy::upstream_failure(&value))
                .unwrap_or_else(|| "upstream stream failed".into())));
        }
        if matches!(kind, Some("response.completed" | "response.done" | "response.incomplete")) {
            if let Some(error) = crate::proxy::upstream_failure(response) { return Some(Err(error)); }
            terminal = Some(response.clone());
        }
    }
    terminal.map(Ok)
}

async fn send_probe(
    client: &reqwest::Client,
    account: &Account,
    model: &str,
    protocol: Protocol,
) -> ProtocolProbe {
    let request = build_probe_request(account, model, protocol);
    let mut headers = request.headers.clone();
    // Console Go 的 x-opencode-session / UA：探测不走 execute_provider_request，
    // 必须在这里补，否则 400 MissingSessionID。
    crate::adapters::apply_upstream_identity_headers(&request.method, &request.url, &mut headers);
    let mut req = client.post(&request.url);
    for (key, value) in &headers {
        req = req.header(key.as_str(), value.as_str());
    }
    let start = std::time::Instant::now();
    let result = req.json(&request.body).send().await;
    match result {
        Ok(resp) => {
            let status = resp.status();
            // body 必须读出来才知道上游到底答了什么。**读失败不能当成功**：
            // 曾经这里 `unwrap_or_default()` 把「header 到了但 body 超时」吞成空体，
            // 于是 10s 超时的探测被记成 `ok=true`（日志里 1000+ 次 `10001ms | OK`）。
            let body = match resp.text().await {
                Ok(b) => b,
                Err(e) => {
                    // 采样点在读完之后 —— 之前在 `send()` 之后立刻采样，记的是
                    // 「到收到 header 为止」，超时请求的耗时会明显偏小。
                    let latency_ms = start.elapsed().as_millis() as i64;
                    return ProtocolProbe {
                        protocol,
                        ok: false,
                        status: status.as_u16(),
                        error: format!("Failed to read response body: {e}"),
                        body: String::new(),
                        latency_ms,
                    };
                }
            };
            let latency_ms = start.elapsed().as_millis() as i64;
            // 2xx 也可能是失败：codex 后端把容量/配额错误报成 HTTP 200 +
            // `{"status":"failed","error":{...}}`（2026-11-27 `gpt-6.2-astra`
            // 实测 ~40%）。只看 `status.is_success()` 会把它记成「协议可用」，
            // 拨测结论于是与真实流量相反。
            let stream = (protocol == Protocol::Responses).then(|| responses_stream_result(&body)).flatten();
            let body_failure = stream.as_ref().and_then(|r| r.as_ref().err().cloned())
                .or_else(|| body_reports_failure(&body));
            let parsed = stream.and_then(Result::ok)
                .or_else(|| serde_json::from_str::<serde_json::Value>(&body).ok());
            let ok = status.is_success() && body_failure.is_none()
                && parsed.as_ref().is_some_and(|v| crate::protocol::valid_success(protocol, v));
            if ok {
                crate::protocol::observe_probe(account, model, protocol, true, start);
            } else if parsed.as_ref().is_some_and(|v| crate::protocol::definite_protocol_rejection(status.as_u16(), v)) {
                crate::protocol::observe_probe(account, model, protocol, false, start);
            }
            let error = if ok {
                String::new()
            } else if let Some(msg) = body_failure {
                msg
            } else {
                serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/message")
                            .or_else(|| v.pointer("/error/error/message"))
                            .and_then(|m| m.as_str().map(String::from))
                    })
                    .unwrap_or_else(|| body.clone())
            };
            ProtocolProbe {
                protocol,
                ok,
                status: status.as_u16(),
                error,
                body,
                latency_ms,
            }
        }
        Err(e) => {
            let latency_ms = start.elapsed().as_millis() as i64;
            ProtocolProbe {
                protocol,
                ok: false,
                status: 0,
                error: format!("Request failed: {e}"),
                body: String::new(),
                latency_ms,
            }
        }
    }
}

/// 并行探测该 (账户, 模型) 支持的协议。
///
/// anthropic / gemini 走各自的原生端点，只探一项；其余上游并行探
/// chat / messages / responses。**不做早退** —— 三个都探完才知道全貌。
/// 该账户是否必须走原生端点探针。`gemini-pro` 只认 category，不能依赖
/// provider_id —— UI/旧数据可能把它存成 `custom`。
fn native_provider(account: &Account, provider_type: &str) -> Option<&'static str> {
    if crate::adapters::is_gemini_pro(account) {
        Some("gemini")
    } else if provider_type == "anthropic" {
        Some("anthropic")
    } else if provider_type == "gemini" {
        Some("gemini")
    } else {
        None
    }
}

pub async fn run_probe(
    client: &reqwest::Client,
    account: &Account,
    model: &str,
    provider_type: &str,
    _mode: DownstreamMode,
) -> ProbeOutcome {
    let mut candidates = crate::protocol::plan_protocols(None, account, model);
    for p in PROTOCOL_PRIORITY {
        if probeable(account, p) && !candidates.contains(&p) { candidates.push(p); }
    }
    run_probe_with_protocols(client, account, model, provider_type, &candidates).await
}

pub async fn run_probe_with_protocols(
    client: &reqwest::Client,
    account: &Account,
    model: &str,
    provider_type: &str,
    candidates: &[Protocol],
) -> ProbeOutcome {
    if crate::adapters::retired_model(account, model) {
        return ProbeOutcome { native: false, protocols: vec![], supported: vec![], mismatched_config: None };
    }
    if let Some(native_type) = native_provider(account, provider_type) {
        let native = native_probe(client, account, model, native_type).await;
        return ProbeOutcome {
            native: true,
            protocols: vec![native],
            supported: Vec::new(),
            mismatched_config: None,
        };
    }

    let probes = futures_util::future::join_all(
        candidates
            .iter().copied()
            .map(|p| send_probe(client, account, model, p)),
    )
    .await;

    // 按固定优先级排序，保证结果顺序稳定（与并发完成顺序无关）。
    let mut probes = probes;
    probes.sort_by_key(|p| {
        PROTOCOL_PRIORITY
            .iter()
            .position(|x| *x == p.protocol)
            .unwrap_or(usize::MAX)
    });
    let supported: Vec<Protocol> = probes.iter().filter(|p| p.ok).map(|p| p.protocol).collect();

    ProbeOutcome {
        native: false,
        mismatched_config: None,
        protocols: probes,
        supported,
    }
}

/// `mismatch` 只在有**确定性**证据时才能说「配置写错了」。
///
/// 判据落在**被配置的那个协议自己**的探测上：它没结论（连不上 / 超时 /
/// 429 / 5xx / 200-but-failed-body）时，别的协议失败不构成「配置写错了」
/// 的证据 —— 此时 `supported` 为空，裸 `mismatch` 会返回 `Some(configured)`，
/// 日志就变成「实际可用 [none] … 配置可能写错了」。生产上 codex
/// `gpt-6.2-astra` 返回 200 + `server_is_overloaded`（修好 body 判定后算失败）
/// 正是这种形状：配置没错，是上游容量不够。
fn mismatch_with_evidence(
    probes: &[ProtocolProbe],
    supported: &[Protocol],
    mode: DownstreamMode,
    account: &Account,
) -> Option<Protocol> {
    if mode != DownstreamMode::Default {
        let configured = target_protocol(Protocol::Chat, mode, account);
        let Some(configured_probe) = probes.iter().find(|p| p.protocol == configured) else {
            // 连配置的协议都没探到 → 零证据。
            return None;
        };
        if !configured_probe.ok && probe_status_is_inconclusive(configured_probe.status) {
            return None;
        }
    }
    mismatch(supported, mode, account)
}

/// 0 = 请求没发出去 / 没拿到响应；408 / 429 / 5xx = 上游暂时不可用。
/// 2xx 但 body 报失败（codex 的 `server_is_overloaded`）同样是上游容量，
/// 不是「协议或端点写错了」的证据。
fn probe_status_is_inconclusive(status: u16) -> bool {
    status == 0 || status == 408 || status == 429 || status >= 500 || (200..300).contains(&status)
}

/// anthropic / gemini 的原生端点探测（`ProbeOutcome.protocols` 里 `protocol`
/// 字段仅作占位，读 `native` 区分）。
async fn native_probe(
    client: &reqwest::Client,
    account: &Account,
    model: &str,
    provider_type: &str,
) -> ProtocolProbe {
    let (protocol, request) = if provider_type == "anthropic" {
        let base = endpoint_for(account, Protocol::Messages)
            .or(account.base_url.as_deref())
            .unwrap_or("https://api.anthropic.com/v1");
        let mut headers = BTreeMap::new();
        headers.insert("x-api-key".to_string(), account.api_key.clone());
        headers.insert("anthropic-version".to_string(), "2023-06-01".to_string());
        headers.insert("content-type".to_string(), "application/json".to_string());
        (
            Protocol::Messages,
            ProviderRequest {
                method: "POST".to_string(),
                url: join(base, "v1/messages"),
                headers,
                body: json!({
                    "model": model,
                    "max_tokens": PROBE_MAX_TOKENS,
                    "messages": [{"role": "user", "content": PROBE_PROMPT}]
                }),
                // 探活不是推理请求，不带 reasoning_effort。
                effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
            },
        )
    } else if crate::adapters::is_gemini_pro(account) {
        // Antigravity 也需要 `project` 才能 generateContent，而探针拿不到 DB。
        // 用 `:loadCodeAssist` 验证 OAuth token 与 Antigravity 通道可达：200 且
        // 带项目/tier 即视为账户可用；模型本身是否可用由真实流量决定。
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        headers.insert(
            "authorization".to_string(),
            format!("Bearer {}", account.api_key),
        );
        headers.insert(
            "user-agent".to_string(),
            crate::gemini_auth::ANTIGRAVITY_USER_AGENT.to_string(),
        );
        (
            Protocol::Chat,
            ProviderRequest {
                method: "POST".to_string(),
                url: format!(
                    "{}:loadCodeAssist",
                    crate::gemini_auth::ANTIGRAVITY_BASE
                ),
                headers,
                body: json!({
                    "metadata": { "ideType": "ANTIGRAVITY" }
                }),
                effort: Default::default(),
                max_tokens: Default::default(),
                first_byte_timeout_secs: None,
                upstream_model: None,
            },
        )
    } else {
        let base = account
            .base_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .unwrap_or("https://generativelanguage.googleapis.com/v1beta");
        let model_id = if model.starts_with("models/") {
            model.to_string()
        } else {
            format!("models/{model}")
        };
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        (
            Protocol::Chat,
            ProviderRequest {
                method: "POST".to_string(),
                url: format!(
                    "{}/{model_id}:generateContent?key={}",
                    base.trim_end_matches('/'),
                    account.api_key
                ),
                headers,
                body: json!({"contents": [{"parts": [{"text": PROBE_PROMPT}]}]}),
                // 探活不是推理请求，不带 reasoning_effort。
                effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
            },
        )
    };

    let mut headers = request.headers.clone();
    crate::adapters::apply_upstream_identity_headers(&request.method, &request.url, &mut headers);
    let mut req = client.post(&request.url);
    for (key, value) in &headers {
        req = req.header(key.as_str(), value.as_str());
    }
    let start = std::time::Instant::now();
    let result = req.json(&request.body).send().await;
    match result {
        Ok(resp) => {
            let status = resp.status();
            // 同 `send_probe`：读 body 失败必须判失败，不能吞成空体成功。
            let body = match resp.text().await {
                Ok(b) => b,
                Err(e) => {
                    let latency_ms = start.elapsed().as_millis() as i64;
                    return ProtocolProbe {
                        protocol,
                        ok: false,
                        status: status.as_u16(),
                        error: format!("Failed to read response body: {e}"),
                        body: String::new(),
                        latency_ms,
                    };
                }
            };
            let latency_ms = start.elapsed().as_millis() as i64;
            // 与 `send_probe` 同口径：HTTP 200 也可能是失败 body。
            let body_failure = body_reports_failure(&body);
            let ok = status.is_success() && body_failure.is_none();
            ProtocolProbe {
                protocol,
                ok,
                status: status.as_u16(),
                error: if ok {
                    String::new()
                } else {
                    body_failure.unwrap_or_else(|| body.clone())
                },
                body,
                latency_ms,
            }
        }
        Err(e) => {
            let latency_ms = start.elapsed().as_millis() as i64;
            ProtocolProbe {
                protocol,
                ok: false,
                status: 0,
                error: format!("Request failed: {e}"),
                body: String::new(),
                latency_ms,
            }
        }
    }
}

/// 探测出的可用协议里，别名**实际配置**的那个不通 → 提示配置可能写错。
///
/// 比的不是「优先级最高的可用协议」（`supported.first()`，恒为 Chat）：配了
/// Responses 的别名只要 chat 也通，`first()` 永远是 Chat，于是每次都误报。
/// 语义应是「我按配置去连，连不上」—— 配的协议不在 supported 里才算写错。
fn mismatch(supported: &[Protocol], mode: DownstreamMode, account: &Account) -> Option<Protocol> {
    if mode == DownstreamMode::Default {
        // Default 模式下路由本身就按账户端点推导，不存在“配错”。
        return None;
    }
    let configured = target_protocol(Protocol::Chat, mode, account);
    (!supported.contains(&configured)).then_some(configured)
}

// ---------------------------------------------------------------------------
// 协议缓存读写（合并了原 model_protocol_cache；不参与路由，供 UI 角标 +
// 「配置是否写错」提示 + health 合并展示）
// ---------------------------------------------------------------------------

/// 写入方。决定 health 的「最近一次状态」是否采信该行 —— 只有 `Manual`
/// （用户手动拨测）能覆盖真实流量；后台聚合探活/别名校验只更新角标，
/// 不抢用户看到的成败状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestSource {
    /// UI 拨测按钮 / 单模型拨测。
    Manual,
    /// 聚合别名后台探活（每 300s 一轮）。
    Aggregate,
    /// 保存别名时的自动校验。
    Verify,
}

impl TestSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Aggregate => "aggregate",
            Self::Verify => "verify",
        }
    }
}

/// 一条 (账户, 模型) 的探测记录（0019 表，0018 的协议缓存已并入 `supported`）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TestResult {
    pub account_id: i64,
    pub model: String,
    pub success: i64,
    pub latency_ms: i64,
    pub error_message: Option<String>,
    pub via: Option<String>,
    /// 逗号分隔的可用协议；native provider 为空。
    pub supported: String,
    pub checked_at: i64,
    pub source: String,
}

impl TestResult {
    /// 用户手工拨测 —— 唯一可以覆盖真实流量显示状态的来源。
    pub fn is_manual(&self) -> bool {
        self.source == TestSource::Manual.as_str()
    }

    /// 可用协议，已按 `PROTOCOL_PRIORITY` 排序。
    pub fn protocols(&self) -> Vec<Protocol> {
        parse_supported(Some(&self.supported))
    }
}

/// 批量读探测结果，供列表/角标/health 合并展示用。
pub async fn load_test_results(pool: &sqlx::SqlitePool) -> BTreeMap<(i64, String), TestResult> {
    let rows: Vec<TestResult> = sqlx::query_as(
        "SELECT account_id, model, success, latency_ms, error_message, via, supported, checked_at, source \
         FROM model_test_results",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|r| ((r.account_id, r.model.clone()), r))
        .collect()
}

fn parse_supported(raw: Option<&str>) -> Vec<Protocol> {
    sort_by_priority(raw.unwrap_or_default().split(',').filter_map(parse_protocol))
}

fn parse_protocol(s: &str) -> Option<Protocol> {
    match s {
        "chat" => Some(Protocol::Chat),
        "responses" => Some(Protocol::Responses),
        "messages" => Some(Protocol::Messages),
        _ => None,
    }
}

fn sort_by_priority(iter: impl Iterator<Item = Protocol>) -> Vec<Protocol> {
    let mut v: Vec<Protocol> = iter.collect();
    v.sort_by_key(|p| {
        PROTOCOL_PRIORITY
            .iter()
            .position(|x| x == p)
            .unwrap_or(usize::MAX)
    });
    v.dedup();
    v
}

// ---------------------------------------------------------------------------
// 连续失败暂停（方案 A）
//
// 上游把模型下架后常常仍留在 `/v1/models` 列表里（go5 一次就有 7 个），于是
// 自动探活每一轮都要为它们付一次必然失败的请求，UI 上永远挂着红点，真正的
// 故障被淹掉。这里做两件事：
//
// * **只拦自动拨测**：后台聚合探活 + 批量队列。显式调用（真实流量）与用户
//   单独点「拨测」不受影响 —— 用户明确要看结果时不该被冷却挡住。
// * **成功即退出暂停**：只要有一次成功（无论来源），计数和暂停一起清零。
//   所以模型恢复后不需要等冷却到期，手工拨一次就能救回来。
//
// 冷却按连败次数递增（阶梯见 `PROBE_COOLDOWN_STEPS_SECS`）：第 2 次失败 → 暂停 5 分钟；
// 第 3 次 → 15 分钟；第 4 次 → 30 分钟；第 5 次及以后 → 60 分钟封顶。
// 每次都是「从现在重新起算」，不是叠加旧到期。
// `consecutive_failures` 不断累积，UI 据此显示「已连续失败 N 次」。
//
// **两列冷却，两个门（0023 拆分的由来）**：
// 探活失败和真实配额 429 曾经共用一个 `suspended_until` 和一个计数器，于是
// 「上游下架某模型」会连带把生产流量冷却 30 分钟，还回 429 + Retry-After ——
// 账户配额明明充足。现在两侧各记各的：
//
// | 触发 | suspended_until / consecutive_failures | traffic_suspended_until / consecutive_quota_failures |
// |---|---|---|
// | 探活失败（含手动/校验/后台） | ✅ 涨；到阈值开冷却 | ❌ 完全不碰 |
// | 真实流量配额类 429 | ✅ 涨；到阈值开冷却（配额真没了，再探也白花钱） | ✅ 涨；到阈值开冷却 |
//
// 两侧都遵守 `SUSPEND_AFTER_FAILURES`。**冷却和计数器都必须分开**：只拆冷却
// 列而共用计数的话，「1 次探活失败 + 1 次配额 429」就凑够阈值，单次配额 429
// 照样开挡 —— 要修的 bug 从计数器后门回来了。
//
// 探活侧由 `is_suspended` 读（后台探活 + 批量队列），流量侧由
// `is_traffic_suspended` 读（v1 的真实请求路径）。任一成功都走
// `clear_suspension` 整条 DELETE，两侧一起解除。

/// 连续失败多少次后进入暂停。2 次：单次失败可能只是上游抖动，不值得停。
pub const SUSPEND_AFTER_FAILURES: i64 = 2;

/// 冷却基准（第一次进入暂停时的时长，30 分钟）。也是真实配额 429 的流量侧冷却。
pub const SUSPEND_SECS: i64 = 30 * 60;

/// 探活侧冷却阶梯：索引 = `连续失败次数 - SUSPEND_AFTER_FAILURES`，超出取最后一档。
///
/// 5 → 15 → 30 → 60 分钟。**越失败间隔越长**是这条的存在理由：一个已被判死的
/// 候选（下架模型 / 账户没配额 / 网络路径坏了）每 300s 被重探一次，既不改变结论
/// 又继续烧上游配额、还把日志和 UI 淹成红海。首次进入暂停只用 5 分钟 ——
/// 单次抖动最常见，探活侧要能在一轮内自己确认恢复；之后每多一次连败就把间隔翻倍。
///
/// 首档刻意小于 [`SUSPEND_SECS`]：那个 30 分钟是给「真实配额 429」用的
/// （错误正文里写着 resets at），探活侧不需要那么长。
pub const PROBE_COOLDOWN_STEPS_SECS: [i64; 4] = [300, 900, 1800, 3600];

/// 连败多少次后落到阶梯的最后一档（60 分钟封顶）。
pub const PROBE_COOLDOWN_MAX_AFTER: i64 =
    SUSPEND_AFTER_FAILURES + PROBE_COOLDOWN_STEPS_SECS.len() as i64 - 1;

/// 该 (账户, 模型) 当前的探活冷却该多长（秒）。`failures < 阈值` 时为 0（还没进暂停）。
pub fn probe_cooldown_secs(failures: i64) -> i64 {
    if failures < SUSPEND_AFTER_FAILURES {
        return 0;
    }
    let step = (failures - SUSPEND_AFTER_FAILURES) as usize;
    PROBE_COOLDOWN_STEPS_SECS[step.min(PROBE_COOLDOWN_STEPS_SECS.len() - 1)]
}

/// 一次成功（探活或真实流量）之后，多久内**不再为该候选发探活请求**。
///
/// 「只对失败/降级的探活」的正半句：已知活的候选不该每轮再付一次 ping。
/// 活跃候选由 [`TRAFFIC_FRESHNESS_MS`] 的真实流量覆盖，这条覆盖的是**不接流量的
/// 兜底候选** —— 它们没有流量，只靠上次探活成功的结论活着。
///
/// 取 4× 别名周期、夹在 [15 分钟, 2 小时]：太短省不下请求，太长会让一个
/// 悄悄坏掉的兜底候选在需要它之前一直没被复查。
pub const PROBE_TRUST_FACTOR: i64 = 4;
pub const PROBE_TRUST_MIN_SECS: i64 = 15 * 60;
pub const PROBE_TRUST_MAX_SECS: i64 = 2 * 3600;

pub fn probe_trust_secs(interval_secs: i64) -> i64 {
    (interval_secs.max(1) * PROBE_TRUST_FACTOR).clamp(PROBE_TRUST_MIN_SECS, PROBE_TRUST_MAX_SECS)
}

/// 一轮探活里第一次失败后**原地再试几次**才计死。
///
/// 判据是 HTTP 状态：0（连不上/超时）、408、429、5xx 是「这次没走通」，
/// 重试有意义；400/401/403/404/422 是「配置或凭据不对」，同一条请求再发一遍
/// 只会多花一次配额、结论一模一样。不重试也让 `consecutive_failures` 不被
/// 一次抖动推到暂停阈值。
pub const PROBE_RETRY_PER_ROUND: u32 = 1;

/// 重试前等多久。
pub const PROBE_RETRY_SECS: u64 = 2;

pub fn probe_retry_worthwhile(status: u16) -> bool {
    matches!(status, 0 | 408 | 429 | 500 | 502 | 503 | 504)
}

/// 「余额不足 / 账单被拒」这类需要人工充值的失败，挂起多久。
///
/// 远长于 [`SUSPEND_SECS`]，因为余额不会在 30 分钟后自己长回来 —— 短冷却
/// 会被一次次续期，而真实流量在续期间隙照打不误（实测重试间隔 p50 仅 4s）。
/// 24h 覆盖「当天充值」这个常见节奏；到期后由后台探活先探一次，不通就再续。
pub const PAYMENT_SUSPEND_SECS: i64 = 24 * 3600;

/// 这个失败类型该挂起多久（秒）。
///
/// `Probe` 走的是**流量侧无关**的入口，时长由连败次数决定（见
/// [`probe_cooldown_secs`]）；这里只回答「基准值」，给日志与调用点当默认。
pub fn suspend_secs_for(kind: FailureKind) -> i64 {
    match kind {
        FailureKind::PaymentRequired => PAYMENT_SUSPEND_SECS,
        FailureKind::Probe | FailureKind::Quota => SUSPEND_SECS,
    }
}

/// 这次失败该不该记在生产流量的账上。
///
/// 探活失败**永远不算** —— 探的是「流量到来之前上游还认不认这个模型」，
/// 它挂了不代表账户没配额，拿它去挡真实请求就是误伤（模块注释一直承诺
/// 「只拦自动拨测」，这次把承诺兑现）。真实配额 429 才算。
///
/// 核心库不认识 429 的错误体（那是 `server::v1::helpers::is_quota_exhausted`
/// 的活），所以这个意图只能由调用方在越过那道分类器之后显式传进来 ——
/// 显式传，不设 `Default`：写错方向的后果是挡住还能用的账户。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 探活 / 手动拨测 / 保存校验失败：只冷却自动拨测。
    Probe,
    /// 真实流量吃到配额类 429：探活和流量两侧都冷却。
    Quota,
    /// 真实流量吃到「余额不足 / 账单被拒」：两侧都冷却，时长远长于配额类。
    ///
    /// 与 `Quota` 分开，因为**恢复方式**不同：配额类当天会自愈（错误正文里
    /// 就写着 resets at），30 分钟够；余额类不会自己长回来 —— 实测 api123 的
    /// `gpt-5.6-luna` 在 14 天里吃了 **478** 次 HTTP 400 的「钱包余额不足」，
    /// 重试间隔 p50 只有 4s，30 分钟冷却被一次次续期而真实流量仍在打。
    /// 到期后由后台探活先探一次，不通就再续，所以挂久一点无妨。
    PaymentRequired,
}

/// 一条 (账户, 模型) 的暂停状态。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProbeSuspension {
    pub account_id: i64,
    pub model: String,
    pub consecutive_failures: i64,
    pub suspended_until: i64,
    /// 生产流量的冷却到期时间。与 `suspended_until` 分开：探活连败不该挡真实
    /// 请求（见模块注释）。0/过去 = 不挡流量。
    pub traffic_suspended_until: i64,
    /// 真实流量配额类 429 的连续次数。与 `consecutive_failures` 分开计数 ——
    /// 共用的话「1 次探活失败 + 1 次配额 429」就够阈值开挡。
    pub consecutive_quota_failures: i64,
    pub first_suspended_at: i64,
    pub last_error: Option<String>,
}

impl ProbeSuspension {
    /// 当前是否处于冷却期（`now_ms` 之前到期的都不算）。
    pub fn is_suspended(&self, now_ms: i64) -> bool {
        self.suspended_until > now_ms
    }

    /// 是否应当跳过该 (账户, 模型) 的**真实流量**。
    ///
    /// 只看 `traffic_suspended_until` —— 由 `note_failure(.., Quota)` 写，
    /// 探活失败从不写。给 UI 用；v1 路由读的是 `is_traffic_suspended`。
    pub fn is_traffic_suspended(&self, now_ms: i64) -> bool {
        self.traffic_suspended_until > now_ms
    }

    /// 距离冷却结束还有多少秒（未暂停为 0）。
    pub fn remaining_secs(&self, now_ms: i64) -> i64 {
        ((self.suspended_until - now_ms).max(0)) / 1000
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// 批量读暂停状态，供 health/角标与自动拨测剪枝用。
pub async fn load_suspensions(pool: &sqlx::SqlitePool) -> BTreeMap<(i64, String), ProbeSuspension> {
    let rows: Vec<ProbeSuspension> = sqlx::query_as(
        "SELECT account_id, model, consecutive_failures, suspended_until, \
         traffic_suspended_until, consecutive_quota_failures, first_suspended_at, last_error \
         FROM model_probe_suspensions",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|r| ((r.account_id, r.model.clone()), r))
        .collect()
}

/// 该 (账户, 模型) 当前是否被暂停**自动拨测**。
///
/// 注意与 `is_traffic_suspended` 的分工：探活侧只关心「要不要再花钱探它」，
/// 生产流量的取舍不在这里做（见模块注释里那张两列的表）。
pub async fn is_suspended(pool: &sqlx::SqlitePool, account_id: i64, model: &str) -> bool {
    let until: Option<i64> = sqlx::query_scalar(
        "SELECT suspended_until FROM model_probe_suspensions \
         WHERE account_id = ? AND model = ?",
    )
    .bind(account_id)
    .bind(model)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    until.unwrap_or(0) > now_ms()
}

/// 该 (账户, 模型) 当前是否该跳过**真实流量**。
///
/// 与 `is_suspended` 分开读 `traffic_suspended_until`：探活连败（上游下架了
/// 这个模型）不挡生产流量，只有真实配额 429 才挡。挡错了的后果是客户端拿到
/// 一个毫无道理的 429 + `Retry-After: 1800`，而账户配额其实满的。
///
/// **查询失败按「冷却中」处理**（与 `is_suspended` 相反）。这里 fail-closed 是
/// 有意的：查询出错意味着 0023 的列可能没建出来，此时若放行，配额冷却整个
/// 失效 —— 已耗尽配额的账户会被反复重打，而且日志上一个错都没有。反过来
/// 「误挡」最多让一个账户在故障期间少接点流量，代价小得多。
/// 探活侧不这么做：那里 fail-closed 意味着一场 DB 抖动就停掉全部后台探活。
pub async fn is_traffic_suspended(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
) -> bool {
    match sqlx::query_scalar::<_, i64>(
        "SELECT traffic_suspended_until FROM model_probe_suspensions \
         WHERE account_id = ? AND model = ?",
    )
    .bind(account_id)
    .bind(model)
    .fetch_optional(pool)
    .await
    {
        Ok(v) => v.unwrap_or(0) > now_ms(),
        Err(e) => {
            tracing::error!(
                "🔴 读 {} | 账户 {} 的流量冷却状态失败，按冷却处理：{e}。\
                 若 0023 迁移未生效，配额冷却将整个失效。",
                model,
                account_id
            );
            true
        }
    }
}

/// 记一次失败。返回值是**本次是否正好进入/延长了暂停**，仅供调用方决定是否打日志。
///
/// 两个计数器各涨各的（`consecutive_failures` / `consecutive_quota_failures`），
/// 各自到 `SUSPEND_AFTER_FAILURES` 才武装自己那一侧 —— 计数器共用的话
/// 「1 次探活失败 + 1 次配额 429」就能凑够阈值，单次配额 429 照样开挡。
///
/// 冷却时长由**连败次数**决定（[`probe_cooldown_secs`]：5 → 15 → 30 → 60 分钟），
/// 所以下面必须先拿到「自增之后」的计数才能算时长。用 `RETURNING` 拿，而不是
/// SELECT-改-写：自增本身仍必须在同一条 UPSERT 里原子完成（真实流量下同一
/// (账户,模型) 的并发 429 很常见，读-改-写会丢计数，冷却迟迟不开挡 —— 而这正是
/// 本函数要挡的东西），`RETURNING` 只是把自增后的值带回来，不引入第二次读竞态。
///
/// 冷却一律 `MAX(原值, 新值)`：只会延长，绝不截短。阶梯单调递增 + `now` 前进，
/// 所以 MAX 不改变「从现在重新起算」的观感，但让两个并发写者（后台探活与手动
/// 拨测队列会重叠）不能互相把对方更长的冷却改短。
pub async fn note_failure(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    error: Option<&str>,
    kind: FailureKind,
) -> bool {
    let now = now_ms();

    // 第一次失败（无历史行）计数从 1 起、不到阈值，冷却列全写 0；真的开挡发生在
    // 第二次的 CONFLICT 分支。流量侧两列在 Probe 分支的 DO UPDATE 里**完全不出现**
    // —— 探活失败既不能武装也不能覆盖真实配额冷却，这是 0023 拆列的全部意义。
    let counts: Option<(i64, i64)> = if matches!(kind, FailureKind::Probe) {
        sqlx::query_as(
            "INSERT INTO model_probe_suspensions \
             (account_id, model, consecutive_failures, suspended_until, traffic_suspended_until, consecutive_quota_failures, first_suspended_at, last_error) \
             VALUES (?, ?, 1, 0, 0, 0, 0, ?) \
             ON CONFLICT(account_id, model) DO UPDATE SET \
               consecutive_failures = consecutive_failures + 1, \
               last_error = excluded.last_error \
             RETURNING consecutive_failures, consecutive_quota_failures",
        )
        .bind(account_id)
        .bind(model)
        .bind(error)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    } else {
        sqlx::query_as(
            "INSERT INTO model_probe_suspensions \
             (account_id, model, consecutive_failures, suspended_until, traffic_suspended_until, consecutive_quota_failures, first_suspended_at, last_error) \
             VALUES (?, ?, 1, 0, 0, 1, 0, ?) \
             ON CONFLICT(account_id, model) DO UPDATE SET \
               consecutive_failures = consecutive_failures + 1, \
               consecutive_quota_failures = consecutive_quota_failures + 1, \
               last_error = excluded.last_error \
             RETURNING consecutive_failures, consecutive_quota_failures",
        )
        .bind(account_id)
        .bind(model)
        .bind(error)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    };

    let Some((probe_streak, quota_streak)) = counts else {
        return false;
    };

    // 到期时间：探活侧按阶梯，流量侧对配额类用基准 30 分钟、充值类用 24 小时。
    let probe_until = if probe_streak >= SUSPEND_AFTER_FAILURES {
        match kind {
            FailureKind::Probe | FailureKind::Quota => {
                Some(now + probe_cooldown_secs(probe_streak) * 1000)
            }
            FailureKind::PaymentRequired => Some(now + PAYMENT_SUSPEND_SECS * 1000),
        }
    } else {
        None
    };
    // 流量侧只看配额类计数：充值类与配额类共用这一列（两者都要挡真实流量，
    // 区别只在时长），取更长的那个。
    let traffic_secs = match kind {
        FailureKind::Quota => Some(SUSPEND_SECS),
        FailureKind::PaymentRequired => Some(PAYMENT_SUSPEND_SECS),
        FailureKind::Probe => None,
    };
    let traffic_until = traffic_secs
        .filter(|_| quota_streak >= SUSPEND_AFTER_FAILURES)
        .map(|s| now + s * 1000);

    if probe_until.is_some() || traffic_until.is_some() {
        // `first_suspended_at` 的判据读的是**更新前**的 `suspended_until`（同一条
        // UPDATE 里所有 SET 都看到旧值）：已过期或从没挂起过 → 首次时间重置为本次，
        // 否则保留最早的那次。这是「连续失败从第一次算起」的锚点，不能被后续的
        // 续期一路推后。
        let _ = sqlx::query(
            "UPDATE model_probe_suspensions SET \
               suspended_until = MAX(suspended_until, ?), \
               traffic_suspended_until = MAX(traffic_suspended_until, ?), \
               first_suspended_at = CASE \
                 WHEN (suspended_until <= ? OR first_suspended_at <= 0) THEN ? \
                 ELSE first_suspended_at END \
             WHERE account_id = ? AND model = ?",
        )
        .bind(probe_until.unwrap_or(0))
        .bind(traffic_until.unwrap_or(0))
        .bind(now)
        .bind(now)
        .bind(account_id)
        .bind(model)
        .execute(pool)
        .await;
    }

    // 返回值 = 「这一笔失败是否让某一侧开始挡」，调用方靠它决定要不要打暂停日志。
    // 配额类会同时动两侧（探活侧也停探），所以这里用「或」而不是只看探活侧。
    probe_streak >= SUSPEND_AFTER_FAILURES
        || (matches!(kind, FailureKind::Quota | FailureKind::PaymentRequired)
            && quota_streak >= SUSPEND_AFTER_FAILURES)
}

/// 该 (账户, 模型) 当前的连败次数与剩余冷却秒数，只为日志与 UI。
/// 没有记录返回 (0, 0)。
pub async fn failure_streak(pool: &sqlx::SqlitePool, account_id: i64, model: &str) -> (i64, i64) {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT consecutive_failures, suspended_until FROM model_probe_suspensions \
         WHERE account_id = ? AND model = ?",
    )
    .bind(account_id)
    .bind(model)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    match row {
        Some((failures, until)) => (failures, ((until - now_ms()).max(0)) / 1000),
        None => (0, 0),
    }
}

/// 记一次成功：清掉计数与暂停。
///
/// 显式调用（真实流量）也走这里 —— 模型恢复后第一次真实调用成功就该解除暂停，
/// 不必等冷却到期后由自动拨测来发现。
pub async fn clear_suspension(pool: &sqlx::SqlitePool, account_id: i64, model: &str) {
    let _ = sqlx::query(
        "DELETE FROM model_probe_suspensions WHERE account_id = ? AND model = ?",
    )
    .bind(account_id)
    .bind(model)
    .execute(pool)
    .await;
}

// ---------------------------------------------------------------------------
// 真实流量作为存活信号（被动优先）
//
// 后台聚合探活每 300s 跑一轮，对每个候选发真实生成请求 —— 每轮可达几十个。
// 但「这个 (账户, 模型) 最近好不好用」这个事实，真实流量已经完整回答了：
// 成功路径已在 `helpers::spawn_log_usage_ip` 里解除冷却，失败路径已在
// `AggregateRouter` 的 3-confirm 里驱动迁移。这里把最近一条真实流量读出来，
// 让后台探活在「刚被流量证实过」的候选上直接采信，不再白发请求。
//
// 探活保留的独有价值只剩一个：**流量到来之前先探一下**（预热/预切换）。
// 冷门候选与新加候选仍走主动探测。

/// 采信真实流量的新鲜度窗口。取 2× 默认探活间隔（300s）：刚被流量打成功的
/// 候选至少覆盖接下来一轮探活。
pub const TRAFFIC_FRESHNESS_MS: i64 = 10 * 60 * 1000;

/// 最近一条**真实流量**（`is_test = 0`）的结果。
#[derive(Debug, Clone)]
pub struct TrafficSignal {
    pub success: bool,
    pub latency_ms: i64,
    pub error: Option<String>,
    /// 毫秒时间戳。
    pub at_ms: i64,
}

impl TrafficSignal {
    /// 该信号是否可直接采信为「候选健康」—— 不必再发探测请求。
    ///
    /// 只有**成功**才直接采信。流量刚失败仍要发一次主动探测：真实流量失败
    /// 可能是瞬时 429 / 网络抖动，直接判死会让 3-confirm 误迁移。这与
    /// `helpers::is_quota_exhausted` 区分配额类/瞬时类 429 是同一个思路。
    pub fn usable_as_alive(&self) -> bool {
        self.success
    }
}

/// 该 (账户, 模型) 最近一次真实流量的结果；**在窗口内**才返回 Some。
///
/// 走 `idx_usage_logs_account_model (account_id, model, id)`（0014 迁移），
/// 逐候选单行查询，随探活轮次并发执行，开销可忽略。
/// `is_test = 1` 的拨测行一律排除 —— 那是探活自己写的，拿它当存活信号是自证。
pub async fn recent_traffic(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    within_ms: i64,
) -> Option<TrafficSignal> {
    let cutoff = now_ms() - within_ms;
    let row: Option<(i64, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT success, latency_ms, error_message, timestamp FROM usage_logs \
         WHERE account_id = ? AND model = ? AND is_test = 0 AND timestamp >= ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(account_id)
    .bind(model)
    .bind(cutoff)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    row.map(|(success, latency_ms, error, at_ms)| TrafficSignal {
        success: success != 0,
        latency_ms,
        error,
        at_ms,
    })
}

// ---------------------------------------------------------------------------

/// 最近一次**探活**（后台聚合或手动拨测）成功是否还在信任窗口内。
///
/// 与 [`recent_traffic`] 是互补的两条「不花请求也知道它还活着」证据：那条看
/// 真实流量，只能覆盖**接流量的活跃候选**；这条看拨测结论，覆盖**不接流量的
/// 兜底候选** —— 后者没有流量，只靠上一次探活成功的结论活着，没有这条就得每轮重探。
///
/// 判据与 UI 角标同源（都读 `model_test_results.checked_at`），所以「面板说它好」
/// 和「探活因此不打它」不会各说各话。只认 `success = 1`。
pub async fn recent_probe_success_within(
    pool: &sqlx::SqlitePool,
    account_id: i64,
    model: &str,
    window_ms: i64,
) -> bool {
    let cutoff = now_ms() - window_ms;
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM model_test_results \
         WHERE account_id = ? AND model = ? AND success = 1 AND checked_at >= ? LIMIT 1",
    )
    .bind(account_id)
    .bind(model)
    .bind(cutoff)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .is_some()
}

// ---------------------------------------------------------------------------

fn join(base: &str, suffix: &str) -> String {
    let base = base.trim_end_matches('/');
    if suffix == "v1/messages" && base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(alias: &str, base: &str, responses: Option<&str>, messages: Option<&str>) -> Account {
        Account {
            id: 1,
            alias: alias.into(),
            provider_id: "custom".into(),
            api_key: "k".into(),
            base_url: Some(base.into()),
            anthropic_base_url: messages.map(|s| s.to_string()),
            is_active: 1,
            weight: 1,
            openai_compatible: 0,
            chat_endpoint: Some(base.into()),
            responses_endpoint: responses.map(|s| s.to_string()),
            messages_endpoint: messages.map(|s| s.to_string()),
            default_protocol: Some("chat".into()),
            balance_provider: String::new(),
            balance_auth: String::new(),
            codex_auth_json: String::new(),
            category: "custom".to_string(),
        }
    }

    /// codex 账户：`category=codex` + 已导入凭据，但库里还留着退役 sidecar 的地址。
    fn codex_account(stale: &str) -> Account {
        Account {
            provider_id: "codex".into(),
            category: "codex".into(),
            codex_auth_json: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"tok"}}"#.into(),
            ..account("codex", stale, None, None)
        }
    }


    #[test]
    fn gemini_pro_probe_stays_native_when_provider_id_is_custom() {
        // 生产上账户可能被旧 UI 存成 provider_id=custom；若按 provider 类型分派，
        // 会拼出 daily-cloudcode-pa…/v1internal/chat/completions 并 404。
        let a = Account {
            provider_id: "custom".into(),
            category: "gemini-pro".into(),
            ..account("Gemini", "https://daily-cloudcode-pa.googleapis.com/v1internal", None, None)
        };
        assert_eq!(native_provider(&a, "custom"), Some("gemini"));
        assert_eq!(native_provider(&a, "openai"), Some("gemini"));
    }

    #[test]
    fn codex_probe_targets_the_fixed_backend_not_the_stale_sidecar_url() {
        // 回归（2026-10-13）：拨测打到了已退役的 `http://codex-api:18080/v1`。
        // 原生地址是代码固定的，账户里那几个端点字段对它没有意义。
        let a = codex_account("http://codex-api:18080/v1");
        let req = build_probe_request(&a, "gpt-6-luna", Protocol::Responses);
        assert_eq!(req.url, "https://chatgpt.com/backend-api/codex/responses");
        assert!(req.headers["authorization"].starts_with("Bearer "));
        assert_eq!(req.headers["originator"], "openai-api-server-via-codex");
    }

    #[test]
    fn codex_probe_without_credentials_still_uses_the_fixed_backend() {
        // 凭据为空**不**回退到遗留地址（旧判据是会回退的，那正是拨测打
        // codex-api 的另一条路径）。宁可带空 Bearer 去上游拿 401。
        let a = Account { codex_auth_json: String::new(), ..codex_account("http://codex-api:18080/v1") };
        let req = build_probe_request(&a, "gpt-6-luna", Protocol::Responses);
        assert_eq!(req.url, "https://chatgpt.com/backend-api/codex/responses");
    }

    #[test]
    fn codex_probe_skips_chat_even_with_a_legacy_chat_endpoint() {
        // 遗留 chat 端点会让 chat 成为探测候选 —— 那正是打到 sidecar 的那一发。
        let a = codex_account("http://codex-api:18080/v1");
        let candidates: Vec<Protocol> = PROTOCOL_PRIORITY
            .into_iter()
            .filter(|p| probeable(&a, *p))
            .collect();
        assert_eq!(candidates, vec![Protocol::Responses]);
    }

    fn probe(p: Protocol, ok: bool) -> ProtocolProbe {
        ProtocolProbe {
            protocol: p,
            ok,
            status: if ok { 200 } else { 500 },
            error: if ok { String::new() } else { "boom".into() },
            body: String::new(),
            latency_ms: 10,
        }
    }

    #[test]
    fn priority_is_chat_then_messages_then_responses() {
        // 用户明确的优先级；UI 角标与首选协议都依赖它
        assert_eq!(
            PROTOCOL_PRIORITY,
            [Protocol::Chat, Protocol::Messages, Protocol::Responses]
        );
    }

    #[test]
    fn supported_is_sorted_by_priority_not_probe_order() {
        // 返回顺序与并发完成顺序无关，永远按优先级
        let probes = vec![
            probe(Protocol::Responses, true),
            probe(Protocol::Chat, true),
            probe(Protocol::Messages, true),
        ];
        let mut sorted = probes.clone();
        sorted.sort_by_key(|p| {
            PROTOCOL_PRIORITY.iter().position(|x| *x == p.protocol).unwrap()
        });
        assert_eq!(
            sorted.iter().map(|p| p.protocol).collect::<Vec<_>>(),
            vec![Protocol::Chat, Protocol::Messages, Protocol::Responses]
        );
    }

    #[test]
    fn preferred_picks_chat_over_the_others() {
        let out = ProbeOutcome {
            native: false,
            protocols: vec![
                probe(Protocol::Chat, true),
                probe(Protocol::Messages, true),
                probe(Protocol::Responses, true),
            ],
            supported: sort_by_priority(
                [Protocol::Chat, Protocol::Messages, Protocol::Responses].into_iter(),
            ),
            mismatched_config: None,
        };
        assert_eq!(out.preferred(), Some(Protocol::Chat));
        assert_eq!(out.via_label(), "chat+messages+responses");
        assert!(out.success());
    }

    #[test]
    fn preferred_falls_through_priority_when_chat_is_dead() {
        // Console Go muse-spark：只有 responses 能用
        let out = ProbeOutcome {
            native: false,
            protocols: vec![probe(Protocol::Responses, true)],
            supported: vec![Protocol::Responses],
            mismatched_config: None,
        };
        assert_eq!(out.preferred(), Some(Protocol::Responses));
        assert_eq!(out.via_label(), "responses");
        // 一个都没有 = 失败
        let dead = ProbeOutcome {
            native: false,
            protocols: vec![probe(Protocol::Chat, false)],
            supported: vec![],
            mismatched_config: None,
        };
        assert!(!dead.success());
        assert_eq!(dead.preferred(), None);
        assert_eq!(dead.via_label(), "none");
        assert_eq!(dead.error_summary(), "boom");
    }

    #[test]
    fn native_success_is_read_from_protocols_not_the_supported_list() {
        // gemini-pro/anthropic 原生探活把结果放在 protocols、supported 恒为空。
        // 旧判据只看 supported → 探活实际 200 也会记成失败（生产 2026-11-30）。
        let ok = ProbeOutcome {
            native: true,
            protocols: vec![probe(Protocol::Chat, true)],
            supported: vec![],
            mismatched_config: None,
        };
        assert!(ok.success());
        assert_eq!(ok.via_label(), "provider-native");

        let dead = ProbeOutcome {
            native: true,
            protocols: vec![probe(Protocol::Chat, false)],
            supported: vec![],
            mismatched_config: None,
        };
        assert!(!dead.success());
        assert_eq!(dead.error_summary(), "boom");
    }

    #[test]
    fn all_configured_protocols_are_probed_including_responses() {
        // 关键回归：不能因为 chat 可用就跳过 responses —— 角标要展示全部
        let a = account(
            "go5",
            "https://opencode.ai/zen/go/v1",
            Some("https://opencode.ai/zen/go/v1"),
            Some("https://opencode.ai/zen/go/v1"),
        );
        let candidates: Vec<Protocol> = PROTOCOL_PRIORITY
            .into_iter()
            .filter(|p| probeable(&a, *p))
            .collect();
        assert_eq!(
            candidates,
            vec![Protocol::Chat, Protocol::Messages, Protocol::Responses]
        );
    }

    #[test]
    fn probe_skips_protocols_without_a_configured_endpoint() {
        // 没配 messages 端点就不该打它（endpoint_for(Messages) 不回退 base_url）
        let a = account("go5", "https://opencode.ai/zen/go/v1", Some("https://opencode.ai/zen/go/v1"), None);
        let candidates: Vec<Protocol> = PROTOCOL_PRIORITY
            .into_iter()
            .filter(|p| probeable(&a, *p))
            .collect();
        assert_eq!(candidates, vec![Protocol::Chat, Protocol::Responses]);
    }

    #[test]
    fn responses_probe_uses_input_and_adequate_max_tokens() {
        let a = account("go5", "https://opencode.ai/zen/go/v1", Some("https://opencode.ai/zen/go/v1"), None);
        let req = build_probe_request(&a, "muse-spark-1.3-contributor", Protocol::Responses);
        assert!(req.url.ends_with("/responses"), "got {}", req.url);
        assert!(req.body.get("input").is_some(), "responses 要用 input 形状");
        assert_eq!(req.body["max_output_tokens"].as_i64(), Some(PROBE_MAX_TOKENS));
        assert!(PROBE_MAX_TOKENS >= 16, "Console Go responses 要求 >= 16");
    }

    #[test]
    fn probe_and_dispatch_share_failure_details() {
        let body = r#"{"error":{"code":"busy","error":{"message":"try later"}}}"#;
        let parsed = serde_json::from_str(body).unwrap();
        assert_eq!(body_reports_failure(body).as_deref(), Some("busy: try later"));
        assert_eq!(body_reports_failure(body), crate::proxy::responses::responses_failure(&parsed));
        assert!(body_reports_failure(r#"{"error":null,"choices":[{"message":{"error":"text"}}]}"#).is_none());
    }

    #[test]
    fn messages_probe_uses_x_api_key_and_messages_path() {
        let a = account("go5", "https://opencode.ai/zen/go/v1", None, Some("https://opencode.ai/zen/go/v1"));
        let req = build_probe_request(&a, "kimi-k3", Protocol::Messages);
        assert!(req.url.ends_with("/messages"), "got {}", req.url);
        assert!(req.headers.contains_key("x-api-key"), "messages 要 x-api-key 而非 Bearer");
        assert!(!req.headers.contains_key("authorization"));
        assert!(req.body.get("messages").is_some());
    }

    #[test]
    fn messages_probe_uses_anthropic_body_shape() {
        // 回归：探 /v1/messages 却发 OpenAI 体，上游会按形状拒掉
        // （command: "Model X must be called via /provider/v1/messages
        // (Anthropic Messages shape)"），9 个 claude-* 模型因此被误报不可用。
        let a = account("command", "https://api.commandcode.ai/provider/v1", None, Some("https://api.commandcode.ai/provider/v1"));
        let req = build_probe_request(&a, "claude-sonnet-5", Protocol::Messages);
        assert_eq!(req.body["max_tokens"].as_i64(), Some(PROBE_MAX_TOKENS));
        assert_eq!(req.body["messages"][0]["role"].as_str(), Some("user"));
        // 形状与 Chat 探测同形，但要确认没落进 responses 分支
        assert!(req.body.get("input").is_none(), "messages 不该用 responses 的 input 形状");
    }

    #[test]
    fn chat_probe_keeps_openai_body_shape() {
        // 对照：Chat 仍是 OpenAI 形状（上面那条不能改坏这条）
        let a = account("command", "https://api.commandcode.ai/provider/v1", None, None);
        let req = build_probe_request(&a, "poolside/laguna-s-2.1-free", Protocol::Chat);
        assert_eq!(req.body["max_tokens"].as_i64(), Some(PROBE_MAX_TOKENS));
        assert_eq!(req.body["messages"][0]["role"].as_str(), Some("user"));
    }

    #[test]
    fn probe_reports_config_mismatch_without_changing_it() {
        // 别名配 chat，但 chat 探不通、messages 通 → 提示配置，不替用户改
        let a = account("copilot", "http://gw/v1", Some("http://gw/v1"), Some("http://gw/v1"));
        // supported = [messages]（chat 挂了），配的是 chat → 报 chat 配错
        assert_eq!(mismatch(&[Protocol::Messages], DownstreamMode::Chat, &a), Some(Protocol::Chat));
        // supported 含 chat → 配的 chat 通了，不报
        assert_eq!(mismatch(&[Protocol::Chat, Protocol::Messages], DownstreamMode::Chat, &a), None);
        assert_eq!(mismatch(&[Protocol::Messages], DownstreamMode::Default, &a), None);
    }

    #[test]
    fn responses_config_with_responses_probe_is_not_a_mismatch() {
        // 回归 1：聚合探测写死 Chat 模式 → 配了 responses 的别名被误报。
        // 回归 2：supported 按优先级排序（chat 在前），所以 first() 恒是 chat；
        // 配 responses 而 chat 也通时曾每轮误报。语义应是「配的协议探不通」。
        let a = account("api123", "http://gw/v1", Some("http://gw/v1"), Some("http://gw/v1"));
        let supported = [Protocol::Chat, Protocol::Responses];
        assert_eq!(mismatch(&supported, DownstreamMode::Responses, &a), None);
        // 配 responses 但只有 chat 通 → 这才是真的配错
        assert_eq!(mismatch(&[Protocol::Chat], DownstreamMode::Responses, &a), Some(Protocol::Responses));
    }

    fn failed_probe(protocol: Protocol, status: u16) -> ProtocolProbe {
        ProtocolProbe {
            protocol,
            ok: false,
            status,
            error: String::new(),
            body: String::new(),
            latency_ms: 0,
        }
    }

    /// 上游容量不足（5xx）或连不上，不能说明「配置写错了」。
    /// 生产：codex `gpt-6.2-astra` 返回 200 + `server_is_overloaded`（现判失败），
    /// 若三条探测全挂，旧逻辑会报「实际可用 [none] … 配置可能写错了」。
    #[test]
    fn all_transient_failures_do_not_claim_a_config_mismatch() {
        let a = account("codex", "http://gw/v1", Some("http://gw/v1"), Some("http://gw/v1"));
        let probes = [
            failed_probe(Protocol::Chat, 502),
            failed_probe(Protocol::Messages, 0),
            // codex：HTTP 200 + `status:"failed"`（send_probe 判 ok=false）
            failed_probe(Protocol::Responses, 200),
        ];
        assert_eq!(
            mismatch_with_evidence(&probes, &[], DownstreamMode::Responses, &a),
            None
        );
        assert_eq!(mismatch_with_evidence(&[], &[], DownstreamMode::Responses, &a), None);
        // 配置的协议（Responses）自己没结论：别的协议 404 也不构成证据
        let probes = [
            failed_probe(Protocol::Chat, 404),
            failed_probe(Protocol::Responses, 200),
        ];
        assert_eq!(
            mismatch_with_evidence(&probes, &[], DownstreamMode::Responses, &a),
            None
        );
        // 配置的协议给出确定性失败（404）→ 这才是「配置写错了」
        let probes = [
            failed_probe(Protocol::Chat, 502),
            failed_probe(Protocol::Responses, 404),
        ];
        assert_eq!(
            mismatch_with_evidence(&probes, &[], DownstreamMode::Responses, &a),
            Some(Protocol::Responses)
        );
    }

    #[test]
    fn sort_dedups_and_orders() {
        let v = sort_by_priority(
            [Protocol::Responses, Protocol::Chat, Protocol::Chat, Protocol::Messages].into_iter(),
        );
        assert_eq!(v, vec![Protocol::Chat, Protocol::Messages, Protocol::Responses]);
    }

    #[test]
    fn only_console_go_posts_get_identity_headers() {
        // 回归：探测也必须带 Console Go 的身份头（否则 400 MissingSessionID）
        let mut headers = BTreeMap::from([("authorization".to_string(), "Bearer k".to_string())]);
        crate::adapters::apply_upstream_identity_headers(
            "POST",
            "https://opencode.ai/zen/go/v1/chat/completions",
            &mut headers,
        );
        assert!(headers["x-opencode-session"].starts_with("llmux-"));
    }

    #[test]
    fn join_does_not_double_v1_for_messages() {
        assert_eq!(
            join("https://api.deepseek.com/anthropic/v1", "v1/messages"),
            "https://api.deepseek.com/anthropic/v1/messages"
        );
        assert_eq!(
            join("https://api.anthropic.com/v1", "v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    // 回归：上游吐了 header 就 200，但 body 迟迟不来 → reqwest 超时。
    // 曾经 `resp.text().await.unwrap_or_default()` 把超时吞成空体，于是
    // `ok` 仍按 header 判成 true，日志里出现上千次「10001ms | OK」——
    // 那些模型其实一个 token 都没答出来。必须判失败。

    /// 起一个「立刻回 200 header，然后 body 永远不发」的服务器。
    async fn spawn_stalling_upstream() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            // 先把请求头读完（否则客户端还在等 response），再只回 header。
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\n\r\n")
                .await;
            let _ = socket.flush().await;
            // body 一个字节都不给，让客户端侧超时。
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        format!("http://{addr}")
    }

    /// 起一个「正常 200 + 完整 body」的服务器（反向对照）。
    async fn spawn_ok_upstream() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let body = br#"{"choices":[{"message":{"content":"OK"}}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn body_timeout_is_not_counted_as_a_working_protocol() {
        let base = spawn_stalling_upstream().await;
        let a = account("stall", &base, None, None);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(400))
            .build()
            .unwrap();

        let p = send_probe(&client, &a, "muse", Protocol::Chat).await;

        assert!(!p.ok, "读 body 超时必须判失败，不能因为 header 是 200 就算可用");
        assert!(
            p.error.contains("Failed to read response body"),
            "错误信息要指明是读 body 失败，实际：{}",
            p.error
        );
    }

    #[tokio::test]
    async fn native_body_timeout_is_not_counted_as_a_working_protocol() {
        // native_probe 是另一份 send 逻辑，同样有这个 bug，一起回归。
        let base = spawn_stalling_upstream().await;
        let mut a = account("stall", &base, None, None);
        a.provider_id = "anthropic".into();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(400))
            .build()
            .unwrap();

        let p = native_probe(&client, &a, "muse", "anthropic").await;

        assert!(!p.ok, "native 探测读 body 超时同样必须判失败");
        assert!(p.error.contains("Failed to read response body"), "实际：{}", p.error);
    }

    #[tokio::test]
    async fn a_real_2xx_response_still_counts_as_ok() {
        // 反向对照：正常 200 + 完整 body 不能被上面那条修复误伤。
        let base = spawn_ok_upstream().await;
        let a = account("good", &base, None, None);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();

        let p = send_probe(&client, &a, "muse", Protocol::Chat).await;

        assert!(p.ok, "正常 2xx 必须仍然判为可用，实际：{}", p.error);
    }

    #[test]
    fn responses_stream_requires_a_successful_terminal_event() {
        let completed = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
        let value = responses_stream_result(completed).unwrap().unwrap();
        assert!(crate::protocol::valid_success(Protocol::Responses, &value));
        let failed = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"quota exceeded\"}}}\n\n";
        assert_eq!(responses_stream_result(failed).unwrap().unwrap_err(), "quota exceeded");
        assert!(responses_stream_result("event: response.created\ndata: {\"type\":\"response.created\"}\n\n").is_none());
        assert!(responses_stream_result(completed.trim_end()).is_none());
        let both = format!("{completed}{failed}");
        assert!(responses_stream_result(&both).unwrap().is_err());
    }

    #[tokio::test]
    async fn responses_probe_accepts_completed_event_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let _ = socket.read(&mut buf).await;
            let body = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let base = format!("http://{addr}");
        let a = account("sse", &base, Some(&format!("{base}/v1/responses")), None);
        let p = send_probe(&reqwest::Client::new(), &a, "model", Protocol::Responses).await;
        assert!(p.ok, "completed SSE probe should succeed: {}", p.error);
    }

    // -----------------------------------------------------------------------
    // 真实流量存活信号
    // -----------------------------------------------------------------------

    async fn traffic_pool() -> sqlx::SqlitePool {
        let pool = crate::db::connect_sqlite("sqlite::memory:").await.unwrap();
        crate::db::init_db(&pool).await.unwrap();
        pool
    }

    /// 插一条 usage_logs。`at` 是距今毫秒数（负 = 过去）。
    async fn insert_log(
        pool: &sqlx::SqlitePool,
        account_id: i64,
        model: &str,
        success: i64,
        is_test: i64,
        age_ms: i64,
    ) {
        let ts = now_ms() - age_ms;
        sqlx::query(
            "INSERT INTO usage_logs (timestamp, account_id, provider_id, model, latency_ms, success, is_test) \
             VALUES (?, ?, 'p', ?, 120, ?, ?)",
        )
        .bind(ts)
        .bind(account_id)
        .bind(model)
        .bind(success)
        .bind(is_test)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn recent_traffic_ignores_probe_rows() {
        // 只有拨测记录时必须返回 None —— 拿探活自己写的行当存活信号是自证。
        let pool = traffic_pool().await;
        insert_log(&pool, 1, "m1", 1, 1, 0).await;

        assert!(
            recent_traffic(&pool, 1, "m1", TRAFFIC_FRESHNESS_MS)
                .await
                .is_none(),
            "is_test=1 的行不能算真实流量"
        );
    }

    #[tokio::test]
    async fn recent_traffic_returns_fresh_success_and_respects_window() {
        let pool = traffic_pool().await;
        insert_log(&pool, 1, "m1", 1, 0, 1_000).await; // 1 秒前，成功
        insert_log(&pool, 1, "stale", 1, 0, 60_000 * 60_000).await; // 远在窗口外

        let fresh = recent_traffic(&pool, 1, "m1", TRAFFIC_FRESHNESS_MS)
            .await
            .expect("窗口内的成功流量应返回 Some");
        assert!(fresh.success);
        assert!(fresh.usable_as_alive());
        assert_eq!(fresh.latency_ms, 120);
        assert!(fresh.at_ms <= now_ms());

        assert!(
            recent_traffic(&pool, 1, "stale", TRAFFIC_FRESHNESS_MS)
                .await
                .is_none(),
            "窗口外的流量不能当新鲜信号"
        );
        assert!(
            recent_traffic(&pool, 1, "never-touched", TRAFFIC_FRESHNESS_MS)
                .await
                .is_none(),
            "从无流量的组合应返回 None，交给主动探测"
        );
    }

    #[tokio::test]
    async fn recent_traffic_takes_the_newest_row() {
        let pool = traffic_pool().await;
        insert_log(&pool, 1, "m1", 1, 0, 5_000).await; // 早，先成功
        insert_log(&pool, 1, "m1", 0, 0, 1_000).await; // 晚，后失败

        let latest = recent_traffic(&pool, 1, "m1", TRAFFIC_FRESHNESS_MS)
            .await
            .unwrap();
        assert!(!latest.success, "应取最新一条，而不是任一条");
        assert!(
            !latest.usable_as_alive(),
            "流量刚失败不能直接采信为存活 —— 还要补一次主动探测区分抖动与真死"
        );
    }

    #[tokio::test]
    async fn traffic_window_covers_a_default_probe_round() {
        // 回归：窗口至少要够覆盖一整轮探活间隔，否则「刚被打成功」的候选
        // 下一轮仍会被白发一次请求，降耗就白做了。
        assert!(TRAFFIC_FRESHNESS_MS >= 300_000);
    }

    // -----------------------------------------------------------------------
    // 探测用量解析
    // -----------------------------------------------------------------------

    fn probe_with_body(p: Protocol, ok: bool, body: &str) -> ProtocolProbe {
        ProtocolProbe {
            protocol: p,
            ok,
            status: if ok { 200 } else { 500 },
            error: String::new(),
            body: body.to_string(),
            latency_ms: 10,
        }
    }

    #[test]
    fn usage_parses_all_four_upstream_body_shapes() {
        // OpenAI Chat
        assert_eq!(
            probe_with_body(Protocol::Chat, true, r#"{"usage":{"prompt_tokens":5,"completion_tokens":2}}"#).usage(),
            (5, 2)
        );
        // Anthropic Messages
        assert_eq!(
            probe_with_body(Protocol::Messages, true, r#"{"usage":{"input_tokens":7,"output_tokens":3}}"#).usage(),
            (7, 3)
        );
        // OpenAI Responses
        assert_eq!(
            probe_with_body(Protocol::Responses, true, r#"{"usage":{"input_tokens":6,"output_tokens":1}}"#).usage(),
            (6, 1)
        );
        // Gemini generateContent（native 探活的体形状，没有 usage 键）
        assert_eq!(
            probe_with_body(Protocol::Chat, true, r#"{"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":4}}"#).usage(),
            (9, 4)
        );
    }

    #[test]
    fn usage_is_zero_when_absent_or_unparseable_or_failed() {
        // 上游没给 usage
        assert_eq!(probe_with_body(Protocol::Chat, true, r#"{"choices":[]}"#).usage(), (0, 0));
        // 体不是 JSON（回显时可能拿到截断的原文）
        assert_eq!(probe_with_body(Protocol::Chat, true, "OK").usage(), (0, 0));
        // 失败探测：错误体里没有 usage，不该被算成花费
        assert_eq!(
            probe_with_body(Protocol::Chat, false, r#"{"error":{"message":"boom"}}"#).usage(),
            (0, 0)
        );
    }

    #[test]
    fn total_usage_sums_every_successful_protocol() {
        // 一次 run_probe 并发探三个端点 = 三次真实生成，落账要的是合计数。
        let out = ProbeOutcome {
            native: false,
            protocols: vec![
                probe_with_body(Protocol::Chat, true, r#"{"usage":{"prompt_tokens":5,"completion_tokens":2}}"#),
                probe_with_body(Protocol::Messages, true, r#"{"usage":{"input_tokens":5,"output_tokens":3}}"#),
                probe_with_body(Protocol::Responses, false, r#"{"error":{"message":"nope"}}"#),
            ],
            supported: vec![Protocol::Chat, Protocol::Messages],
            mismatched_config: None,
        };
        assert_eq!(out.total_usage(), (10, 5), "失败协议不计入");
    }

    #[test]
    fn total_usage_of_native_provider_is_just_that_one_call() {
        let out = ProbeOutcome {
            native: true,
            protocols: vec![probe_with_body(
                Protocol::Messages,
                true,
                r#"{"usage":{"input_tokens":5,"output_tokens":2}}"#,
            )],
            supported: Vec::new(),
            mismatched_config: None,
        };
        assert_eq!(out.total_usage(), (5, 2));
    }

    // ---- 探活排期策略（只对失败/降级的探活 + 越失败间隔越长） ----

    /// 阶梯必须单调递增且有上限：这是「越失败间隔越长」的全部实现，
    /// 也是它不会退化成「无限延长、再也不探」的保证。
    #[test]
    fn probe_cooldown_grows_with_consecutive_failures_and_caps() {
        assert_eq!(probe_cooldown_secs(0), 0, "没进暂停就没有冷却");
        assert_eq!(probe_cooldown_secs(1), 0, "单次失败不停（上游抖动很常见）");
        assert_eq!(probe_cooldown_secs(2), 300);
        assert_eq!(probe_cooldown_secs(3), 900);
        assert_eq!(probe_cooldown_secs(4), 1800);
        assert_eq!(probe_cooldown_secs(5), 3600);
        // 封顶：第 6、100 次都停在 60 分钟，不能再长（否则死候选永不复查）。
        assert_eq!(probe_cooldown_secs(6), 3600);
        assert_eq!(probe_cooldown_secs(100), 3600);
        assert_eq!(PROBE_COOLDOWN_MAX_AFTER, 5);
    }

    /// 冷却必须**严格递增**（阶梯内部），否则「越长」只是口号。
    #[test]
    fn probe_cooldown_is_strictly_increasing_before_the_cap() {
        let mut prev = 0;
        for n in SUSPEND_AFTER_FAILURES..=PROBE_COOLDOWN_MAX_AFTER {
            let cur = probe_cooldown_secs(n);
            assert!(cur > prev, "第 {n} 次失败的冷却 {cur}s 必须比上一次 {prev}s 长");
            prev = cur;
        }
        assert_eq!(prev, 3600, "最后一档就是上限");
    }

    /// 信任窗口随别名周期放大，但夹在 [15 分钟, 2 小时]：
    /// 太短省不下请求，太长会让悄悄坏掉的兜底候选一直没被复查。
    #[test]
    fn trust_window_scales_with_interval_but_is_clamped() {
        assert_eq!(probe_trust_secs(60), 15 * 60, "4×60=240s 抬到 15 分钟地板");
        assert_eq!(probe_trust_secs(300), 4 * 300, "默认周期落在 4×");
        assert_eq!(probe_trust_secs(3600), 2 * 3600, "封顶 2 小时");
        assert_eq!(probe_trust_secs(0), 15 * 60, "非法周期也要给个可用值");
    }

    /// 重试判据：网络类才重试；配置/凭据类重试是同一条请求再发一遍，白花钱。
    #[test]
    fn only_transient_probe_failures_are_worth_a_retry() {
        assert!(probe_retry_worthwhile(0), "连不上/超时");
        assert!(probe_retry_worthwhile(408));
        assert!(probe_retry_worthwhile(429), "配额窗口内的 429 可能立刻过去");
        assert!(probe_retry_worthwhile(502));
        assert!(!probe_retry_worthwhile(400), "形状/参数错：再发一遍结论相同");
        assert!(!probe_retry_worthwhile(401), "凭据问题：该走刷新，不该重探");
        assert!(!probe_retry_worthwhile(403));
        assert!(!probe_retry_worthwhile(404), "模型已下架：重试只是多烧一次");
        assert!(!probe_retry_worthwhile(422));
    }

    /// 冷却时长真的由连败次数决定（不是常数、也不是叠加）。
    #[tokio::test]
    async fn cooldown_ladder_is_what_gets_written_to_the_db() {
        let pool = crate::db::connect_sqlite("sqlite::memory:").await.unwrap();
        crate::db::init_db(&pool).await.unwrap();

        for expected in [0i64, 300, 900, 1800, 3600] {
            note_failure(&pool, 7, "m", Some("boom"), FailureKind::Probe).await;
            let (streak, remaining) = failure_streak(&pool, 7, "m").await;
            if expected == 0 {
                assert_eq!(streak, 1, "首次失败只计数，不进暂停");
                assert_eq!(remaining, 0, "未到阈值不该有冷却");
                continue;
            }
            // 允许 5 秒抖动：写入用的 now 与这里读到的 now 之间隔了一次往返。
            assert!(
                (remaining - expected).abs() <= 5,
                "连败 {} 次应有 {} 秒冷却，实测 {}",
                streak,
                expected,
                remaining
            );
        }
        let (streak, _) = failure_streak(&pool, 7, "m").await;
        assert_eq!(streak, 5);
    }

    /// 成功一次必须把连败与冷却一起清零 —— 否则「恢复后仍被长期冷却」会
    /// 让兜底候选在需要它的时候恰好躺在冷却里。
    #[tokio::test]
    async fn a_success_clears_the_streak_so_the_next_failure_starts_short_again() {
        let pool = crate::db::connect_sqlite("sqlite::memory:").await.unwrap();
        crate::db::init_db(&pool).await.unwrap();
        for _ in 0..4 {
            note_failure(&pool, 7, "m", Some("boom"), FailureKind::Probe).await;
        }
        let (_, remaining) = failure_streak(&pool, 7, "m").await;
        assert!(remaining > 1700, "第 4 次连败应在 30 分钟档");

        clear_suspension(&pool, 7, "m").await;
        let (streak, remaining) = failure_streak(&pool, 7, "m").await;
        assert_eq!((streak, remaining), (0, 0), "成功后连败与冷却都要归零");

        note_failure(&pool, 7, "m", Some("boom"), FailureKind::Probe).await;
        note_failure(&pool, 7, "m", Some("boom"), FailureKind::Probe).await;
        let (_, remaining) = failure_streak(&pool, 7, "m").await;
        assert!(remaining <= 305, "归零后重新进入暂停要回到最短那一档");
    }

    /// 探活连败只冷却探活侧，绝不冷却生产流量（0023 拆列的意义）。
    #[tokio::test]
    async fn escalating_probe_cooldown_never_blocks_real_traffic() {
        let pool = crate::db::connect_sqlite("sqlite::memory:").await.unwrap();
        crate::db::init_db(&pool).await.unwrap();
        for n in 0..6 {
            note_failure(&pool, 7, "m", Some("boom"), FailureKind::Probe).await;
            if n + 1 >= SUSPEND_AFTER_FAILURES {
                assert!(is_suspended(&pool, 7, "m").await, "第 {} 次连败后探活侧应停", n + 1);
            } else {
                assert!(!is_suspended(&pool, 7, "m").await, "单次失败不停");
            }
            assert!(
                !is_traffic_suspended(&pool, 7, "m").await,
                "探活连败不得挡真实请求（账户配额可能完好）"
            );
        }
    }

    /// 配额类 429 两侧都挡，且流量侧固定 30 分钟基准（不受探活阶梯影响）：
    /// 客户端拿到的 Retry-After 不该因为「这个模型之前被探活探挂过」而变长。
    #[tokio::test]
    async fn quota_failures_cooldown_both_sides_with_the_flat_traffic_window() {
        let pool = crate::db::connect_sqlite("sqlite::memory:").await.unwrap();
        crate::db::init_db(&pool).await.unwrap();
        for _ in 0..3 {
            note_failure(&pool, 7, "m", Some("429 quota"), FailureKind::Quota).await;
        }
        assert!(is_suspended(&pool, 7, "m").await);
        assert!(is_traffic_suspended(&pool, 7, "m").await);
        let row: (i64, i64) = sqlx::query_as(
            "SELECT consecutive_failures, (traffic_suspended_until - suspended_until) / 1000 \
             FROM model_probe_suspensions WHERE account_id = 7",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 3);
        // 探活侧第 3 档 900s，流量侧 1800s —— 这一档已经能区分两边。
        assert!(row.1 >= 895 && row.1 <= 905, "流量侧应比探活侧长一档，实测差 {} 秒", row.1);
        note_failure(&pool, 7, "m", Some("429 quota"), FailureKind::Quota).await;
        let (probe_left, traffic_left): (i64, i64) = sqlx::query_as(
            "SELECT (suspended_until - ?) / 1000, (traffic_suspended_until - ?) / 1000 FROM model_probe_suspensions WHERE account_id = 7",
        )
        .bind(now_ms())
        .bind(now_ms())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(probe_left >= 1795 && probe_left <= 1805, "探活侧走阶梯 1800s，实测 {probe_left}");
        assert!(
            traffic_left >= 1795 && traffic_left <= 1805,
            "流量侧恒 30 分钟基准、不被阶梯拉长，实测 {traffic_left}"
        );
    }
}

