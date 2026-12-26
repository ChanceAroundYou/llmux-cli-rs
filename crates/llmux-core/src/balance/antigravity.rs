use super::*;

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
pub(super) async fn fetch_antigravity(credential: &str) -> Result<Value> {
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

pub(super) fn antigravity_window_label(bucket: &Value) -> String {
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
        "本周".to_string()
    } else if matches!(window.as_str(), "5h" | "5_hour" | "five_hour") || display.to_lowercase().starts_with("five hour") {
        "5小时".to_string()
    } else if !display.is_empty() {
        display.to_string()
    } else {
        "额度".to_string()
    }
}

pub(super) fn parse_antigravity_quota(v: &Value) -> Result<Value> {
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
            let Some(frac) = bucket["remainingFraction"].as_f64()
                .filter(|f| (0.0..=1.0).contains(f)) else { continue };
            let pct = (frac * 1000.0).round() / 10.0;
            let window_label = antigravity_window_label(bucket);
            let label = format!("{group_name} · {window_label}");
            let mut w = json!({
                "label": label,
                "percent": pct,
                "exceeded": frac <= 0.0,
            });
            // Never infer membership from a display name or rounded percentage.
            w["remaining_percent"] = json!(frac * 100.0);
            let reset = bucket.get("resetTime").and_then(parse_time_val);
            if bucket.get("resetTime").is_none() || reset.is_some() {
                if let Some(id) = bucket.get("modelId") {
                    if id.as_str().is_some_and(|s| !s.is_empty()) {
                        w["quota_scope"] = json!("model");
                        w["quota_model"] = id.clone();
                    }
                } else if let Some(ids) = bucket.get("modelIds").or_else(|| group.get("modelIds"))
                    .and_then(Value::as_array).filter(|ids| !ids.is_empty() && ids.iter().all(|id| id.as_str().is_some_and(|s| !s.is_empty()))) {
                    w["quota_scope"] = json!("group");
                    w["quota_models"] = json!(ids);
                }
            }
            if let Some(ms) = reset {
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
        "模型组共享额度".to_string(),
        Value::Array(windows),
        Value::Array(rows),
    ))
}
