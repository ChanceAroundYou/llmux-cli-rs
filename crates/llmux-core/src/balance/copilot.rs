use super::*;

// ─── GitHub Copilot ──────────────────────────────────────────────────────────

pub(super) async fn fetch_copilot(token: &str) -> Result<Value> {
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
