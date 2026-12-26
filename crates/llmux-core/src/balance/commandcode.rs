use super::*;

// ─── CommandCode ─────────────────────────────────────────────────────────────

/// CommandCode plan catalog: planId → monthly credit allowance (USD).
/// `/internal/billing/credits` exposes only the *remaining* `monthlyCredits`;
/// the plan total is published on the pricing page (CodexBar parity).
fn commandcode_plan_total(plan_id: &str) -> Option<f64> {
    match plan_id.trim().to_lowercase().as_str() {
        "individual-go" => Some(10.0),
        "individual-goat" => Some(70.0),
        "individual-pro" => Some(30.0),
        "individual-pro-v1" => Some(80.0),
        "individual-max" => Some(150.0),
        "individual-ultra" => Some(300.0),
        _ => None,
    }
}

pub(super) async fn fetch_commandcode(cookie_header: &str) -> Result<Value> {
    // 实测：只有编码态的 __Secure-commandcode_prod_.session_token 能通过鉴权；
    // 解码后的 '+' 值或裸 value 全部 401。归一化：裸值自动补前缀，含 '=' 则原样发送。
    let cookie = normalize_credential_for_kind(BalanceKind::CommandCode, cookie_header);
    let ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
    let headers = [
        ("cookie", cookie.clone()),
        (
            "accept",
            "application/json, text/plain, */*".to_string(),
        ),
        ("origin", "https://commandcode.ai".into()),
        ("referer", "https://commandcode.ai/".into()),
        ("accept-language", "en-US,en;q=0.9".into()),
        ("user-agent", ua.to_string()),
    ];

    let (st, credits) = get_json("https://api.commandcode.ai/internal/billing/credits", &headers)
        .await?;
    if st == reqwest::StatusCode::UNAUTHORIZED || st == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Cookie 无效或已过期"));
    }
    if !st.is_success() {
        return Err(anyhow!("HTTP {}", st.as_u16()));
    }
    // 订阅过期时间（无耗尽时展示）+ 计划总额（本月窗口计算用）
    let mut expiry_ms: Option<u64> = None;
    let mut expiry_raw: Option<String> = None;
    let mut plan_total: Option<f64> = None;
    if let Ok((st, sub)) = get_json("https://api.commandcode.ai/internal/billing/subscriptions", &headers).await {
        if st.is_success() {
            if let Some(d) = sub.get("data") {
                if let Some(s) = d.get("currentPeriodEnd").and_then(Value::as_str) {
                    expiry_raw = Some(s.to_string());
                    expiry_ms = parse_rfc3339_ms(s);
                }
                plan_total = d.get("planId").and_then(Value::as_str).and_then(commandcode_plan_total);
            }
        }
    }

    Ok(commandcode_result(&credits, plan_total, expiry_ms, expiry_raw))
}

/// Pure: build the CommandCode balance result from the credits payload + plan
/// info. Exposed for contract tests; the HTTP layer is exercised in production
/// (CodexBar parity: `/credits` monthlyCredits is REMAINING USD, plan total
/// comes from the plan catalog keyed by planId).
pub fn commandcode_result(
    credits: &Value,
    plan_total: Option<f64>,
    expiry_ms: Option<u64>,
    expiry_raw: Option<String>,
) -> Value {
    let Some(c) = credits.get("credits") else {
        return err_result("commandcode", "响应缺少 credits 对象");
    };

    // 收集窗口为剩余百分比（remaining%），保留 resetAt/exceeded 供过期/重置二选一
    struct Win { label: &'static str, remaining: f64, reset_ms: Option<u64>, exceeded: bool }
    let mut wins: Vec<Win> = Vec::new();
    if let Some(wl) = credits.get("windowLimits").or_else(|| c.get("windowLimits")) {
        for (key, label) in [("fiveHour", "5小时"), ("weekly", "本周"), ("monthly", "本月")] {
            let Some(w) = wl.get(key) else { continue };
            let Some(cap) = w["cap"].as_f64().filter(|v| *v > 0.0) else { continue };
            let exceeded = w["exceeded"].as_bool().unwrap_or(false);
            let remaining = if exceeded { 0.0 } else if let Some(used) = w["used"].as_f64() {
                ((cap - used) / cap * 100.0).clamp(0.0, 100.0)
            } else { continue };
            let reset_ms = w["resetAt"].as_u64().or_else(|| w["resetAt"].as_str()?.parse().ok()).filter(|v| *v > 0);
            wins.push(Win { label, remaining, reset_ms, exceeded });
        }
    }
    // A reported monthly window takes precedence over the plan catalog estimate.
    if !wins.iter().any(|w| w.label == "本月") {
        if let (Some(total), Some(rem)) = (plan_total.filter(|v| *v > 0.0), c["monthlyCredits"].as_f64()) {
            let remaining = (rem / total * 100.0).clamp(0.0, 100.0);
            wins.push(Win { label: "本月", remaining, reset_ms: None, exceeded: false });
        }
    }
    let expiry_ms = expiry_ms.or_else(|| expiry_raw.as_deref().and_then(parse_rfc3339_ms));
    wins.sort_by_key(|w| match w.label { "5小时" => 0, "本周" => 1, "本月" => 2, _ => 3 });

    // 将 wins 转为前端 windows（percent=剩余%，resets_at=到期/重置 ms）
    let mut windows_json: Vec<Value> = Vec::new();
    for w in &wins {
        let mut obj = json!({ "label": w.label, "percent": w.remaining });
        obj["quota_scope"] = json!("account");
        if let Some(ms) = w.reset_ms.or(expiry_ms) {
            obj["resets_at"] = json!(ms);
            if w.reset_ms.is_none() { obj["time_kind"] = json!("expiry"); }
        }
        if w.exceeded || w.remaining <= 0.5 { obj["exceeded"] = json!(true); }
        windows_json.push(obj);
    }

    // 过期/重置二选一：有耗尽→取耗尽窗口中最晚的 reset（最晚可恢复时间），精确到时分；无耗尽→订阅过期
    let exhausted: Vec<&Win> = wins.iter().filter(|w| w.exceeded || w.remaining <= 0.5).collect();
    let (detail, summary_time) = if !exhausted.is_empty() {
        let latest = exhausted.iter().filter_map(|w| w.reset_ms).max();
        if let Some(ms) = latest {
            (format!("重置于 {}", format_abs_ms(ms)), Some(ms))
        } else if let Some(ms) = expiry_ms {
            (format!("过期于 {}", format_abs_ms(ms)), Some(ms))
        } else {
            ("有窗口已耗尽".to_string(), None)
        }
    } else if let Some(ms) = expiry_ms {
        (format!("过期于 {}", format_abs_ms(ms)), Some(ms))
    } else if let Some(s) = expiry_raw {
        (format!("过期于 {s}"), None)
    } else {
        ("CommandCode 订阅用量".to_string(), None)
    };

    // B: 折叠态隐藏时间 — summary 仅保留百分比，不拼「| 时间」（时间仅展开态按窗口独立展示）
    let summary = {
        let parts: Vec<String> = wins.iter().map(|w| format!("{} {:.0}%", w.label, w.remaining)).collect();
        if parts.is_empty() { detail.clone() } else { parts.join(" · ") }
    };
    let _ = summary_time; // 保留 detail 的时间语义，summary 不再携带

    ok_result("commandcode", summary, detail, json!(windows_json), json!([]))
}
