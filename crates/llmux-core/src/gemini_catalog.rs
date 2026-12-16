//! Antigravity 账户的模型清单。
//!
//! 不能用静态表：同一个 `gemini-4-hydrogen` 在部分账户上是
//! `disabled=true`，实际可调用的是 `gemini-4-hydrogen-xhigh` 等变体。
//! Antigravity Hub 的 `:fetchAvailableModels` 返回账户级清单（含 `disabled`
//! 与 `quotaInfo`），模型页直接用它；拿不到就报错让上层走 5 分钟短退避，
//! 不要把上一版静态表当成“仍然可用”。
//!
//! 对外只暴露**家族名**（`gemini-4-hydrogen`），由请求里的 reasoning effort
//! 选具体变体（`-low` / `-medium` / `-high` / `-xhigh`）。缓存与路由仍然用
//! 上游真实 id，折叠只发生在模型列表的展示层。

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::adapters::Account;
use crate::gemini_auth::{self, ANTIGRAVITY_BASE, ANTIGRAVITY_USER_AGENT};

/// 变体后缀，从弱到强。`sonar` / `tiered-*` 不是 effort 档位，保持独立模型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortTier {
    Low,
    Medium,
    High,
    XHigh,
}

impl EffortTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Low => 0,
            Self::Medium => 1,
            Self::High => 2,
            Self::XHigh => 3,
        }
    }

    /// 客户端没带思考预算时默认 medium（用户确认的策略）。
    pub fn from_thinking_budget(budget: Option<i64>) -> Self {
        match budget {
            None => Self::Medium,
            Some(b) if b <= 2_048 => Self::Low,
            Some(b) if b <= 12_000 => Self::Medium,
            Some(b) if b <= 24_000 => Self::High,
            Some(_) => Self::XHigh,
        }
    }
}

/// 请求体里的 `generationConfig.thinkingConfig.thinkingBudget`。
pub fn thinking_budget(body: &Value) -> Option<i64> {
    body.pointer("/generationConfig/thinkingConfig/thinkingBudget")
        .and_then(Value::as_i64)
}

/// zex 虚拟模型名：llmux 内部虚拟模型，只聚合 zex（zexadev）容器的
/// carbon/neon/hydrogen 三档，底部仍是这三个真实模型名（与 Antigravity
/// 家族名→变体的聚合同构）。仅当请求落到 zex 账户（custom）时生效；
/// Antigravity 的 `gemini-4-neon` 等家族名是真实模型、正常独立使用，
/// 不经过这里。档位选底部模型靠 effort（zex 网页路径上 reasoning 深度
/// 由模型槽位决定，`reasoning_effort` 本身不改变深度，见
/// `docs/archive/2026-12/gemini-cookie-proxy-verification.md` §6f）。
pub const ZEX_VIRTUAL_MODEL: &str = "gemini-4";

/// zex 三档底部模型（文档 §6f 实测：carbon=最重档但额不足时上游降级
/// Hydrogen、neon=3.1 Pro 档代号、hydrogen=免费登录档；argon 等不收）。
pub const ZEX_BOTTOM_CARBON: &str = "gemini-4-carbon";
pub const ZEX_BOTTOM_NEON: &str = "gemini-4-neon";
pub const ZEX_BOTTOM_HYDROGEN: &str = "gemini-4-hydrogen";

/// 客户端 effort 字符串 → zex 底部模型。七档词汇与 OpenAI 入口一致。
pub fn zex_bottom_from_effort(effort: &str) -> &'static str {
    match effort {
        "xhigh" | "max" => ZEX_BOTTOM_CARBON,
        "medium" | "high" => ZEX_BOTTOM_NEON,
        _ => ZEX_BOTTOM_HYDROGEN,
    }
}

/// 从请求体读客户端 effort：OpenAI `reasoning_effort`、Responses
/// `reasoning.effort`、Anthropic `thinking.budget_tokens`（转成档位阈值
/// 与 Antigravity 共用 `EffortTier::from_thinking_budget`）。都没有则
/// 按最弱的 hydrogen 档（显式虚拟模型默认走底部档，不走 Antigravity
/// 的 medium 默认）。
pub fn zex_virtual_bottom_model(model: &str, body: &Value) -> Option<String> {
    if model != ZEX_VIRTUAL_MODEL {
        return None;
    }
    if let Some(e) = body.get("reasoning_effort").and_then(Value::as_str) {
        return Some(zex_bottom_from_effort(e).to_string());
    }
    if let Some(e) = body.pointer("/reasoning/effort").and_then(Value::as_str) {
        return Some(zex_bottom_from_effort(e).to_string());
    }
    if let Some(b) = body
        .pointer("/thinking/budget_tokens")
        .and_then(Value::as_i64)
    {
        return Some(
            match EffortTier::from_thinking_budget(Some(b)) {
                EffortTier::XHigh => ZEX_BOTTOM_CARBON,
                EffortTier::Medium | EffortTier::High => ZEX_BOTTOM_NEON,
                EffortTier::Low => ZEX_BOTTOM_HYDROGEN,
            }
            .to_string(),
        );
    }
    Some(ZEX_BOTTOM_HYDROGEN.to_string())
}

/// `id` 是否是 `family-<tier>` 形状；`*-tiered-*` 不算 effort 变体。
fn split_variant(id: &str) -> Option<(&str, EffortTier)> {
    let (head, suffix) = id.rsplit_once('-')?;
    if head.is_empty() || head.ends_with("-tiered") {
        return None;
    }
    let tier = match suffix {
        "low" => EffortTier::Low,
        "medium" => EffortTier::Medium,
        "high" => EffortTier::High,
        "xhigh" => EffortTier::XHigh,
        _ => return None,
    };
    Some((head, tier))
}

/// 在账户可用 id 里为家族名挑一个变体：优先请求档位，其次最近的低档，
/// 再其次最近的高档。不是家族名就返回 `None`（调用方保持原 model）。
pub fn select_variant(model: &str, ids: &[String], tier: EffortTier) -> Option<String> {
    let mut by_tier: [Option<&str>; 4] = [None; 4];
    for id in ids {
        if let Some((family, t)) = split_variant(id) {
            if family == model {
                by_tier[t.index()] = Some(id.as_str());
            }
        }
    }
    if by_tier.iter().all(Option::is_none) {
        return None;
    }
    let want = tier.index();
    for i in (0..=want).rev() {
        if let Some(id) = by_tier[i] {
            return Some(id.to_string());
        }
    }
    for slot in by_tier.iter().skip(want + 1) {
        if let Some(id) = slot {
            return Some(id.to_string());
        }
    }
    None
}

/// 家族变体由上游模型名决定档位，保留客户端再塞一个 thinkingBudget 只会
/// 产生两种互相矛盾的控制。只有真的重写成变体时才移除它。
pub fn strip_thinking_budget(body: &mut Value) {
    let Some(config) = body
        .get_mut("generationConfig")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let mut drop_config = false;
    if let Some(thinking) = config
        .get_mut("thinkingConfig")
        .and_then(Value::as_object_mut)
    {
        thinking.remove("thinkingBudget");
        drop_config = thinking.is_empty();
    }
    if drop_config {
        config.remove("thinkingConfig");
    }
}

/// 展示层把 `family-{low,medium,high,xhigh}` 折成一行家族名。
///
/// 只对 gemini-pro 账户的清单调用；同名家族只有一个档位时也折叠，保证
/// 暴露的名字不随后端返回的档位组合变化。`sonar`、`tiered-*` 不参与折叠。
pub fn collapse_family_rows(rows: &[Value]) -> Vec<Value> {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some((family, _)) = split_variant(id) {
            groups.entry(family.to_string()).or_default().push(i);
        }
    }
    if groups.is_empty() {
        return rows.to_vec();
    }
    let mut bases: HashMap<String, usize> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            if groups.contains_key(id) {
                bases.insert(id.to_string(), i);
            }
        }
    }
    // family -> (emit index, variant indices, base index)
    let mut families: HashMap<String, (usize, Vec<usize>, Option<usize>)> = HashMap::new();
    for (family, mut variant_idxs) in groups {
        let base = bases.get(&family).copied();
        variant_idxs.sort_unstable();
        let emit = variant_idxs
            .first()
            .copied()
            .into_iter()
            .chain(base)
            .min()
            .unwrap_or(0);
        families.insert(family, (emit, variant_idxs, base));
    }
    if families.is_empty() {
        return rows.to_vec();
    }

    let mut skip = vec![false; rows.len()];
    for (_, variant_idxs, base) in families.values() {
        for &i in variant_idxs {
            skip[i] = true;
        }
        if let Some(i) = base {
            skip[*i] = true;
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if let Some((family, (_, variant_idxs, base))) =
            families.iter().find(|(_, (emit, _, _))| *emit == i)
        {
            let mut family_row = rows[*variant_idxs.first().unwrap_or(&i)].clone();
            let context = variant_idxs
                .iter()
                .copied()
                .chain(*base)
                .filter_map(|j| rows[j].get("context_length").and_then(Value::as_u64))
                .max();
            let any_enabled = variant_idxs
                .iter()
                .copied()
                .chain(*base)
                .any(|j| rows[j].get("disabled").and_then(Value::as_bool) != Some(true));
            if let Some(obj) = family_row.as_object_mut() {
                obj.insert("id".to_string(), json!(family));
                obj.insert("name".to_string(), json!(family));
                if let Some(ctx) = context {
                    obj.insert("context_length".to_string(), json!(ctx));
                }
                if any_enabled {
                    obj.remove("disabled");
                }
            }
            out.push(family_row);
        }
        if !skip[i] {
            out.push(row.clone());
        }
    }
    out
}

/// 缓存里已经落库的可用 id（`disabled=true` 的不选）。
pub fn parse_cached_model_ids(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let Ok(rows) = serde_json::from_str::<Vec<Value>>(raw) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|r| r.get("disabled").and_then(Value::as_bool) != Some(true))
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
        .filter(|id| !id.is_empty())
        .collect()
}

/// 请求侧读账户模型缓存；模型页没打开过时实时拉一次，避免家族名退化成
/// 上游真实 disabled 的主名而 404。
pub async fn available_ids(pool: &sqlx::SqlitePool, account: &Account) -> Vec<String> {
    let cached: Option<String> = sqlx::query_scalar(
        "SELECT models_json FROM account_model_cache WHERE account_id = ?",
    )
    .bind(account.id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let ids = parse_cached_model_ids(cached.as_deref());
    if !ids.is_empty() {
        return ids;
    }
    match fetch_ids_live(pool, account).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::debug!(
                "gemini-pro 账户 {} 没有模型缓存，实时拉取失败：{e}",
                account.alias
            );
            Vec::new()
        }
    }
}

/// 从 `:fetchAvailableModels` 的响应里取出**可调用**模型 id。
///
/// 响应形如 `{"models": {"gemini-4-hydrogen-xhigh": {"maxTokens": 1048576,
/// "quotaInfo": {...}}, "gemini-4-argon-disabled": {"disabled": true}}}`。
/// `disabled=true` 的条目保留在响应里但不该出现在模型列表。
pub fn parse_available_models(v: &Value) -> Vec<String> {
    let mut ids: Vec<String> = v
        .get("models")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .filter(|(_, m)| m.get("disabled").and_then(Value::as_bool) != Some(true))
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    ids
}

/// 返回已经归一化的模型行，形状与 `normalize_model` 的产物一致。
pub fn model_rows_from_ids(ids: &[String]) -> Vec<Value> {
    ids.iter()
        .map(|id| {
            json!({
                "id": id,
                "name": id,
                "object": "model",
                "created": 0,
                "owned_by": "gemini-pro",
                "context_length": crate::context::lookup_context_length(id).unwrap_or(1_000_000),
            })
        })
        .collect()
}

/// 实时拉取该账户的 Antigravity 模型 id。
async fn fetch_ids_live(pool: &sqlx::SqlitePool, account: &Account) -> Result<Vec<String>> {
    let project = gemini_auth::ensure_project(pool, account.id, &account.api_key).await?;
    let resp = crate::adapters::get_client()
        .post(format!("{}:fetchAvailableModels", ANTIGRAVITY_BASE))
        .header("authorization", format!("Bearer {}", account.api_key))
        .header("user-agent", ANTIGRAVITY_USER_AGENT)
        .json(&json!({ "project": project }))
        .send()
        .await
        .map_err(|e| anyhow!("Antigravity fetchAvailableModels request failed: {e}"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Antigravity fetchAvailableModels returned non-JSON: {e}"))?;
    if let Some(err) = body.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(anyhow!(
            "Antigravity fetchAvailableModels failed (HTTP {status}): {message}"
        ));
    }
    if !status.is_success() {
        return Err(anyhow!(
            "Antigravity fetchAvailableModels failed with HTTP {status}"
        ));
    }
    let ids = parse_available_models(&body);
    if ids.is_empty() {
        return Err(anyhow!("Antigravity returned no available models"));
    }
    Ok(ids)
}

/// 实时拉取该账户的 Antigravity 模型清单。
pub async fn fetch_model_rows(
    pool: &sqlx::SqlitePool,
    account: &Account,
    secret: &str,
) -> Result<Vec<Value>> {
    let account = gemini_auth::ensure_fresh(pool, account, secret).await;
    let ids = fetch_ids_live(pool, &account).await?;
    Ok(model_rows_from_ids(&ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_account_specific_models_and_drops_disabled() {
        let v = json!({
            "models": {
                "gemini-4-hydrogen-xhigh": {"maxTokens": 1048576},
                "gemini-4-hydrogen": {"disabled": true},
                "gemini-4-hydrogen-high": {"maxTokens": 1048576},
                "claude-sonnet-4-6": {"maxTokens": 250000}
            }
        });
        assert_eq!(
            parse_available_models(&v),
            vec![
                "claude-sonnet-4-6".to_string(),
                "gemini-4-hydrogen-high".to_string(),
                "gemini-4-hydrogen-xhigh".to_string(),
            ]
        );
    }

    #[test]
    fn rows_are_normalized_and_non_empty_context() {
        let rows = model_rows_from_ids(&["gemini-4-hydrogen-xhigh".to_string()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["object"], "model");
        assert_eq!(rows[0]["owned_by"], "gemini-pro");
        assert_eq!(rows[0]["id"], "gemini-4-hydrogen-xhigh");
        assert!(rows[0]["context_length"].as_i64().unwrap_or(0) > 0);
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn thinking_budget_maps_to_the_four_tiers() {
        assert_eq!(EffortTier::from_thinking_budget(None), EffortTier::Medium);
        assert_eq!(EffortTier::from_thinking_budget(Some(0)), EffortTier::Low);
        assert_eq!(EffortTier::from_thinking_budget(Some(1024)), EffortTier::Low);
        assert_eq!(EffortTier::from_thinking_budget(Some(8192)), EffortTier::Medium);
        assert_eq!(EffortTier::from_thinking_budget(Some(16384)), EffortTier::High);
        assert_eq!(EffortTier::from_thinking_budget(Some(32768)), EffortTier::XHigh);
    }

    #[test]
    fn variant_selection_prefers_exact_then_nearest_lower() {
        let available = ids(&[
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-xhigh",
            "gemini-4-hydrogen-sonar",
            "gemini-4-hydrogen-tiered-high",
        ]);
        assert_eq!(
            select_variant("gemini-4-hydrogen", &available, EffortTier::XHigh).as_deref(),
            Some("gemini-4-hydrogen-xhigh")
        );
        assert_eq!(
            select_variant("gemini-4-hydrogen", &available, EffortTier::Medium).as_deref(),
            Some("gemini-4-hydrogen-medium")
        );
        // 只有 high 及以上时，low 退到最近的高档而不是失败。
        let sparse = ids(&["gemini-4-hydrogen-high", "gemini-4-hydrogen-xhigh"]);
        assert_eq!(
            select_variant("gemini-4-hydrogen", &sparse, EffortTier::Low).as_deref(),
            Some("gemini-4-hydrogen-high")
        );
        // 不是家族名、`sonar`、`tiered-*` 都不改写。
        assert_eq!(select_variant("gemini-4-hydrogen-sonar", &available, EffortTier::High), None);
        assert_eq!(select_variant("gemini-4-hydrogen-tiered-high", &available, EffortTier::High), None);
        assert_eq!(select_variant("claude-sonnet-4-6", &available, EffortTier::High), None);
    }

    #[test]
    fn family_rows_collapse_only_real_tier_variants() {
        let rows: Vec<Value> = [
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-xhigh",
            "gemini-4-hydrogen-sonar",
            "gemini-4-hydrogen-tiered-high",
            "gemini-4-hydrogen-tiered-xhigh",
            "gemini-3.8-flash-low",
            "gemini-3.8-flash-medium",
            "gemini-3.8-flash-high",
            "gemini-3.8-flash-tiered",
            "gpt-oss-120b-medium",
            "claude-sonnet-4-6",
        ]
        .iter()
        .map(|id| json!({"id": id, "name": id, "context_length": 1_000_000}))
        .collect();
        let collapsed: Vec<String> = collapse_family_rows(&rows)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            collapsed,
            vec![
                "gemini-4-hydrogen",
                "gemini-4-hydrogen-sonar",
                "gemini-4-hydrogen-tiered-high",
                "gemini-4-hydrogen-tiered-xhigh",
                "gemini-3.8-flash",
                "gemini-3.8-flash-tiered",
                "gpt-oss-120b",
                "claude-sonnet-4-6",
            ]
        );
    }

    #[test]
    fn cached_ids_skip_disabled_entries() {
        let raw = r#"[{"id":"a"},{"id":"b","disabled":true},{"id":""}]"#;
        assert_eq!(parse_cached_model_ids(Some(raw)), vec!["a".to_string()]);
        assert!(parse_cached_model_ids(None).is_empty());
        assert!(parse_cached_model_ids(Some("not json")).is_empty());
    }

    #[test]
    fn stripping_the_budget_keeps_other_thinking_options() {
        let mut body = json!({
            "generationConfig": {
                "thinkingConfig": {"thinkingBudget": 8192, "includeThoughts": true},
                "temperature": 0.2
            }
        });
        strip_thinking_budget(&mut body);
        assert!(body["generationConfig"]["thinkingConfig"]["thinkingBudget"].is_null());
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );

        let mut empty = json!({"generationConfig": {"thinkingConfig": {"thinkingBudget": 8192}}});
        strip_thinking_budget(&mut empty);
        assert!(empty["generationConfig"].get("thinkingConfig").is_none());
    }
}
