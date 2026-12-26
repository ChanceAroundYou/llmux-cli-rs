use super::*;

// ─── OpenCode ────────────────────────────────────────────────────────────────

const OC_WORKSPACES_ID: &str =
    "def39973159c7f0483d8793a822b8dbb10d067e12c65455fcb4608459ba0234f";
const OC_SUBSCRIPTION_ID: &str =
    "7abeebee372f304e050aaaf92be863f4a86490e382f8c79db68fd94040d691b4";
const OC_BILLING_ID: &str =
    "c83b78a614689c38ebee981f9b39a8b377716db85c1fd7dbab604adc02d3313d";

pub(super) async fn fetch_opencode_by_cookie(cookie_header: &str, kind: BalanceKind) -> Result<Value> {
    let label = kind.as_str();
    let cookie = normalize_credential_for_kind(kind, cookie_header);
    let ws_text = oc_server_get(OC_WORKSPACES_ID, None, "https://opencode.ai", &cookie).await?;
    let ws_ids = oc_extract_wrk_ids(&ws_text);
    if ws_ids.is_empty() {
        return Err(anyhow!("未找到 workspace（Cookie 可能已过期）"));
    }
    for ws_id in &ws_ids {
        let referer = format!("https://opencode.ai/workspace/{ws_id}");
        let sub_text = match oc_server_get(OC_SUBSCRIPTION_ID, Some(ws_id), &referer, &cookie).await {
            Ok(t) => t,
            Err(_) => continue,
        };
        let is_goat = matches!(kind, BalanceKind::OpenCodeGo);
        if let Some(mut v) = if is_goat { oc_parse_subscription_goat(&sub_text) } else { oc_parse_subscription(&sub_text) } {
            // Go 订阅缺「本月」窗口时，兜底拉 /workspace/<id>/go 页面再扫一遍
            //（CodexBar 的 Go 主源即该页面内嵌的订阅负载）。
            if is_goat && !oc_has_window(&v, "本月") {
                if let Some(page) = oc_go_page(ws_id, &cookie).await {
                    if let Some(pv) = oc_parse_subscription_goat(&page) {
                        if oc_has_window(&pv, "本月") {
                            v = pv;
                        }
                    }
                }
            }
            if label != "opencode" {
                if let Some(o) = v.get_mut("provider") { *o = json!(label); }
            }
            return Ok(v);
        }
        // 订阅解析失败 → 回落 billing（zen 钱包 / lite 判定）。此前仅在 null/非订阅形态才尝试，
        // 导致部分 zen 账号返回空订阅对象时直接报错、看不到余额。
        if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, Some(ws_id), &referer, &cookie).await {
            if is_goat {
                if bill_text.contains("liteSubscriptionID") || bill_text.contains("\"lite\"") {
                    return Ok(ok_result(label, "Go Lite".into(), "Go Lite 订阅（按量计费，暂无窗口）".into(), json!([]), json!([])));
                }
            } else {
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if bill_text.contains("liteSubscriptionID") {
                    if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                        return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                    }
                    return Ok(ok_result(label, "Lite".into(), "Lite 订阅（按量计费，暂无窗口）".into(), json!([]), json!([])));
                }
                // billing 无 lite 标记但仍可能只有余额（不同 paywall 形态），最后兜底
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result(label, format!("${:.2}", balance), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
            }
        }
    }
    Err(anyhow!("无法解析 OpenCode 用量（订阅与 billing 均未命中）"))
}

pub(super) async fn fetch_opencode_zen(cookie_header: &str) -> Result<Value> {
    let cookie = normalize_credential_for_kind(BalanceKind::OpenCodeZen, cookie_header);
    let ws_text = oc_server_get(OC_WORKSPACES_ID, None, "https://opencode.ai", &cookie).await?;
    let ws_ids = oc_extract_wrk_ids(&ws_text);
    // account 类型主体（你的 zen 43）走 def399 会返回
    //   Error: actor of type "account" is not associated with a workspace
    // 此时 wrk 无法枚举，但带显式 wrk 调 billing 仍通（已用 wrk_01M0CGBGSXAT94WA535V81XARC 现场验证 balance:0）。
    // 对该形态回退到：先尝试 workspace 页面 HTML 内联 billing，再用已知候选 wrk 直调 _server billing。
    if ws_ids.is_empty() {
        // 1) 尝试从 workspace 页面 HTML 直接提取余额（/workspace/<wrk> 内联 _$HY.r["billing.get[\"wrk_...\"]"]）
        //    候选 wrk 先从常见入口探测
        let candidates_from_html = {
            let mut cands = Vec::new();
            // 已验证的 wrk（你的 zen 43），作为兜底候选
            cands.push("wrk_01M0CGBGSXAT94WA535V81XARC".to_string());
            cands
        };
        for cand in &candidates_from_html {
            let ws = cand.trim_start_matches("wrk_").to_string();
            let ws_full = format!("wrk_{ws}");
            // 尝试 HTML 内联 billing
            if let Some(html) = oc_workspace_html(&ws_full, &cookie).await {
                if let Some(balance) = oc_parse_billing_balance(&html)
                    .or_else(|| oc_parse_billing_balance_loose(&html))
                    .or_else(|| oc_parse_wallet_balance_any(&html))
                {
                    return Ok(ok_result(
                        "opencode-zen",
                        format!("${balance:.2}"),
                        "Pay-as-you-go 钱包".into(),
                        json!([]),
                        json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                    ));
                }
                // HTML 未命中则尝试 _server billing 带参
                let referer = format!("https://opencode.ai/workspace/{ws_full}");
                if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, Some(&ws_full), &referer, &cookie).await {
                    if let Some(balance) = oc_parse_billing_balance(&bill_text)
                        .or_else(|| oc_parse_billing_balance_loose(&bill_text))
                        .or_else(|| oc_parse_wallet_balance_any(&bill_text))
                    {
                        return Ok(ok_result(
                            "opencode-zen",
                            format!("${balance:.2}"),
                            "Pay-as-you-go 钱包".into(),
                            json!([]),
                            json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                        ));
                    }
                }
            }
        }
        // 2) 最后尝试不带 ws 的 global billing（钱包-only 账号）
        if let Ok(bill_text) = oc_server_get(OC_BILLING_ID, None, "https://opencode.ai", &cookie).await {
            if let Some(balance) = oc_parse_billing_balance(&bill_text)
                .or_else(|| oc_parse_billing_balance_loose(&bill_text))
                .or_else(|| oc_parse_wallet_balance_any(&bill_text))
            {
                return Ok(ok_result(
                    "opencode-zen",
                    format!("${balance:.2}"),
                    "Pay-as-you-go 钱包".into(),
                    json!([]),
                    json!([{"label": "钱包余额", "value": format!("${balance:.2}")}]),
                ));
            }
        }
        return Err(anyhow!("未找到 workspace（Cookie 可能已过期）"));
    }
    let mut last_err: Option<String> = None;
    for ws_id in &ws_ids {
        let referer = format!("https://opencode.ai/workspace/{ws_id}");
        match oc_server_get(OC_BILLING_ID, Some(ws_id), &referer, &cookie).await {
            Ok(bill_text) => {
                if let Some(balance) = oc_parse_billing_balance(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if let Some(balance) = oc_parse_billing_balance_loose(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                if let Some(balance) = oc_parse_wallet_balance_any(&bill_text) {
                    return Ok(ok_result("opencode-zen", format!("${balance:.2}"), "Pay-as-you-go 钱包".into(), json!([]), json!([{"label": "钱包余额", "value": format!("${balance:.2}")}])));
                }
                last_err = Some(truncate_for_err(&bill_text));
            }
            Err(e) => { last_err = Some(e.to_string()); }
        }
    }
    if let Some(sample) = last_err {
        return Err(anyhow!("无法解析 Zen 钱包余额（billing 未命中，末次样本: {}）", sample.chars().take(80).collect::<String>()));
    }
    Err(anyhow!("无法解析 Zen 钱包余额（billing 未命中）"))
}

async fn oc_workspace_html(ws_id: &str, cookie: &str) -> Option<String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert("user-agent".to_string(), "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string());
    headers.insert("accept".to_string(), "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string());
    let req = crate::adapters::ProviderRequest { method: "GET".to_string(), url: format!("https://opencode.ai/workspace/{ws_id}"), headers, body: Value::Null, /* 余额查询不是推理请求，不带 reasoning_effort。 */ effort: Default::default(), max_tokens: Default::default(), first_byte_timeout_secs: None, upstream_model: None };
    let resp = tokio::time::timeout(PROBE_TIMEOUT, crate::adapters::execute_provider_request(&req)).await.ok()?.ok()?;
    if !resp.status().is_success() { return None; }
    resp.text().await.ok()
}

pub(super) async fn fetch_opencode_go_api(api_key: &str) -> Result<Value> {    let key = api_key.trim();
    if key.is_empty() {
        return Err(anyhow!("缺少 Go API Key"));
    }
    let headers = [
        ("authorization", format!("Bearer {key}")),
        ("accept", "text/javascript, application/json;q=0.9, */*;q=0.8".to_string()),
        ("user-agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string()),
    ];
    let url = "https://opencode.ai/zen/go/v1/usage";
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(PROBE_TIMEOUT, crate::adapters::execute_provider_request(&req))
        .await
        .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Go API Key 无效或已过期"));
    }
    if !status.is_success() {
        return Err(anyhow!("Go API HTTP {}: {}", status.as_u16(), truncate_for_err(&text)));
    }
    if let Some(mut v) = oc_parse_subscription_goat(&text) {
        if let Some(o) = v.get_mut("provider") { *o = json!("opencode-go"); }
        return Ok(v);
    }
    // Loose scan fallback already inside oc_parse_subscription
    Err(anyhow!("无法解析 Go API 用量（返回非订阅形态）: {}", truncate_for_err(&text)))
}

async fn oc_server_get(
    server_id: &str,
    ws_id: Option<&str>,
    referer: &str,
    cookie: &str,
) -> Result<String> {
    let mut url = format!("https://opencode.ai/_server?id={server_id}");
    if let Some(ws) = ws_id {
        // args is a JSON-encoded array, URL-encoded into the query string.
        let args = json!([ws]).to_string();
        url.push_str("&args=");
        url.push_str(&urlencoding_escape(&args));
    }
    let instance = format!("server-fn:{}", uuid::Uuid::new_v4());
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert("x-server-id".to_string(), server_id.to_string());
    headers.insert("x-server-instance".to_string(), instance);
    headers.insert("user-agent".to_string(), "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string());
    headers.insert("origin".to_string(), "https://opencode.ai".to_string());
    headers.insert("referer".to_string(), referer.to_string());
    headers.insert("accept".to_string(), "text/javascript, application/json;q=0.9, */*;q=0.8".to_string());
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url,
        headers,
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .map_err(|_| anyhow!("timeout"))??;
    let status = resp.status();
    let text = resp.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("Cookie 无效或已过期"));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}",
            status.as_u16(),
            truncate_for_err(&text)));
    }
    Ok(text)
}

pub(super) fn truncate_for_err(s: &str) -> String {
    s.chars().take(120).collect()
}

/// Does the result carry a window with the given label?
fn oc_has_window(v: &Value, label: &str) -> bool {
    v.get("windows")
        .and_then(|w| w.as_array())
        .map(|ws| {
            ws.iter()
                .any(|w| w.get("label").and_then(|l| l.as_str()) == Some(label))
        })
        .unwrap_or(false)
}

/// Fetch the workspace /go dashboard page; its inline payload carries the full
/// usage object (rolling/weekly/monthly + renewal) even when the `_server`
/// subscription RPC answered with a slimmer object.
async fn oc_go_page(ws_id: &str, cookie: &str) -> Option<String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("cookie".to_string(), cookie.to_string());
    headers.insert(
        "user-agent".to_string(),
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36".to_string(),
    );
    headers.insert(
        "accept".to_string(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
    );
    let req = crate::adapters::ProviderRequest {
        method: "GET".to_string(),
        url: format!("https://opencode.ai/workspace/{ws_id}/go"),
        headers,
        body: Value::Null,
        // 余额查询不是推理请求，不带 reasoning_effort。
        effort: Default::default(),
        max_tokens: Default::default(),
        first_byte_timeout_secs: None,
        upstream_model: None,
    };
    let resp = tokio::time::timeout(
        PROBE_TIMEOUT,
        crate::adapters::execute_provider_request(&req),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

/// Minimal percent-encoding for query param values (RFC 3986 unreserved kept).
fn urlencoding_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Extract `wrk_<alnum>` tokens without pulling in a regex crate.
fn oc_extract_wrk_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(pos) = text[i..].find("wrk_") {
        let start = i + pos;
        let mut end = start + 4;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric()) {
            end += 1;
        }
        if end > start + 4 {
            out.push(text[start..end].to_string());
        }
        i = (start + 4).max(i + 4);
    }
    out
}

/// Detect the seeded-null payload shape `…["server-fn:<uuid>"]=[],null)`.
#[allow(dead_code)]
fn oc_is_null_payload(text: &str) -> bool {
    let t = text.trim();
    t.eq_ignore_ascii_case("null")
        || t.ends_with("=[],null)")
        || serde_json::from_str::<Value>(t).map(|v| v.is_null()).unwrap_or(false)
}

#[allow(dead_code)]
fn oc_looks_like_subscription(text: &str) -> bool {
    text.contains("rollingUsage") || text.contains("rolling_usage") || text.contains("rolling")
}

/// Parse rolling/weekly usage windows out of the subscription payload. Tries
/// strict JSON walking first, then a loose text scan (CodexBar parity).
/// Returns remaining% (100 - used) with resets_at, matching Go spec.
pub fn oc_parse_subscription(text: &str) -> Option<Value> {
    oc_parse_subscription_inner(text, false)
}

pub fn oc_parse_subscription_goat(text: &str) -> Option<Value> {
    oc_parse_subscription_inner(text, true)
}

fn oc_parse_subscription_inner(text: &str, goat: bool) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        let mut found = oc_find_windows(&v, 0, !goat).unwrap_or_default();
        if goat && found.is_empty() {
            found.weekly = v.get("usage").and_then(|u| oc_parse_window(u, false));
        }
        if goat || !found.is_empty() {
            return oc_build_windows_value(goat, found, oc_find_renewal_ms(&v));
        }
    }

    // Loose fallback: scan raw text for rollingUsage/weeklyUsage/monthlyUsage + renewal.
    let rolling = oc_scan_window_full(text, "rollingUsage").or_else(|| oc_scan_window_full(text, "rolling"));
    let weekly = oc_scan_window_full(text, "weeklyUsage").or_else(|| oc_scan_window_full(text, "weekly"));
    let monthly = oc_scan_window_full(text, "monthlyUsage").or_else(|| oc_scan_window_full(text, "monthly"));
    oc_build_windows_value(goat, OcWindows { rolling, weekly, monthly, ..Default::default() }, oc_scan_renewal_ms(text))
}

/// Go 按实际存在的周期显示剩余；普通 OpenCode 保持双窗口已用比例。
fn oc_build_windows_value(
    goat: bool,
    found: OcWindows,
    renewal_ms: Option<u64>,
) -> Option<Value> {
    let OcWindows { rolling, weekly, monthly, hours } = found;
    let now_ms = now_ms_u64() as u64;
    if goat {
        let mk = |obj: &Value, label: &str| -> Value {
            let raw = obj["percent"].as_f64().unwrap_or(0.0);
            let pct = (100.0 - raw).clamp(0.0, 100.0);
            // Prefer absolute resets_at (wall-clock) if present; otherwise derive from resets_in_sec.
            // Never fabricate now_ms when neither exists — leave resets_at absent to avoid "query time".
            let resets_at_opt = window_reset_ms(obj, now_ms);
            let mut j = json!({ "label": label, "percent": pct, "quota_scope": "account" });
            if let Some(ms) = resets_at_opt { j["resets_at"] = json!(ms); }
            if pct <= 0.5 { j["exceeded"] = json!(true); }
            j
        };
        let mut wins = Vec::new();
        let mut push = |w: &Value, label: &str, period: &str| {
            let mut item = mk(w, label);
            item["period"] = json!(period);
            wins.push(item);
        };
        if let Some(w) = rolling { push(&w, "5小时", "five_hour"); }
        for (n, w) in hours { push(&w, &format!("{n}小时"), "custom"); }
        if let Some(w) = weekly { push(&w, "本周", "weekly"); }
        if let Some(w) = monthly { push(&w, "本月", "monthly"); }
        if wins.is_empty() { return None; }
        let win_json = json!(wins);

        // 过期/重置二选一：有耗尽 → 取耗尽窗口中最晚的 reset；无耗尽 → 订阅续期时间
        let (detail, time) = match win_json
            .as_array()
            .unwrap()
            .iter()
            .filter(|w| w["exceeded"].as_bool().unwrap_or(false))
            .filter_map(|w| w["resets_at"].as_u64())
            .max()
        {
            Some(ms) => (format!("重置于 {}", format_abs_ms(ms)), Some(ms)),
            None => match renewal_ms {
                Some(ms) => (format!("过期于 {}", format_abs_ms(ms)), Some(ms)),
                None => ("Go 订阅用量".to_string(), None),
            },
        };
        // B: collapsed summary must not carry any time — only percentages (time lives per-window in expanded view)
        let parts = win_json
            .as_array()
            .unwrap()
            .iter()
            .map(|w| {
                format!(
                    "{} {:.0}%",
                    w["label"].as_str().unwrap_or("?"),
                    w["percent"].as_f64().unwrap_or(0.0)
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let summary = parts;
        let _ = time; // detail still carries the resets/expiry sentence for fallback; time not appended to summary
        Some(ok_result("opencode-go", summary, detail, win_json, json!([])))
    } else {
        let (rolling, weekly) = (rolling?, weekly?);
        // 非 goat 订阅同样只在有真实时间时才带 resets_at，避免全部等于查询时刻
        let mk = |obj: &Value, label: &str| -> Value {
            let resets_at_opt = window_reset_ms(obj, now_ms);
            let mut j = json!({ "label": label, "percent": obj["percent"], "quota_scope": "account" });
            if let Some(ms) = resets_at_opt { j["resets_at"] = json!(ms); }
            j
        };
        let r_pct = rolling["percent"].as_f64().unwrap_or(0.0);
        let w_pct = weekly["percent"].as_f64().unwrap_or(0.0);
        let detail = match renewal_ms {
            Some(ms) => format!("续期于 {}", format_abs_ms(ms)),
            None => "订阅用量".to_string(),
        };
        Some(ok_result(
            "opencode",
            format!("滚动已用 {:.0}% · 本周已用 {:.0}%", r_pct, w_pct),
            detail,
            json!([mk(&rolling, "滚动已用"), mk(&weekly, "本周已用")]),
            json!([]),
        ))
    }
}

#[derive(Default)]
struct OcWindows {
    rolling: Option<Value>,
    weekly: Option<Value>,
    monthly: Option<Value>,
    hours: std::collections::BTreeMap<u32, Value>,
}

impl OcWindows {
    fn is_empty(&self) -> bool {
        self.rolling.is_none() && self.weekly.is_none() && self.monthly.is_none() && self.hours.is_empty()
    }
}

fn oc_hours(key: &str) -> Option<u32> {
    let key = key.strip_suffix("usage").unwrap_or(key).trim_end_matches('_');
    let digits = key.strip_suffix("hours").or_else(|| key.strip_suffix("hour"))
        .or_else(|| key.strip_suffix('h'))?;
    digits.trim_end_matches('_').parse().ok().filter(|n| *n > 0)
}

/// 只取同一对象中的周期，不把不同订阅拼在一起。普通 OpenCode 支持小数比例，Go 始终是百分数。
fn oc_find_windows(v: &Value, depth: usize, scale_fractions: bool) -> Option<OcWindows> {
    if depth > 6 { return None; }
    let descend = |child: &Value| oc_find_windows(child, depth + 1, scale_fractions);
    match v {
        Value::Object(map) => {
            let mut found = OcWindows::default();
            for (key, val) in map {
                if !val.is_object() { continue; }
                let key = key.to_ascii_lowercase();
                let hours = oc_hours(&key);
                let parse = || oc_parse_window(val, scale_fractions);
                if key.contains("rolling") || hours == Some(5) || key == "hourly" {
                    found.rolling = found.rolling.or_else(parse);
                } else if key.contains("week") {
                    found.weekly = found.weekly.or_else(parse);
                } else if key.contains("month") {
                    found.monthly = found.monthly.or_else(parse);
                } else if !scale_fractions {
                    if let Some(n) = hours {
                        if let Some(w) = parse() { found.hours.insert(n, w); }
                    }
                }
            }
            if (scale_fractions && found.rolling.is_some() && found.weekly.is_some())
                || (!scale_fractions && !found.is_empty()) {
                return Some(found);
            }
            map.values().find_map(descend)
        }
        Value::Array(items) => items.iter().find_map(descend),
        _ => None,
    }
}

/// Percent/reset keys accepted inside a window object (CodexBar's flexible lists).
fn oc_parse_window(obj: &Value, scale_fractions: bool) -> Option<Value> {
    const PERCENT_KEYS: &[&str] = &[
        "usagePercent", "usedPercent", "percentUsed", "percent",
        "usage_percent", "used_percent", "utilization", "utilizationPercent",
        "utilization_percent", "usage",
    ];
    const RESET_KEYS: &[&str] = &[
        "resetInSec", "resetInSeconds", "resetSeconds", "reset_sec",
        "reset_in_sec", "resetsInSec", "resetsInSeconds", "resetIn", "resetSec",
    ];
    // Absolute timestamp keys — Go payload uses per-window wall-clock times
    // (e.g. resetsAt / resetAt as RFC3339 or epoch ms), not relative seconds.
    const ABS_RESET_KEYS: &[&str] = &[
        "resetsAt", "resetAt", "resets_at", "reset_at",
        "resetsAtMs", "resetAtMs", "expiresAt", "expireAt",
        "expires_at", "expire_at", "resetTime", "resetsTime",
    ];

    let mut percent = PERCENT_KEYS.iter().find_map(|k| obj.get(*k)?.as_f64());
    let direct_percent = percent.is_some();
    if percent.is_none() {
        let used = ["used", "consumed", "count"]
            .iter()
            .find_map(|k| obj.get(*k)?.as_f64());
        let limit = ["limit", "total", "quota", "max", "cap"]
            .iter()
            .find_map(|k| obj.get(*k)?.as_f64());
        if let (Some(u), Some(l)) = (used, limit) {
            if l > 0.0 {
                percent = Some(u / l * 100.0);
            }
        }
    }
    let mut p = percent?;
    // Direct percents may arrive as fractions (opencode payloads only — see
    // oc_find_windows; goat/Go payloads are percent-scale and must not be scaled).
    if scale_fractions && direct_percent && p <= 1.0 && p >= 0.0 {
        p *= 100.0;
    }
    // Prefer absolute wall-clock time if present; fall back to relative seconds.
    if let Some(ms) = ABS_RESET_KEYS.iter().find_map(|k| obj.get(*k).and_then(parse_time_val)) {
        return Some(json!({"percent": p.clamp(0.0, 100.0), "resets_at": ms}));
    }
    let resets_in_sec = RESET_KEYS
        .iter()
        .find_map(|k| obj.get(*k)?.as_u64())
        .unwrap_or(0);
    Some(json!({"percent": p.clamp(0.0, 100.0), "resets_in_sec": resets_in_sec}))
}

/// Loose scan: find `marker … usagePercent : N` (+ optional `resetInSec : N`)
/// within a bounded char window. Returns a parsed window object.
fn oc_scan_window_full(text: &str, marker: &str) -> Option<Value> {
    let pos = text.find(marker)?;
    let rest = &text[pos + marker.len()..];
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\"' || c == '\'' || c == ':');
    if !rest.starts_with('{') { return None; }
    let end = rest.find('}')?;
    let window = &rest[..end];
    let ppos = window.find("usagePercent")?;
    let tail = &window[ppos + "usagePercent".len()..];
    let tail = tail.trim_start_matches([' ', ':']);
    let end = tail
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(tail.len());
    let pct = tail[..end].parse::<f64>().ok()?;
    let reset = window
        .find("resetInSec")
        .map(|rpos| {
            let rtail = window[rpos + "resetInSec".len()..].trim_start_matches([' ', ':']);
            let rend = rtail.find(|c: char| !c.is_ascii_digit()).unwrap_or(rtail.len());
            rtail[..rend].parse::<u64>().unwrap_or(0)
        })
        .unwrap_or(0);
    Some(json!({ "percent": pct, "resets_in_sec": reset }))
}

/// Subscription renewal / period-end keys, in preference order (CodexBar parity).
const RENEWAL_KEYS: &[&str] = &["renewAt", "renew_at", "currentPeriodEnd", "billingPeriodEnd"];

/// Loose text scan for the renewal timestamp in JSON or SolidStart
/// `key:$R[n]="…"` payload shapes.
fn oc_scan_renewal_ms(text: &str) -> Option<u64> {
    for key in RENEWAL_KEYS {
        let mut pos = 0;
        while let Some(rel) = text[pos..].find(key) {
            pos += rel + key.len();
            let mut tail = text[pos..].trim_start();
            tail = tail.trim_start_matches([':', ' ']);
            if tail.starts_with("$R[") {
                if let Some(eq) = tail.find('=') {
                    tail = tail[eq + 1..].trim_start();
                }
            }
            let tail = tail.trim_start_matches('"');
            let end = tail
                .find(|c: char| {
                    !(c.is_ascii_digit() || matches!(c, 'T' | ':' | 'Z' | '.' | '-' | '+'))
                })
                .unwrap_or(tail.len());
            let raw = tail[..end].trim_end_matches('"');
            if raw.is_empty() {
                continue;
            }
            if let Some(n) = raw.parse::<u64>().ok() {
                return Some(if n > 1_000_000_000_000 { n } else { n * 1000 });
            }
            if let Some(ms) = parse_rfc3339_ms(raw) {
                return Some(ms);
            }
        }
    }
    None
}

/// Deep-walk collection for the renewal timestamp; the shallowest match wins.
fn oc_find_renewal_ms(v: &Value) -> Option<u64> {
    let mut best: Option<(usize, u64)> = None;
    oc_collect_renewal(v, 0, &mut best);
    best.map(|(_, ms)| ms)
}

fn oc_collect_renewal(v: &Value, depth: usize, best: &mut Option<(usize, u64)>) {
    if depth > 8 {
        return;
    }
    if let Some((bd, _)) = *best {
        if depth > bd {
            return;
        }
    }
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if RENEWAL_KEYS.iter().any(|kk| kk == k) {
                    if let Some(ms) = parse_time_val(val) {
                        let replace = match *best {
                            Some((bd, _)) => bd > depth,
                            None => true,
                        };
                        if replace {
                            *best = Some((depth, ms));
                        }
                    }
                }
            }
            for val in map.values() {
                oc_collect_renewal(val, depth + 1, best);
            }
        }
        Value::Array(items) => {
            for item in items {
                oc_collect_renewal(item, depth + 1, best);
            }
        }
        _ => {}
    }
}

/// RFC3339 string or epoch seconds/milliseconds → epoch milliseconds.
pub fn oc_parse_billing_balance(text: &str) -> Option<f64> {
    if let Some(v) = oc_unwrap_payload(text) {
        if let Some(raw) = oc_find_billing_balance(&v) { return Some(raw / 100_000_000.0); }
    }
    let v = serde_json::from_str::<Value>(text).ok()?;
    let raw = oc_find_billing_balance(&v)?;
    Some(raw / 100_000_000.0)
}

pub fn oc_parse_billing_balance_loose(text: &str) -> Option<f64> {
    if let Some(pos) = text.find("customerID") {
        if let Some(bal_pos) = text[pos..].find("\"balance\"").or_else(|| text[pos..].find("balance")) {
            let tail = &text[pos + bal_pos..];
            if let Some(colon) = tail.find(':') {
                let t = tail[colon + 1..].trim_start();
                let end = t.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E')).unwrap_or(t.len());
                if end > 0 {
                    if let Ok(raw) = t[..end].parse::<f64>() {
                        return Some(raw / 100_000_000.0);
                    }
                }
            }
        }
    }
    // Fallback: any balance in text (wallet-only or JS wrapper with new Date)
    oc_scan_balance_any_text(text)
}

fn oc_unwrap_payload(text: &str) -> Option<Value> {
    // SolidStart: ;0x...;((self.$R...["server-fn:..."]=[],($R=>$R[0]={customerID...,balance:0,new Date(...)}))
    // The payload contains `new Date(...)` which is not valid JSON — unwrap will fail for Date payloads.
    // In that case return None and let the loose text scan handle it (balance:0 is valid).
    // Prefer the object after `$R[0]=` / `=>$R[0]=`
    for needle in ["$R[0]=", "=>$R[0]="] {
        if let Some(pos) = text.find(needle) {
            let after = text[pos + needle.len()..].trim_start();
            if let Some(p) = after.find(|c| c == '{' || c == '[') {
                if let Some(v) = extract_balanced_json(&after[p..]) {
                    return Some(v);
                }
            }
        }
    }
    if let Some(anchor) = text.find("server-fn") {
        let after = &text[anchor..];
        if let Some(rel) = after.find("]=") {
            let cand = after[rel + 2..].trim_start();
            if let Some(p) = cand.find(|c| c == '[' || c == '{') {
                if let Some(v) = extract_balanced_json(&cand[p..]) {
                    if !(v.is_array() && v.as_array().map(|a| a.is_empty()).unwrap_or(false)) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn extract_balanced_json(s: &str) -> Option<Value> {
    let bytes = s.as_bytes();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut end: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if esc { esc = false; continue; }
        if in_str {
            if b == b'\\' { esc = true; } else if b == b'"' { in_str = false; }
            continue;
        }
        if b == b'"' { in_str = true; continue; }
        if b == b'[' || b == b'{' { depth += 1; }
        else if b == b']' || b == b'}' { depth -= 1; if depth == 0 { end = Some(i + 1); break; } }
    }
    let e = end?;
    serde_json::from_str::<Value>(&s[..e]).ok()
}

pub fn oc_scan_balance_any_text(text: &str) -> Option<f64> {
    let mut pos = 0usize;
    let mut best: Option<f64> = None;
    let mut found_zero = false;
    while let Some(idx) = text[pos..].find("balance") {
        let abs = pos + idx + 7;
        if abs >= text.len() { break; }
        let tail = &text[abs..];
        let Some(colon) = tail.find(':') else { pos = abs; continue; };
        let after = tail[colon+1..].trim_start_matches(|c: char| c==' '||c=='"'||c=='\''||c=='=');
        let end = after.find(|c: char| !(c.is_ascii_digit() || c=='.' || c=='-' || c=='e' || c=='E')).unwrap_or(after.len());
        if end==0 { pos = abs; continue; }
        if let Ok(num) = after[..end].parse::<f64>() {
            if num.abs() < 1e-9 { found_zero = true; }
            if best.map_or(true, |b| num.abs() > b.abs()) { best = Some(num); }
        }
        pos = abs;
        if pos >= text.len() { break; }
    }
    if let Some(n) = best { Some(if n.abs() > 100_000.0 { n/100_000_000.0 } else { n }) }
    else if found_zero { Some(0.0) }
    else { None }
}

fn oc_find_balance_any(v: &Value) -> Option<f64> {
    match v {
        Value::Object(map) => {
            if let Some(b) = map.get("balance").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("amount").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("walletBalance").and_then(Value::as_f64) { return Some(b); }
            if let Some(b) = map.get("wallet_balance").and_then(Value::as_f64) { return Some(b); }
            map.values().find_map(oc_find_balance_any)
        }
        Value::Array(items) => items.iter().find_map(oc_find_balance_any),
        _ => None,
    }
}

fn oc_parse_wallet_balance_any(text: &str) -> Option<f64> {
    if let Some(v) = oc_unwrap_payload(text) {
        if let Some(raw) = oc_find_balance_any(&v) {
            return Some(if raw.abs() > 100_000.0 { raw / 100_000_000.0 } else { raw });
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(raw) = oc_find_balance_any(&v) {
            return Some(if raw.abs() > 100_000.0 { raw / 100_000_000.0 } else { raw });
        }
    }
    oc_scan_balance_any_text(text)
}

/// Find `{customerID: "<non-empty>", balance: <num>}` anywhere in the tree.
fn oc_find_billing_balance(v: &Value) -> Option<f64> {
    match v {
        Value::Object(map) => {
            if let Some(cid) = map.get("customerID").and_then(Value::as_str) {
                if !cid.is_empty() {
                    if let Some(b) = map.get("balance").and_then(Value::as_f64) {
                        return Some(b);
                    }
                }
            }
            map.values().find_map(oc_find_billing_balance)
        }
        Value::Array(items) => items.iter().find_map(oc_find_billing_balance),
        _ => None,
    }
}


fn window_reset_ms(obj: &Value, now_ms: u64) -> Option<u64> {
    obj.get("resets_at")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f < u64::MAX as f64).map(|f| f as u64)))
        .filter(|v| *v > 0)
        .or_else(|| obj.get("resets_in_sec").and_then(Value::as_u64)
            .filter(|s| *s > 0)
            .and_then(|s| s.checked_mul(1000))
            .and_then(|ms| now_ms.checked_add(ms)))
}
