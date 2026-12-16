//! Dot 后端连接层：WebSocket JSON-RPC（移植 dots2api `connection.ts`）
//! + HTTP messaging 运行流（移植 `dots.ts` 的 `run()`）。
//!
//! 与 dots2api 的差别：这里没有任务队列 —— llmux 本就是同步请求模型，
//! 一次 Dot 运行在 `execute_provider_request` 里内联跑完，靠调用方的
//! first-byte 超时兜底。图片附件不下载（chat 路径用不到，见 dots_compat）。
//!
//! 协议要点（实测，见 docs/archive/2026-12/dots2api-poc-verification.md）：
//! - WS 只做两类小 RPC：`initialize`、`thread/read`；正文走 HTTP
//!   `POST /messaging/rooms/{roomId}/messages` 单条消息，`GET .../messages` 轮询回复。
//! - 一帧回复的合法体积远小于 1MiB，超过就当协议损坏丢弃（原实现同款护栏）。
//! - 回复算终态的判据：thread 非 active 且连续 8 轮轮询无新回复（SETTLE_POLLS）。

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_ENDPOINT: &str = "wss://codex-cloud-backend.chatgpt.com";
pub const DEFAULT_API_BASE: &str = "https://chatgpt.com/backend-api";
const USER_AGENT: &str = "codex/0.159.2 (Mac OS 26.0.0; arm64)";
const POLL_MS: u64 = 1500;
const SETTLE_POLLS: usize = 8;
const PAGE_LIMIT: usize = 32;
pub const MAX_DOT_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DotSettings {
    pub access_token: String,
    pub account_id: String,
    pub endpoint: String,
    pub api_base: String,
}

pub fn headers(settings: &DotSettings) -> Vec<(String, String)> {
    vec![
        ("authorization".into(), format!("Bearer {}", settings.access_token)),
        ("chatgpt-account-id".into(), settings.account_id.clone()),
        ("originator".into(), "codex_cli_rs".into()),
        ("user-agent".into(), USER_AGENT.into()),
    ]
}

/// JSON-RPC over WebSocket。读侧由后台任务分发回响应通道。
pub struct DotConnection {
    write: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        Message,
    >,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>,
    next_id: i64,
    closed: Arc<Mutex<Option<String>>>,
}

impl DotConnection {
    pub async fn connect(settings: &DotSettings) -> Result<Self> {
        let url = settings.endpoint.clone();
        let mut request = url
            .into_client_request()
            .context("invalid Dot websocket endpoint")?;
        for (name, value) in headers(settings) {
            let header_name: http::HeaderName = name.parse().map_err(|_| anyhow!("invalid header name"))?;
            let header_value: http::HeaderValue = value.parse().map_err(|_| anyhow!("invalid header value"))?;
            request.headers_mut().insert(header_name, header_value);
        }
        let (stream, _) = tokio_tungstenite::connect_async(request)
            .await
            .context("Dot websocket connect failed")?;
        let (write, mut read) = futures_util::StreamExt::split(stream);
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        {
            let pending = pending.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                while let Some(frame) = read.next().await {
                    match frame {
                        Ok(Message::Text(text)) => {
                            if text.len() > MAX_DOT_FRAME_BYTES {
                                continue;
                            }
                            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            let Some(id) = value.get("id").and_then(Value::as_i64) else {
                                continue;
                            };
                            let sender = pending.lock().await.remove(&id);
                            let Some(sender) = sender else { continue };
                            if let Some(err) = value.get("error") {
                                let _ = sender.send(Err(err.to_string()));
                            } else {
                                let _ = sender.send(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                            }
                        }
                        Ok(Message::Close(_)) => break,
                        Err(e) => {
                            *closed.lock().await = Some(e.to_string());
                            break;
                        }
                        _ => {}
                    }
                }
                let mut map = pending.lock().await;
                for (_, sender) in map.drain() {
                    let _ = sender.send(Err("Dot connection closed".into()));
                }
            });
        }
        Ok(Self { write, pending, next_id: 0, closed })
    }

    async fn check_closed(&self) -> Result<()> {
        if let Some(msg) = self.closed.lock().await.as_deref() {
            return Err(anyhow!("Dot connection closed: {msg}"));
        }
        Ok(())
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.check_closed().await?;
        self.next_id += 1;
        let id = self.next_id;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let frame = json!({"id": id, "method": method, "params": params}).to_string();
        if self.write.send(Message::Text(frame.into())).await.is_err() {
            self.pending.lock().await.remove(&id);
            return Err(anyhow!("Dot connection send failed"));
        }
        match rx.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(anyhow!("Dot RPC {method} failed: {e}")),
            Err(_) => Err(anyhow!("Dot connection closed during {method}")),
        }
    }

    pub async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.check_closed().await?;
        let frame = json!({"method": method, "params": params}).to_string();
        self.write
            .send(Message::Text(frame.into()))
            .await
            .map_err(|_| anyhow!("Dot connection send failed"))
    }

    pub async fn close(&mut self) {
        let _ = self.write.send(Message::Close(None)).await;
        let _ = self.write.flush().await;
    }

    pub async fn initialize(&mut self) -> Result<()> {
        self.request("initialize", json!({"clientInfo": {"name": "llmux-dots", "title": "llmux-dots", "version": "0.1.0"}}))
            .await
            .map(|_| ())
    }

    pub async fn thread_status(&mut self, thread_id: &str) -> Result<Option<String>> {
        let value = self
            .request("thread/read", json!({"threadId": thread_id}))
            .await
            .context("Dot thread/read failed")?;
        Ok(value
            .get("thread")
            .and_then(|t| t.get("status"))
            .and_then(|s| s.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string))
    }
}

struct PrimaryDot {
    thread_id: String,
    room_id: String,
}

async fn http_json(
    client: &reqwest::Client,
    settings: &DotSettings,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let url = format!("{}{path}", settings.api_base.trim_end_matches('/'));
    let mut req = match method {
        "POST" => client.post(&url),
        _ => client.get(&url),
    };
    for (name, value) in headers(settings) {
        req = req.header(name, value);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let response = req.send().await.map_err(|e| anyhow!("Dot could not be reached: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("Dot rejected the request (HTTP {}).", status.as_u16()));
    }
    response
        .json::<Value>()
        .await
        .map_err(|e| anyhow!("Dot sent an invalid response: {e}"))
}

async fn primary_dot(client: &reqwest::Client, settings: &DotSettings) -> Result<PrimaryDot> {
    let value = http_json(client, settings, "GET", "/tbo/primary", None).await?;
    let selection = value.get("selection");
    let (thread_id, room_id) = match selection {
        Some(sel) if sel.get("available").and_then(Value::as_bool) != Some(false) => {
            let thread = sel.get("thread_id").and_then(Value::as_str).unwrap_or("").to_string();
            let room = sel.get("messaging_room_id").and_then(Value::as_str).unwrap_or("").to_string();
            (thread, room)
        }
        _ => return Err(anyhow!("This ChatGPT account has no available Dot.")),
    };
    if thread_id.is_empty() || room_id.is_empty() {
        return Err(anyhow!("Dot profile response was invalid."));
    }
    Ok(PrimaryDot { thread_id, room_id })
}

#[derive(Debug, Clone)]
struct DotMessage {
    id: String,
    created_at: String,
    account_user_id: String,
    deleted_at: Option<String>,
    text: Option<String>,
    has_attachments: bool,
}

fn parse_message(value: &Value) -> Option<DotMessage> {
    let id = value.get("id")?.as_str()?.to_string();
    let content = value.get("content")?;
    Some(DotMessage {
        id,
        created_at: value.get("created_at").and_then(Value::as_str).unwrap_or("").to_string(),
        account_user_id: value.get("account_user_id").and_then(Value::as_str).unwrap_or("").to_string(),
        deleted_at: value.get("deleted_at").and_then(Value::as_str).map(str::to_string),
        text: content.get("text").and_then(Value::as_str).map(str::to_string),
        has_attachments: content
            .get("attachments")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false),
    })
}

async fn replies_after(
    client: &reqwest::Client,
    settings: &DotSettings,
    room_id: &str,
    sent: &DotMessage,
) -> Result<Vec<DotMessage>> {
    let path = format!("/messaging/rooms/{room_id}/messages?limit={PAGE_LIMIT}");
    let value = http_json(client, settings, "GET", &path, None).await?;
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut replies: Vec<DotMessage> = items
        .iter()
        .filter_map(parse_message)
        .filter(|m| m.account_user_id != sent.account_user_id && m.deleted_at.is_none() && m.created_at > sent.created_at)
        .collect();
    replies.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(replies)
}

/// 一次完整 Dot 运行：唤醒 → 发一条消息 → 轮询到终态 → 返回回复文本。
/// 返回 `(text, attachment_count)`；调用方决定 attachment 如何处理（chat 路径忽略计数）。
pub async fn run_dot(settings: &DotSettings, prompt: &str) -> Result<(String, usize)> {
    if prompt.trim().is_empty() {
        return Err(anyhow!("Prompt must not be empty."));
    }
    let client = crate::adapters::get_client();
    let mut connection = DotConnection::connect(settings).await?;
    let result = run_dot_inner(&client, settings, &mut connection, prompt).await;
    connection.close().await;
    result
}

async fn run_dot_inner(
    client: &reqwest::Client,
    settings: &DotSettings,
    connection: &mut DotConnection,
    prompt: &str,
) -> Result<(String, usize)> {
    connection.initialize().await?;
    connection.notify("initialized", json!({})).await?;
    let dot = primary_dot(client, settings).await?;

    let request_id = uuid::Uuid::new_v4().to_string();
    let posted_value = http_json(
        client,
        settings,
        "POST",
        &format!("/messaging/rooms/{}/messages", dot.room_id),
        Some(json!({
            "content": {"text": prompt},
            "request_id": request_id,
            "idempotency_token": request_id,
            "page_context": {"page_id": Value::Null},
            "timezone_offset_min": 0,
        })),
    )
    .await?;
    let sent = parse_message(&posted_value).ok_or_else(|| anyhow!("Dot did not confirm the message."))?;

    let mut replies: Vec<DotMessage> = Vec::new();
    let mut idle_polls = 0usize;
    loop {
        let latest = replies_after(client, settings, &dot.room_id, &sent).await?;
        let idle = !latest.is_empty() && connection.thread_status(&dot.thread_id).await.ok().flatten().as_deref() != Some("active");
        idle_polls = if idle && latest.len() == replies.len() {
            idle_polls + 1
        } else if idle {
            1
        } else {
            0
        };
        replies = latest;
        if idle_polls >= SETTLE_POLLS {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)).await;
    }

    let attachment_count = replies.iter().filter(|m| m.has_attachments).count();
    let text = replies
        .iter()
        .filter_map(|m| m.text.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.is_empty() && attachment_count == 0 {
        return Err(anyhow!("Dot finished without a reply."));
    }
    Ok((text, attachment_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_headers_carry_codex_identity() {
        let s = DotSettings {
            access_token: "tok".into(),
            account_id: "acct".into(),
            endpoint: DEFAULT_ENDPOINT.into(),
            api_base: DEFAULT_API_BASE.into(),
        };
        let h = headers(&s);
        assert!(h.iter().any(|(n, v)| n == "authorization" && v == "Bearer tok"));
        assert!(h.iter().any(|(n, v)| n == "chatgpt-account-id" && v == "acct"));
        assert!(h.iter().any(|(n, v)| n == "originator" && v == "codex_cli_rs"));
    }

    #[test]
    fn parse_message_extracts_text_and_attachments() {
        let v = json!({
            "id": "m1", "created_at": "2026-12-14T00:00:00Z", "account_user_id": "u2",
            "deleted_at": null,
            "content": {"text": "hello", "attachments": [{"type": "file"}]}
        });
        let m = parse_message(&v).unwrap();
        assert_eq!(m.id, "m1");
        assert_eq!(m.text.as_deref(), Some("hello"));
        assert!(m.has_attachments);
    }
}
