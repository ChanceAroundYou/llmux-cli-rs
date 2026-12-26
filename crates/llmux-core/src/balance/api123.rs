use super::*;

// ─── Api123 (api123go.com) ───────────────────────────────────────────────────

pub(super) async fn fetch_api123(key: &str, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("api123go.com") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api123go.com".into());
    let url = format!("{}/v1/usage", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", key.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    // 非 2xx 也是 JSON（401 API_KEY_REQUIRED / Cloudflare 错误页都有 body），照常解析会得到
    // 「窗口为空但 ok:true」的假余额 —— 用户看到的就是一个没有数字的卡片，看不出失败。
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("API Key 无效或已过期（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string())));
    }
    Ok(api123_result(&v))
}

fn api123_next_midnight_cst_ms() -> Option<u64> {
    let off = ::time::UtcOffset::from_hms(8, 0, 0).ok()?;
    let now = ::time::OffsetDateTime::now_utc().to_offset(off);
    let today = ::time::Date::from_calendar_date(now.year(), now.month(), now.day()).ok()?;
    let tomorrow = today + ::time::Duration::days(1);
    let odt = tomorrow.with_time(::time::Time::MIDNIGHT).assume_offset(off);
    Some((odt.unix_timestamp() as u64) * 1000)
}

/// Pure: build api123 balance result from `GET /v1/usage` payload. Exposed for contract tests.
pub fn api123_result(v: &Value) -> Value {
    let plan_name = v
        .get("planName")
        .and_then(Value::as_str)
        .unwrap_or("api123")
        .to_string();
    let sub = v.get("subscription");
    let daily_limit = sub
        .and_then(|s| s.get("daily_limit_usd"))
        .and_then(Value::as_f64);
    let daily_usage = sub
        .and_then(|s| s.get("daily_usage_usd"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let weekly_limit = sub
        .and_then(|s| s.get("weekly_limit_usd"))
        .and_then(Value::as_f64);
    let weekly_usage = sub
        .and_then(|s| s.get("weekly_usage_usd"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let expires_at = sub
        .and_then(|s| s.get("expires_at"))
        .and_then(Value::as_str);
    let weekly_start = sub
        .and_then(|s| s.get("weekly_window_start"))
        .and_then(Value::as_str);

    let expires_ms = expires_at.and_then(parse_rfc3339_ms);
    let weekly_start_ms = weekly_start.and_then(parse_rfc3339_ms);

    struct Win {
        label: &'static str,
        remaining: f64,
        reset_ms: Option<u64>,
        exceeded: bool,
        measured: bool,
    }
    let mut wins: Vec<Win> = Vec::new();
    if let Some(limit) = daily_limit {
        if limit > 0.0 {
            let remaining = ((1.0 - daily_usage / limit) * 100.0).clamp(0.0, 100.0);
            let exceeded = remaining <= 0.5;
            let reset_ms = api123_next_midnight_cst_ms();
            wins.push(Win {
                label: "每日",
                remaining,
                measured: v["subscription"]["daily_usage_usd"].is_number(),
                reset_ms,
                exceeded,
            });
        }
    }
    if let Some(limit) = weekly_limit {
        if limit > 0.0 {
            let remaining = ((1.0 - weekly_usage / limit) * 100.0).clamp(0.0, 100.0);
            let exceeded = remaining <= 0.5;
            let reset_ms = weekly_start_ms
                .map(|ms| ms + 7 * 24 * 3600 * 1000);
            wins.push(Win {
                label: "本周",
                measured: v["subscription"]["weekly_usage_usd"].is_number(),
                remaining,
                reset_ms,
                exceeded,
            });
        }
    }
    wins.sort_by_key(|w| match w.label {
        "每日" => 0,
        "本周" => 1,
        _ => 2,
    });

    let mut windows_json: Vec<Value> = Vec::new();
    for w in &wins {
        let mut obj = json!({ "label": w.label, "percent": w.remaining });
        if w.measured { obj["quota_scope"] = json!("account"); }
        if let Some(ms) = w.reset_ms.or(expires_ms) {
            obj["resets_at"] = json!(ms);
            if w.reset_ms.is_none() { obj["time_kind"] = json!("expiry"); }
        }
        if w.exceeded {
            obj["exceeded"] = json!(true);
        }
        windows_json.push(obj);
    }

    let detail = if let Some(ms) = expires_ms {
        format!("{} · 过期于 {}", plan_name, format_abs_ms(ms))
    } else {
        plan_name.clone()
    };
    let summary = if wins.is_empty() {
        detail.clone()
    } else {
        wins.iter()
            .map(|w| format!("{} {:.0}%", w.label, w.remaining))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    ok_result("api123", summary, detail, json!(windows_json), json!([]))
}
