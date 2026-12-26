use super::*;

// ─── ChatGPT 订阅用量（ChatGPT Plus / Codex 配额）────────────────────────────
// GET https://chatgpt.com/backend-api/wham/usage
// 凭据两路：Codex OAuth JWT（`~/.codex/auth.json` 的 tokens.access_token）走
// Bearer + `ChatGPT-Account-Id`；网页登录 Cookie 整串走 Cookie 头。
// 响应语义与 llmux 的 `percent` 相反：`used_percent` 是**已用**比例。

pub(super) async fn fetch_chatgpt(credential: &str, endpoints: &[String]) -> Result<Value> {
    let raw = credential.trim();
    if raw.is_empty() {
        return Err(anyhow!("未配置凭据：ChatGPT 需要 Codex OAuth access_token 或网页登录 Cookie"));
    }
    // 自定义 base（自建网关）优先，否则官方域名。
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            let host = u.host_str()?;
            if host.contains("chatgpt.com") || host.contains("openai.com") {
                Some(format!("{}://{}", u.scheme(), host))
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://chatgpt.com".into());
    let url = format!("{}/backend-api/wham/usage", base.trim_end_matches('/'));

    let cred = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim()
        .to_string();
    let mut headers: Vec<(String, String)> = vec![
        ("accept".to_string(), "application/json".to_string()),
        ("accept-language".to_string(), "en-US,en;q=0.9".to_string()),
        ("user-agent".to_string(), "CodexBar".to_string()),
    ];
    if looks_like_jwt(&cred) {
        // OAuth JWT：当 Bearer 用，并尽量带上 ChatGPT-Account-Id
        headers.push(("authorization".to_string(), format!("Bearer {cred}")));
        if let Some(account_id) = jwt_chatgpt_account_id(&cred) {
            headers.push(("chatgpt-account-id".to_string(), account_id));
        }
    } else {
        // 网页登录 Cookie 整串：同一条既当 Cookie 又当 Bearer ——
        // 有的部署校验 Bearer、有的只认 Cookie，两边都带上最省事。
        headers.push(("cookie".to_string(), cred.clone()));
        headers.push(("authorization".to_string(), format!("Bearer {cred}")));
    }

    let (status, v) = get_json(
        &url,
        &headers.iter().map(|(k, v)| (k.as_str(), v.clone())).collect::<Vec<_>>(),
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "ChatGPT 拒绝了该凭据（HTTP {}）：token 过期或 Cookie 已失效，请重新复制",
            status.as_u16()
        ));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string())));
    }
    Ok(chatgpt_result(&v))
}

// 每组独立判断：明确时长优先，否则只有两个有效用量时才按位置区分。
fn chatgpt_windows(limit: &Value, group: Option<&str>) -> Vec<Value> {
    let mut windows = Vec::new();
    for (index, key) in ["primary_window", "secondary_window"].iter().enumerate() {
        let w = &limit[*key];
        let Some(used) = w["used_percent"].as_f64() else { continue };
        let phase = match w["limit_window_seconds"].as_u64() {
            Some(18000) => "5小时".to_string(),
            Some(604800) => "本周".to_string(),
            Some(86400) => "每日".to_string(),
            Some(seconds) if seconds > 0 => format!("{seconds}秒"),
            _ if index == 0 && limit["secondary_window"]["used_percent"].is_number() => "5小时".to_string(),
            _ => "本周".to_string(),
        };
        let label = match group {
            Some(name) => format!("{name} · {phase}"),
            None => phase,
        };
        let remaining = 100.0 - used.clamp(0.0, 100.0);
        let mut item = json!({"label": label, "percent": remaining, "exceeded": remaining <= 0.5});
        item["quota_scope"] = json!(if group.is_some() { "model" } else { "account" });
        if let Some(name) = group { item["quota_model"] = json!(name); }
        if let Some(ms) = w["reset_at"].as_u64().and_then(|s| s.checked_mul(1000)).filter(|ms| *ms > 0) {
            item["resets_at"] = json!(ms);
        }
        windows.push(item);
    }
    windows
}

/// Pure: build the ChatGPT subscription-usage result from the `wham/usage`
/// payload. Exposed for contract tests.
///
/// `windows[].percent` 存**剩余**比例 —— llmux 的约定与上游 `used_percent` 相反，
/// 这里做 `100 - used_percent` 换算；`resets_at` 是**秒**，乘 1000 转毫秒。
pub fn chatgpt_result(v: &Value) -> Value {
    let plan = v
        .get("plan_type")
        .and_then(Value::as_str)
        .unwrap_or("ChatGPT")
        .to_string();
    let credits = v.get("credits");
    let mut windows_json = chatgpt_windows(&v["rate_limit"], None);
    let describe = |w: &Value| format!("{}余 {}%", w["label"].as_str().unwrap_or_default(),
        w["percent"].as_f64().unwrap_or_default().round());
    let summary = windows_json.first().map(|w| format!("{plan} {}", describe(w))).unwrap_or(plan);
    let detail = windows_json.last().map(describe).unwrap_or_else(|| "订阅配额".to_string());
    for extra in v["additional_rate_limits"].as_array().into_iter().flatten() {
        let name = extra["limit_name"].as_str().filter(|s| !s.is_empty())
            .or_else(|| extra["metered_feature"].as_str()).unwrap_or("额外限额");
        let mut extra_windows = chatgpt_windows(&extra["rate_limit"], Some(name));
        if name == "额外限额" {
            for w in &mut extra_windows { w["quota_model"] = Value::Null; }
        }
        windows_json.extend(extra_windows);
    }

    // rows：额度余额（credits）+ 各窗口的重置时间
    let mut rows: Vec<Value> = Vec::new();
    if let Some(c) = credits {
        let unlimited = c.get("unlimited").and_then(Value::as_bool).unwrap_or(false);
        let has = c.get("has_credits").and_then(Value::as_bool).unwrap_or(false);
        match (unlimited, c.get("balance").and_then(Value::as_f64)) {
            (true, _) => rows.push(json!({"label": "额度", "value": "无限"})),
            (false, Some(bal)) if has => rows.push(json!({"label": "额度余额", "value": format!("${:.2}", bal)})),
            _ => {}
        }
    }

    ok_result("chatgpt", summary, detail, json!(windows_json), json!(rows))
}
