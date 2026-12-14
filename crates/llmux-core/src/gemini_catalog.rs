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

/// 整个 Gemini 模型组对外只暴露这一个名字（llmux 自定的别名就叫它，
/// target 绑 `gemini-4`）；carbon/neon/hydrogen 三族只在内部按
/// effort 选。分组只在展示层折叠与请求层选择里认这个名字。
pub const UNIFIED_MODEL: &str = "gemini";

/// antigravity 账户内部的统一锚点模型：账户模型清单里没有这个裸名，
/// 它只存在于 llmux 自己的逻辑里（别名 `gemini` 的 target、请求层两个
/// 名字都认）。选族后实际发往上游的永远是三族的 effort 变体。
pub const UNIFIED_ANCHOR: &str = "gemini-4";

/// `gemini`（对外别名）与 `gemini-4`（内部锚点）是同一个统一模型的两个名字：
/// 请求层选族、输出钳制、bootstrap 三处都认这两个名字。
pub fn is_unified_model(model: &str) -> bool {
    model == UNIFIED_MODEL || model == UNIFIED_ANCHOR
}

/// 统一模型的思考预算分界（客户端 effort 档位）：
/// 无预算 / `none` / `low` → hydrogen，`medium`/`high` → neon，
/// `xhigh`/`max` → carbon。
///
/// 注意预算为 `None`（客户端没带思考预算）时统一模型落到 hydrogen，
/// 与单族家族名的默认 medium 刻意不同：单族保持「无预算走 medium 变体」，
/// 统一名是「无预算走最弱的一族」。effort 字符串先经
/// `thinking_budget_for_effort` 换成预算再进这里，口径只有这一处。
pub fn unified_family_from_budget(budget: Option<i64>) -> &'static str {
    match budget {
        None => "gemini-4-hydrogen",
        Some(b) if b <= 2_048 => "gemini-4-hydrogen",
        Some(b) if b <= 12_000 => "gemini-4-neon",
        Some(b) if b <= 24_000 => "gemini-4-neon",
        Some(_) => "gemini-4-carbon",
    }
}

/// 客户端 effort 字符串 → thinkingBudget（OpenAI 七档词表）。
/// `chat_to_gemini` 与统一模型的族选择共用这一份换算，避免两处口径漂移。
pub fn thinking_budget_for_effort(effort: &str) -> i64 {
    match effort {
        "none" => 0,
        "minimal" => 512,
        "low" => 1_024,
        "medium" => 8_192,
        "high" => 16_384,
        "xhigh" | "max" => 32_768,
        _ => 0,
    }
}

pub fn unified_family(tier: EffortTier) -> &'static str {
    unified_family_from_budget(Some(thinking_budget_for_effort(tier.as_str())))
}

/// 统一模型的输出钳制（见 [`UNIFIED_MAX_OUTPUT_TOKENS`]），三档共用同一值。

/// 上次任务实测（docs/gemini-cookie-proxy-verification.md §6f.4）：三档长输出
/// 都完整回到同一篇 8892 字符文本，本地 zexadev 记录里三族各有一条同形状的
/// 5000 output_tokens——那是样本最大值，不是上游硬上限；该文档没有给出
/// 按档不同的数值上限。按更弱的族钳制会把客户端合法的长输出静默砍短，
/// 而 `max_tokens.rs` 学到的上限机制对认不出的错误本就保持克制。所以三族
/// 共用同一钳制值：取实测样本能证明可完整返回的 5000，只在客户端写了
/// 更大的 maxOutputTokens 时才对它生效，不放大、不改写更小的请求值。
pub const UNIFIED_MAX_OUTPUT_TOKENS: i64 = 5_000;

/// 请求体里的 `generationConfig.thinkingConfig.thinkingBudget`。
pub fn thinking_budget(body: &Value) -> Option<i64> {
    body.pointer("/generationConfig/thinkingConfig/thinkingBudget")
        .and_then(Value::as_i64)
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
    let family = if is_unified_model(model) {
        unified_family(tier)
    } else {
        model
    };
    let mut by_tier: [Option<&str>; 4] = [None; 4];
    for id in ids {
        if let Some((fam, t)) = split_variant(id) {
            if fam == family {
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

/// `gemini-4-{carbon,neon,hydrogen}` 三族的家族名；统一名折叠只认这三族，
/// 其它家族（flash 等）保持各自折叠成自己的家族名。
const UNIFIED_FAMILIES: [&str; 3] = ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"];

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

    // 统一名：三族在清单里齐备时只留一行 `gemini`；任一族缺席就不合并，
    // 仍按各自家族折叠，避免用一个缺族的名字挡住可用的那些。
    let unified_present = UNIFIED_FAMILIES.iter().all(|f| families.contains_key(*f));

    let mut skip = vec![false; rows.len()];
    for (_, variant_idxs, base) in families.values() {
        for &i in variant_idxs {
            skip[i] = true;
        }
        if let Some(i) = base {
            skip[*i] = true;
        }
    }
    let mut emit_unified = false;
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if let Some((family, (_, variant_idxs, base))) =
            families.iter().find(|(_, (emit, _, _))| *emit == i)
        {
            if unified_present && UNIFIED_FAMILIES.contains(&family.as_str()) {
                if emit_unified {
                    continue;
                }
                emit_unified = true;
                // 三族里任一行当模板：取最大的 context_length，其余字段沿用它
                let mut template = rows[*variant_idxs.first().unwrap_or(&i)].clone();
                let mut context: Option<u64> = None;
                let mut any_enabled = false;
                for f in UNIFIED_FAMILIES {
                    let (_, member_idxs, member_base) = &families[f];
                    for &j in member_idxs.iter().chain(member_base.iter()) {
                        if let Some(ctx) = rows[j].get("context_length").and_then(Value::as_u64) {
                            context = Some(context.map_or(ctx, |c: u64| c.max(ctx)));
                        }
                        if rows[j].get("disabled").and_then(Value::as_bool) != Some(true) {
                            any_enabled = true;
                        }
                    }
                }
                if let Some(obj) = template.as_object_mut() {
                    obj.insert("id".to_string(), json!(UNIFIED_MODEL));
                    obj.insert("name".to_string(), json!(UNIFIED_MODEL));
                    if let Some(ctx) = context {
                        obj.insert("context_length".to_string(), json!(ctx));
                    }
                    if any_enabled {
                        obj.remove("disabled");
                    }
                }
                out.push(template);
                continue;
            }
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
    fn unified_model_selects_carbon_neon_hydrogen_by_effort() {
        let available = ids(&[
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-xhigh",
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-low",
            "gemini-4-carbon-medium",
            "gemini-4-carbon-high",
        ]);
        // none/low 与无预算 → hydrogen；medium/high → neon；
        // xhigh/max 预算 → carbon（carbon 没有 xhigh 变体时回落 high）。
        // 锚点名 gemini-4 与对外名 gemini 走同一选择。
        assert_eq!(
            select_variant(UNIFIED_MODEL, &available, EffortTier::Low).as_deref(),
            Some("gemini-4-hydrogen-low")
        );
        assert_eq!(
            select_variant(UNIFIED_MODEL, &available, EffortTier::Medium).as_deref(),
            Some("gemini-4-neon-medium")
        );
        assert_eq!(
            select_variant(UNIFIED_ANCHOR, &available, EffortTier::High).as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(
            select_variant(UNIFIED_ANCHOR, &available, EffortTier::XHigh).as_deref(),
            Some("gemini-4-carbon-high")
        );
        assert_eq!(
            select_variant(UNIFIED_MODEL, &available, EffortTier::High).as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(
            select_variant(UNIFIED_MODEL, &available, EffortTier::XHigh).as_deref(),
            Some("gemini-4-carbon-high")
        );
        // 显式家族名行为不变（旧别名照常）。
        assert_eq!(
            select_variant("gemini-4-neon", &available, EffortTier::Low).as_deref(),
            Some("gemini-4-neon-low")
        );
    }

    #[test]
    fn unified_model_family_rows_collapse_to_one_name() {
        let rows: Vec<Value> = [
            "gemini-4-hydrogen-low",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-xhigh",
            "gemini-4-hydrogen-sonar",
            "gemini-4-neon-low",
            "gemini-4-neon-high",
            "gemini-4-carbon-medium",
            "gemini-4-carbon-high",
            "gemini-3.8-flash-low",
            "gemini-3.8-flash-medium",
        ]
        .iter()
        .map(|id| json!({"id": id, "name": id, "context_length": 1_000_000}))
        .collect();
        let collapsed: Vec<String> = collapse_family_rows(&rows)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        // 三族齐备 → 只剩一行 gemini；sonar 与其它家族各自保留。
        assert_eq!(collapsed.len(), 3);
        assert!(collapsed.contains(&"gemini".to_string()));
        assert!(collapsed.contains(&"gemini-4-hydrogen-sonar".to_string()));
        assert!(collapsed.contains(&"gemini-3.8-flash".to_string()));
        assert!(!collapsed.iter().any(|id| id.contains("-low") || id.contains("-medium")));

        // 任一族缺席 → 不合并，老的各自家族折叠照常。
        let partial: Vec<Value> = ["gemini-4-neon-low", "gemini-4-neon-high"]
            .iter()
            .map(|id| json!({"id": id, "name": id}))
            .collect();
        let collapsed: Vec<String> = collapse_family_rows(&partial)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(collapsed, vec!["gemini-4-neon"]);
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
