use std::collections::{BTreeMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Instant;
use super::stream::send_event;

static DISPATCH_TIME_FMT: LazyLock<Vec<time::format_description::BorrowedFormatItem<'static>>> = LazyLock::new(|| time::format_description::parse_borrowed::<1>("[hour]:[minute]:[second]").unwrap());

use axum::{
    body::Body,
    extract::OriginalUri,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use llmux_core::adapters::{self, ProviderRequest};
use llmux_core::aggregate::get_account_by_id;
use llmux_core::dispatcher::{self, get_accounts_by_ids, get_active_accounts};
use super::compat::{Attempts, Rejection};
use llmux_core::protocol::Protocol;
use llmux_core::proxy::openai_anthropic::{
    anthropic_to_openai_response, openai_to_anthropic_request,
    AnthropicSseConverter,
};
use llmux_core::proxy::anthropic_openai::{cache_usage_from_openai, openai_to_anthropic_response, anthropic_to_openai_request_with};
use llmux_core::proxy::responses::{
    anthropic_to_responses, anthropic_resp_to_responses_resp, chat_reply_with_contract, ChatToolContract,
    chat_to_responses, responses_to_anthropic, responses_to_chat, responses_req_to_anthropic_req,
    responses_req_to_chat_req,
};
use llmux_core::proxy::{anthropic_openai::{parse_sse_chunks, sse_data_payload}};

use crate::app::{AppState, TuiEvent};
use crate::middleware::{self, AuthContext};

use super::helpers::{UsageAttribution, spawn_log_usage, spawn_log_usage_ip, send_tui_request};

mod attempt;
mod first_frame;
mod aggregate;
mod ordinary;
mod conversion;
mod diagnostics;
mod translated_stream;
mod passthrough;
#[cfg(test)]
mod tests;

pub(crate) use aggregate::dispatch_aggregate_with_conversion;
pub(crate) use ordinary::dispatch_with_conversion;
pub(super) use conversion::passthrough_usage;
use conversion::*;
use diagnostics::responses_body_shape;
use translated_stream::*;
use passthrough::*;
pub(crate) use super::stream::{AggregateStreamTracker, StreamOutcome, report_stream_outcome};
use super::executor::{build_target_request, refresh_for_dispatch};

fn sse_response(rx: mpsc::Receiver<Result<Bytes, axum::Error>>) -> Response {
    Response::builder().status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("connection", "keep-alive")
        .body(Body::from_stream(ReceiverStream::new(rx))).unwrap()
}

/// Transparent byte-stream wrapper for upstream streaming converters.
///
/// The adaptive first-frame gate may have already read a few raw chunks while
/// looking for the first valid SSE frame. Those chunks are replayed first and
/// the underlying `reqwest::Response` stream follows unchanged, so converters
/// and stream capture never lose bytes.
pub(crate) struct UpstreamByteStream {
    prefix: VecDeque<Bytes>,
    rest: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
}

impl UpstreamByteStream {
    pub(crate) fn from_response(response: reqwest::Response) -> Self {
        Self {
            prefix: VecDeque::new(),
            rest: Box::pin(response.bytes_stream()),
        }
    }

    pub(crate) fn from_parts(
        prefix: Vec<Bytes>,
        rest: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            rest,
        }
    }

    pub(crate) fn bytes_stream(self) -> Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>> {
        let replay = stream::iter(self.prefix.into_iter().map(Ok));
        let input = replay.chain(self.rest);
        Box::pin(input.scan(Some(EventBudget::default()), |budget, chunk| {
            let result = budget.as_mut().map(|budget| {
                let bytes = chunk.map_err(std::io::Error::other)?;
                budget.check(&bytes)?;
                Ok(bytes)
            });
            if matches!(result, Some(Err(_))) { *budget = None; }
            std::future::ready(result)
        }))
    }
}

/// Count bytes between blank lines, including replayed bytes. Never retain the payload here.
#[derive(Default)]
struct EventBudget {
    size: usize,
    after_lf: bool,
    after_lf_cr: bool,
}

impl EventBudget {
    fn check(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        const MAX_EVENT: usize = 4 * 1024 * 1024;
        for &byte in chunk {
            self.size += 1;
            if self.size > MAX_EVENT {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "SSE event exceeds 4 MiB"));
            }
            if byte == b'\n' && (self.after_lf || self.after_lf_cr) {
                *self = Self::default();
            } else {
                self.after_lf_cr = self.after_lf && byte == b'\r';
                self.after_lf = byte == b'\n';
            }
        }
        Ok(())
    }
}

impl From<reqwest::Response> for UpstreamByteStream {
    fn from(response: reqwest::Response) -> Self {
        Self::from_response(response)
    }
}

enum GatedExecError {
    Timeout,
    Error(anyhow::Error),
    Refresh,
}

fn definitely_not_connected(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_connect() && !e.is_timeout())
}

fn note_protocol_attempt(ingress: Protocol, target: Protocol, model: &str, started: Instant) {
    super::helpers::set_protocol_path(format!("{ingress:?} → {target:?}"));
    super::helpers::USAGE_ATTRIBUTION.try_with(|cell| {
        cell.borrow_mut().protocol_attempt = Some((target, model.to_owned(), started));
    }).ok();
    tracing::debug!(?ingress, ?target, "selected upstream protocol");
}

pub async fn chat_completions(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    ingress(Protocol::Chat, state, auth, uri, headers, body).await
}

pub async fn responses(
    Extension(state): Extension<AppState>,
    Extension(auth): Extension<AuthContext>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    ingress(Protocol::Responses, state, auth, uri, headers, body).await
}

async fn ingress(protocol: Protocol, state: AppState, auth: AuthContext, uri: axum::http::Uri,
    headers: HeaderMap, mut body: Value) -> Response {
    let requested_model = body.get("model").and_then(Value::as_str).map(str::to_string);
    if let Some(error) = super::eligibility::deny(&state.pool, &auth, requested_model.as_deref().unwrap_or_default(), false).await {
        return error;
    }
    super::helpers::with_usage_attribution(
        state.usage_writer.clone(), false,
        requested_model.as_deref(),
        None,
        async move {
            if protocol == Protocol::Chat { llmux_core::proxy::sanitize_chat_messages(&mut body); }
            let raw = body["model"].as_str().unwrap_or_default();
            if let Ok(Some(agg)) = state.resolve_aggregate_cached(raw).await {
                return dispatch_aggregate_with_conversion(protocol, state, auth, uri, headers, body, None, agg).await;
            }
            if protocol == Protocol::Responses && dispatcher::sanitize_model_name(raw).is_empty() {
                return middleware::send_error("Missing required field: model", "invalid_request_error", StatusCode::BAD_REQUEST, false);
            }
            let res = match state.resolve_model_cached(raw).await {
                Ok(res) => res,
                Err(e) => return middleware::send_error(&format!("Model resolution failed: {e}"), "server_error", StatusCode::INTERNAL_SERVER_ERROR, false),
            };
            if res.account_ids.is_empty() {
                if let Some(agg) = aggregate_for_alias_target(&state, raw).await {
                    return dispatch_aggregate_with_conversion(protocol, state, auth, uri, headers, body, None, agg).await;
                }
            }
            dispatch_with_conversion(protocol, state, auth, uri, headers, body, res).await
        },
    ).await
}

/// 普通别名把 target 指到一条聚合别名上（重定向写法：不绑账户、不指 provider）
/// → 这次请求按**聚合**路径走。
///
/// 判据只能自己再走一遍别名链（[`llmux_core::dispatcher::redirect_target`]）：
/// 重定向走到底时 `resolve_model` 会回退到按前缀兜底并**无条件填一个 provider_id**，
/// 从 `ModelResolution` 上看「别名重定向到聚合 G」和「裸模型名 G」完全一样。
/// 真的绑了账户/provider 的别名不会被判成重定向，所以「用户绑的账户优先」这条不变。
/// 聚合别名本身的优先级仍由调用方先查的那次 `resolve_aggregate_cached` 决定。
pub(crate) async fn aggregate_for_alias_target(
    state: &AppState,
    model_name: &str,
) -> Option<llmux_core::aggregate::AggregateResolution> {
    let target = match llmux_core::dispatcher::redirect_target(&state.pool, model_name).await {
        Ok(Some(t)) => t,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("解析别名 {model_name} 的重定向链失败（按普通别名继续）：{e}");
            return None;
        }
    };
    match state.resolve_aggregate_cached(&target).await {
        Ok(Some(agg)) => Some(agg),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                "别名 {model_name} 指向聚合别名 {target}，但解析失败（按普通别名继续）：{e}"
            );
            None
        }
    }
}

#[cfg(test)]
mod stream_bounds_contract {
    use super::*;

    #[tokio::test]
    async fn replay_and_live_data_share_one_event_limit() {
        let prefix = vec![Bytes::from(vec![b'a'; 4 * 1024 * 1024])];
        let rest = stream::iter([Ok(Bytes::from_static(b"b")), Ok(Bytes::from_static(b"\n\n"))]);
        let mut input = UpstreamByteStream::from_parts(prefix, Box::pin(rest)).bytes_stream();
        assert!(input.next().await.unwrap().is_ok());
        assert!(input.next().await.unwrap().is_err());
        assert!(input.next().await.is_none());
    }

    #[tokio::test]
    async fn split_blank_lines_reset_the_event_limit() {
        let mut prefix = Vec::new();
        for end in ["\n", "\r\n", "\n"] {
            prefix.push(Bytes::from(vec![b'a'; 2 * 1024 * 1024]));
            prefix.push(Bytes::from_static(b"\r\n"));
            prefix.push(Bytes::from_static(end.as_bytes()));
        }
        let mut input = UpstreamByteStream::from_parts(prefix.clone(), Box::pin(stream::empty())).bytes_stream();
        for part in prefix { assert_eq!(input.next().await.unwrap().unwrap(), part); }
    }
}
