use crate::adapters::Account;
use crate::crypto::decrypt_api_key;
use crate::models::ModelAlias;
use serde_json::Value;
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResolution {
    pub provider_id: String,
    pub target_model: String,
    /// If set, load only these account IDs (cross-provider). Supersedes provider_id grouping.
    pub account_ids: Vec<i64>,
    pub preferred_account_id: Option<i64>,
    pub alias_name: Option<String>,
    pub upstream_api: crate::upstream_api::UpstreamApi,
    pub first_byte_timeout_secs: Option<u64>,
}

// ---------------------------------------------------------------------------
// Sticky-session dispatch router
// ---------------------------------------------------------------------------

const PROBE_TRIGGER_COUNT: u32 = 5;
const INITIAL_PROBE_BACKOFF_SECS: u64 = 30;
const MAX_PROBE_BACKOFF_SECS: u64 = 600;

/// The sticky routing mode for a single dispatch key.
#[derive(Debug, Clone)]
enum StickyMode {
    /// Using the preferred account. All requests go to it.
    Primary,
    /// Using a fallback account. Periodically probes preferred.
    Fallback {
        /// The account ID we are currently stuck to as fallback (for cache warmth).
        sticky_fallback_id: i64,
        /// Consecutive successful requests on fallback accounts.
        consecutive_successes: u32,
        /// When we last attempted to probe the preferred account.
        last_probe: Instant,
        /// Current probe backoff in seconds (doubles on each failed probe).
        probe_backoff_secs: u64,
    },
}

#[derive(Debug, Clone)]
struct StickyEntry {
    mode: StickyMode,
}

impl Default for StickyEntry {
    fn default() -> Self {
        Self {
            mode: StickyMode::Primary,
        }
    }
}

/// Metadata about a dispatch decision, returned by `DispatchRouter::select`.
#[derive(Debug, Clone)]
pub struct DispatchMeta {
    pub is_probe: bool,
    pub preferred_id: i64,
}

const MAX_ENTRIES: usize = 1024;

/// Sticky-session routing state machine with failover and exponential backoff.
#[derive(Debug, Clone, Default)]
pub struct DispatchRouter {
    entries: HashMap<String, StickyEntry>,
}

impl DispatchRouter {
    /// Determine the ordered list of accounts to try for this request.
    pub fn select(
        &mut self,
        dispatch_key: &str,
        accounts: &[Account],
        preferred_id: i64,
    ) -> (Vec<Account>, DispatchMeta) {
        let entry = self.entries.entry(dispatch_key.to_string()).or_default();

        let preferred_exists = accounts.iter().any(|a| a.id == preferred_id);
        if !preferred_exists {
            entry.mode = StickyMode::Primary;
        }

        match &entry.mode {
            StickyMode::Primary => {
                let ordered = order_with_preferred_first(accounts, preferred_id);
                (
                    ordered,
                    DispatchMeta {
                        is_probe: false,
                        preferred_id,
                    },
                )
            }
            StickyMode::Fallback {
                sticky_fallback_id,
                consecutive_successes,
                last_probe,
                probe_backoff_secs,
            } => {
                let should_probe = *consecutive_successes >= PROBE_TRIGGER_COUNT
                    || last_probe.elapsed().as_secs() >= *probe_backoff_secs;

                if should_probe {
                    let ordered = order_with_preferred_first(accounts, preferred_id);
                    (
                        ordered,
                        DispatchMeta {
                            is_probe: true,
                            preferred_id,
                        },
                    )
                } else {
                    let ordered =
                        order_with_fallback_first(accounts, preferred_id, *sticky_fallback_id);
                    (
                        ordered,
                        DispatchMeta {
                            is_probe: false,
                            preferred_id,
                        },
                    )
                }
            }
        }
    }

    /// Update state after a dispatch attempt completes.
    /// `used_account_id` is `Some(id)` when a specific account handled the
    /// request, or `None` when no account could be reached.
    pub fn record_result(
        &mut self,
        dispatch_key: &str,
        meta: &DispatchMeta,
        used_account_id: Option<i64>,
        success: bool,
    ) {
        self.maybe_evict();
        let entry = self.entries.entry(dispatch_key.to_string()).or_default();

        match &mut entry.mode {
            StickyMode::Primary => {
                if !success || used_account_id != Some(meta.preferred_id) {
                    let sticky = used_account_id.filter(|&id| id != meta.preferred_id);
                    entry.mode = StickyMode::Fallback {
                        sticky_fallback_id: sticky.unwrap_or(0),
                        consecutive_successes: if sticky.is_some() { 1 } else { 0 },
                        last_probe: Instant::now(),
                        probe_backoff_secs: INITIAL_PROBE_BACKOFF_SECS,
                    };
                }
            }
            StickyMode::Fallback {
                sticky_fallback_id,
                consecutive_successes,
                last_probe,
                probe_backoff_secs,
            } => {
                if meta.is_probe {
                    if success && used_account_id == Some(meta.preferred_id) {
                        entry.mode = StickyMode::Primary;
                    } else {
                        *probe_backoff_secs =
                            (*probe_backoff_secs * 2).min(MAX_PROBE_BACKOFF_SECS);
                        *consecutive_successes = 0;
                        *last_probe = Instant::now();
                        if let Some(id) = used_account_id {
                            if id != meta.preferred_id {
                                *sticky_fallback_id = id;
                            }
                        }
                    }
                } else {
                    if success {
                        *consecutive_successes += 1;
                        if let Some(id) = used_account_id {
                            *sticky_fallback_id = id;
                        }
                    }
                }
            }
        }
    }

    /// Drop Primary entries when the map grows beyond MAX_ENTRIES.
    /// Fallback entries are kept — they represent active failover state.
    fn maybe_evict(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        self.entries.retain(|_, e| {
            matches!(e.mode, StickyMode::Fallback { .. })
        });
        tracing::info!(
            "DispatchRouter evicted stale entries, {} fallback entries retained",
            self.entries.len()
        );
    }
}

fn order_with_preferred_first(accounts: &[Account], preferred_id: i64) -> Vec<Account> {
    let mut result: Vec<Account> = Vec::with_capacity(accounts.len());
    let mut preferred: Option<Account> = None;
    for a in accounts {
        if a.id == preferred_id {
            preferred = Some(a.clone());
        } else {
            result.push(a.clone());
        }
    }
    if let Some(p) = preferred {
        result.insert(0, p);
    }
    result
}

fn order_with_fallback_first(
    accounts: &[Account],
    preferred_id: i64,
    sticky_fallback_id: i64,
) -> Vec<Account> {
    let mut result: Vec<Account> = Vec::with_capacity(accounts.len());
    let mut sticky: Option<Account> = None;
    let mut preferred: Option<Account> = None;
    for a in accounts {
        if a.id == sticky_fallback_id {
            sticky = Some(a.clone());
        } else if a.id == preferred_id {
            preferred = Some(a.clone());
        } else {
            result.push(a.clone());
        }
    }
    if let Some(s) = sticky {
        result.insert(0, s);
    }
    if let Some(p) = preferred {
        result.push(p);
    }
    result
}

/// Strip ANSI escape sequences, control characters, and Claude Code
/// `[1m]` long-context suffix from model names.
pub fn sanitize_model_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // Skip the entire ANSI escape sequence
            if chars.peek() == Some(&'[') {
                chars.next(); // skip '['
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_alphabetic() {
                        chars.next(); // skip the terminator
                        break;
                    }
                    chars.next();
                }
            }
        } else if !ch.is_control() || ch == '\n' || ch == '\r' || ch == '\t' {
            result.push(ch);
        }
    }
    // Strip Claude Code [1m] long-context suffix (e.g. "d4p[1m]" → "d4p")
    if let Some(stripped) = result.strip_suffix("[1m]") {
        result = stripped.to_string();
    }
    result.trim().to_string()
}

pub fn resolve_model_by_prefix(model_name: &str) -> ModelResolution {
    let provider_id = if model_name.starts_with("claude-") {
        "anthropic"
    } else if model_name.starts_with("gemini-") || model_name.starts_with("models/gemini-") {
        "gemini"
    } else {
        "openai"
    };
    ModelResolution {
        provider_id: provider_id.to_string(),
        target_model: model_name.to_string(),
        account_ids: Vec::new(),
        preferred_account_id: None,
        alias_name: None,
        upstream_api: Default::default(),
        first_byte_timeout_secs: None,
    }
}

/// Claude Desktop / Claude Code 的模型选择器在 gateway discovery 时会丢掉所有
/// `id` 不匹配 `/(claude|anthropic)/i` 的条目（客户端硬编码的过滤），所以
/// `/v1/models` 把别名按 `claude-<alias>` 广告。这里把该拼写还原回别名表里的真名。
pub fn strip_client_prefix(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    let len = ["claude-", "anthropic-"]
        .into_iter()
        .find(|prefix| lower.starts_with(prefix))
        .map(str::len)?;
    let rest = &name[len..];
    (!rest.is_empty()).then_some(rest)
}

const ALIAS_LOOKUP_SQL: &str = "SELECT id, alias, target_model, provider_id, account_ids, preferred_account_id, upstream_api, first_byte_timeout_secs FROM model_aliases WHERE alias = ?";

/// 先按原名精确匹配别名表，查不到且名字带 discovery 前缀时再去掉前缀查一次。
/// 精确匹配优先，所以真有个叫 `claude-xxx` 的别名时不会被前缀还原抢走。
pub async fn find_alias(pool: &SqlitePool, name: &str) -> anyhow::Result<Option<ModelAlias>> {
    let row = sqlx::query_as::<_, ModelAlias>(ALIAS_LOOKUP_SQL)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    if row.is_some() {
        return Ok(row);
    }
    match strip_client_prefix(name) {
        Some(stripped) => Ok(sqlx::query_as::<_, ModelAlias>(ALIAS_LOOKUP_SQL)
            .bind(stripped)
            .fetch_optional(pool)
            .await?),
        None => Ok(None),
    }
}

/// 沿着**纯重定向**的普通别名链走到底，返回终点名字；链不属于纯重定向就返回 None。
///
/// 「纯重定向」= 沿路每条别名都没有绑账户、也没有 provider —— 那些别名只是把
/// 模型名换成另一个名字，真正的绑定在别处（比如一条**聚合别名**）。
///
/// 为什么不能从 [`ModelResolution`] 反推：重定向走到底时 `resolve_model` 会回退到
/// `resolve_model_by_prefix`，它会无条件填一个 `provider_id`（`openai` / `anthropic` /
/// `gemini`），`alias_name` 也丢了 —— 于是「别名重定向到聚合别名」和「一个裸模型名」
/// 在解析结果里长得一模一样。要区分只能自己再走一遍链。
pub async fn redirect_target(
    pool: &SqlitePool,
    model_name: &str,
) -> anyhow::Result<Option<String>> {
    let mut name = sanitize_model_name(model_name);
    let mut saw_alias = false;
    for _ in 0..8 {
        let Some(alias) = find_alias(pool, &name).await? else { break };
        let has_accounts = alias
            .account_ids
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
            .is_some_and(|ids| !ids.is_empty());
        if has_accounts || alias.provider_id.is_some() {
            return Ok(None);
        }
        saw_alias = true;
        let next = sanitize_model_name(&alias.target_model);
        if next == name {
            break; // 自环：停在原地，别当重定向
        }
        name = next;
    }
    Ok(saw_alias.then_some(name))
}

pub async fn resolve_model(pool: &SqlitePool, model_name: &str) -> anyhow::Result<ModelResolution> {
    let mut model_name = sanitize_model_name(model_name);
    // ponytail: 别名可重定向到其他别名 —— target_model 命中 model_aliases 表的另一条
    // 别名时沿链解析;深度上限 8 防自环,超限后按前缀直传兜底
    for _ in 0..8 {
        let alias = find_alias(pool, &model_name).await?;

        let Some(alias) = alias else { break };
        // Parse account_ids JSON array e.g. "[1,5,7]"
        let account_ids: Vec<i64> = alias
            .account_ids
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let alias_name = Some(alias.alias.clone());
        let upstream_api =
            crate::upstream_api::UpstreamApi::from_str(alias.upstream_api.as_deref().unwrap_or("default"));

        if !account_ids.is_empty() {
            return Ok(ModelResolution {
                provider_id: alias.provider_id.unwrap_or_default(),
                target_model: alias.target_model,
                account_ids,
                preferred_account_id: alias.preferred_account_id,
                alias_name,
                upstream_api,
                first_byte_timeout_secs: alias.first_byte_timeout_secs.and_then(|v| u64::try_from(v).ok()),
            });
        }

        if let Some(provider_id) = alias.provider_id {
            return Ok(ModelResolution {
                provider_id,
                target_model: alias.target_model,
                account_ids: Vec::new(),
                preferred_account_id: alias.preferred_account_id,
                alias_name,
                upstream_api,
                first_byte_timeout_secs: alias.first_byte_timeout_secs.and_then(|v| u64::try_from(v).ok()),
            });
        }

        // Redirect alias: no accounts, no provider — target_model is another alias name
        let next = sanitize_model_name(&alias.target_model);
        if next == model_name {
            break; // self-redirect: stop before looping
        }
        model_name = next;
    }
    Ok(resolve_model_by_prefix(&model_name))
}

/// Normalize a provider type string to one of the canonical categories:
/// "openai", "anthropic", "gemini", or "custom".
pub fn resolve_provider_type(provider_type: Option<&str>, provider_id: &str) -> String {
    let raw = provider_type.unwrap_or(provider_id);
    match raw {
        "openai" => "openai".to_string(),
        "anthropic" | "custom-anthropic" | "claude-native" => "anthropic".to_string(),
        "gemini" | "gemini-pro" => "gemini".to_string(),
        "custom" | "poe" | "claude" | "qwen" | "deepseek" | "kimi" | "moonshot" | "step" => {
            "custom".to_string()
        }
        other => other.to_string(),
    }
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 429)
}

/// 读侧归一：`category=codex` 的原生账户一律按 `provider_id=codex` 对待。
///
/// UI 建账户固定发 `provider_id=custom`（保存侧已归一，但历史行仍是混合态，
/// 如 2026-12-19 的 Codex Zhihao），而模型加载/拨测/codex_update 全按
/// `provider_id` 解析协议 —— 混合态会被当 custom 打 `{base_url}/models`，
/// chatgpt.com 回 401，表现为「账户一个模型都加载不出来」。转发路径认
/// `category`，所以只有这些按 provider_id 选路的路径会错。
pub fn normalize_account_provider_id(provider_id: String, category: &str) -> String {
    if category == "codex" {
        "codex".to_string()
    } else {
        provider_id
    }
}

/// Load accounts by explicit IDs (for cross-provider alias binding).
pub async fn get_accounts_by_ids(
    pool: &SqlitePool,
    ids: &[i64],
    encryption_secret: &str,
) -> anyhow::Result<Vec<Account>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Build query with dynamic placeholders
    let placeholders: Vec<String> = ids.iter().map(|_| "?".to_string()).collect();
    let sql = format!(
        "SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, dots_auth_json, category \
         FROM accounts WHERE id IN ({}) AND is_active = 1 ORDER BY weight DESC, id ASC",
        placeholders.join(",")
    );
    let mut query = sqlx::query(&sql);
    for id in ids {
        query = query.bind(id);
    }
    let rows = query.fetch_all(pool).await?;

    let mut accounts = Vec::new();
    for row in rows {
        let encrypted_key: String = row.try_get("api_key")?;
        if let Ok(api_key) = decrypt_api_key(&encrypted_key, encryption_secret) {
            let category = row.try_get::<Option<String>, _>("category").ok().flatten().unwrap_or_default();
            accounts.push(Account {
                id: row.try_get("id")?,
                alias: row.try_get("alias")?,
                provider_id: normalize_account_provider_id(row.try_get("provider_id")?, &category),
                api_key,
                base_url: row.try_get("base_url").ok(),
                anthropic_base_url: row.try_get("anthropic_base_url").ok(),
                is_active: row.try_get::<i64, _>("is_active").unwrap_or(1),
                weight: row.try_get("weight").unwrap_or(1),
                openai_compatible: row.try_get("openai_compatible").unwrap_or(0),
                chat_endpoint: row.try_get("chat_endpoint").ok(),
                responses_endpoint: row.try_get("responses_endpoint").ok(),
                messages_endpoint: row.try_get("messages_endpoint").ok(),
                default_protocol: row.try_get("default_protocol").ok(),
                balance_provider: row.try_get::<Option<String>, _>("balance_provider").ok().flatten().unwrap_or_default(),
                balance_auth: row.try_get::<Option<String>, _>("balance_auth").ok().flatten().unwrap_or_default(),
                codex_auth_json: row.try_get::<Option<String>, _>("codex_auth_json").ok().flatten().unwrap_or_default(),
                dots_auth_json: row.try_get::<Option<String>, _>("dots_auth_json").ok().flatten().unwrap_or_default(),
                category,
            });
        } else {
            let alias: String = row.try_get("alias").unwrap_or_default();
            let id: i64 = row.try_get("id").unwrap_or_default();
            tracing::warn!(
                "failed to decrypt API key for account {} (id={}), check MASTER_KEY",
                alias,
                id
            );
        }
    }
    Ok(accounts)
}

pub async fn get_active_accounts(
    pool: &SqlitePool,
    provider_or_alias: Option<&str>,
    encryption_secret: &str,
) -> anyhow::Result<Vec<Account>> {
    let rows = if let Some(provider) = provider_or_alias {
        // ponytail: single query path — try provider_id first, alias fallback only if empty (saves one COUNT(*) RTT)
        let rows = sqlx::query("SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, dots_auth_json, category FROM accounts WHERE provider_id = ? AND is_active = 1 ORDER BY weight DESC, id ASC")
                .bind(provider)
                .fetch_all(pool)
                .await?;
        if rows.is_empty() {
            sqlx::query("SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, dots_auth_json, category FROM accounts WHERE alias = ? AND is_active = 1 ORDER BY weight DESC, id ASC")
                .bind(provider)
                .fetch_all(pool)
                .await?
        } else {
            rows
        }
    } else {
        sqlx::query("SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, dots_auth_json, category FROM accounts WHERE is_active = 1 ORDER BY weight DESC, id ASC")
            .fetch_all(pool)
            .await?
    };

    let mut accounts = Vec::new();
    for row in rows {
        let encrypted_key: String = row.try_get("api_key")?;
        if let Ok(api_key) = decrypt_api_key(&encrypted_key, encryption_secret) {
            let category = row.try_get::<Option<String>, _>("category").ok().flatten().unwrap_or_default();
            accounts.push(Account {
                id: row.try_get("id")?,
                alias: row.try_get("alias")?,
                provider_id: normalize_account_provider_id(row.try_get("provider_id")?, &category),
                api_key,
                base_url: row.try_get("base_url").ok(),
                anthropic_base_url: row.try_get("anthropic_base_url").ok(),
                is_active: row.try_get::<i64, _>("is_active").unwrap_or(1),
                weight: row.try_get("weight").unwrap_or(1),
                openai_compatible: row.try_get("openai_compatible").unwrap_or(0),
                chat_endpoint: row.try_get("chat_endpoint").ok(),
                responses_endpoint: row.try_get("responses_endpoint").ok(),
                messages_endpoint: row.try_get("messages_endpoint").ok(),
                default_protocol: row.try_get("default_protocol").ok(),
                balance_provider: row.try_get::<Option<String>, _>("balance_provider").ok().flatten().unwrap_or_default(),
                balance_auth: row.try_get::<Option<String>, _>("balance_auth").ok().flatten().unwrap_or_default(),
                codex_auth_json: row.try_get::<Option<String>, _>("codex_auth_json").ok().flatten().unwrap_or_default(),
                dots_auth_json: row.try_get::<Option<String>, _>("dots_auth_json").ok().flatten().unwrap_or_default(),
                category,
            });
        } else {
            let alias: String = row.try_get("alias").unwrap_or_default();
            let id: i64 = row.try_get("id").unwrap_or_default();
            tracing::warn!(
                "failed to decrypt API key for account {} (id={}), check MASTER_KEY",
                alias,
                id
            );
        }
    }
    Ok(accounts)
}

pub fn estimate_stream_usage_from_chunks(messages: &[Value], chunk_count: i64) -> (i64, i64) {
    let input_chars = serde_json::to_string(messages)
        .map(|text| text.len())
        .unwrap_or_default();
    let prompt_tokens = ((input_chars as f64) / 4.0).ceil() as i64;
    let completion_tokens = if chunk_count > 0 {
        ((chunk_count as f64) * 1.2).floor().max(1.0) as i64
    } else {
        0
    };
    (prompt_tokens, completion_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// category=codex 的混合态行（provider_id=custom）读侧必须归一为 codex：
    /// 模型加载/拨测/codex_update 全按 provider_id 解析协议，不归一则
    /// category=codex 账户被当 custom 打 {base_url}/models，上游回 401。
    #[test]
    fn codex_category_normalizes_mixed_provider_rows_on_read() {
        assert_eq!(normalize_account_provider_id("custom".into(), "codex"), "codex");
        assert_eq!(normalize_account_provider_id("codex".into(), "codex"), "codex");
        // 其它 category 一律不动 —— 归一只认 codex。
        assert_eq!(normalize_account_provider_id("custom".into(), "custom"), "custom");
        assert_eq!(normalize_account_provider_id("gemini-pro".into(), "gemini-pro"), "gemini-pro");
        assert_eq!(normalize_account_provider_id("custom".into(), ""), "custom");
    }
}
