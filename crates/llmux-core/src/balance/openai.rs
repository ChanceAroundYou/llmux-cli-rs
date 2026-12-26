use super::*;

// ─── OpenAI API 用量（组织成本 / 旧版额度）───────────────────────────────────
// 管理员 Key（sk-admin-…）走 /v1/organization/costs + /v1/organization/usage/completions；
// 普通 Key 回落到 /v1/dashboard/billing/credit_grants。

pub(super) async fn fetch_openai(credential: &str, endpoints: &[String]) -> Result<Value> {
    let key = credential.trim();
    if key.is_empty() {
        return Err(anyhow!("未配置凭据：OpenAI 需要组织管理员 API Key（sk-admin-…）或普通 API Key"));
    }
    let bearer = key
        .strip_prefix("Bearer ")
        .or_else(|| key.strip_prefix("bearer "))
        .unwrap_or(key)
        .trim()
        .to_string();
    // 自建/代理网关优先，否则官方。
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            let host = u.host_str()?;
            if host.contains("openai.com") || host.contains("chatgpt.com") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api.openai.com".into());

    // 近 30 天，按天分桶（bucket_width=1d）。limit=31 是上游单页上限。
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let start_ms = now_ms - 30 * 24 * 3600 * 1000;
    let start = start_ms / 1000;
    let end = now_ms / 1000;

    let costs_url = format!(
        "{}/v1/organization/costs?start_time={}&end_time={}&bucket_width=1d&limit=31&group_by=line_item",
        base.trim_end_matches('/'),
        start,
        end
    );
    let usage_url = format!(
        "{}/v1/organization/usage/completions?start_time={}&end_time={}&bucket_width=1d&limit=31&group_by=model",
        base.trim_end_matches('/'),
        start,
        end
    );

    // 先试管理员接口（organization/costs）。401/403 落到旧版余额。
    let costs = get_json(
        &costs_url,
        &[
            ("authorization", format!("Bearer {bearer}")),
            ("accept", "application/json".into()),
        ],
    )
    .await;
    match costs {
        Ok((status, v)) if status.is_success() => {
            let usage = get_json(
                &usage_url,
                &[
                    ("authorization", format!("Bearer {bearer}")),
                    ("accept", "application/json".into()),
                ],
            )
            .await;
            let usage_json = usage.ok().map(|(_, v)| v);
            Ok(openai_result(&v, usage_json.as_ref(), start_ms as u64, now_ms as u64))
        }
        Ok((status, _v)) if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN => {
            // 管理员接口不可用 → 旧版额度（普通 Key 也能查）
            match fetch_openai_credit_grants(&base, &bearer).await {
                Ok(v) => Ok(openai_result(&v, None, start_ms as u64, now_ms as u64)),
                Err(_) => Err(anyhow!(
                    "OpenAI 拒绝了该 Key（HTTP {}）：组织成本接口需要管理员 Key（sk-admin-…），\
                     普通 Key 只能查旧版额度，两个接口都不可用",
                    status.as_u16()
                )),
            }
        }
        Ok((status, v)) => Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&v.to_string()))),
        Err(e) => Err(e),
    }
}

/// 旧版额度：`/v1/dashboard/billing/credit_grants`（total_granted/total_used/total_available/grants）
pub(super) async fn fetch_openai_credit_grants(base: &str, bearer: &str) -> Result<Value> {
    let url = format!("{}/v1/dashboard/billing/credit_grants", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {bearer}")),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if !status.is_success() {
        return Err(anyhow!("credit_grants HTTP {}", status.as_u16()));
    }
    Ok(v)
}

/// Pure: build the OpenAI API-usage result. Exposed for contract tests.
///
/// `costs` 是 `/v1/organization/costs` 的 data[]（每天一笔 `results[]`，
/// 每项 `amount.value` + `line_item`）；`usage` 是 `/v1/organization/usage/completions`
/// 的 data[]（同分桶，`results[]` 带 token 数）。任一为 None 就是走了旧版额度
/// 分支：payload 里直接是 `total_granted/total_used/total_available`。
///
/// 展示口径用「近 30 天累计」而不是「本月」—— 与 llmux 既有的本日/本月/累计
/// 行文一致，且 bucket 边界由上游给，不必自己算月初。
pub fn openai_result(costs: &Value, usage: Option<&Value>, start_ms: u64, end_ms: u64) -> Value {
    // 旧版额度分支：payload 直接是 credit_grants 本体
    let is_credit_grants = costs.get("total_granted").is_some()
        || costs.get("total_used").is_some()
        || costs.get("total_available").is_some();
    if is_credit_grants {
        let granted = costs.get("total_granted").and_then(Value::as_f64).unwrap_or(0.0);
        let used = costs.get("total_used").and_then(Value::as_f64).unwrap_or(0.0);
        let available = costs.get("total_available").and_then(Value::as_f64).unwrap_or(0.0);
        let percent_remaining = if granted > 0.0 {
            ((available / granted) * 100.0).clamp(0.0, 100.0)
        } else if available > 0.0 {
            100.0
        } else {
            0.0
        };
        // grants[].expires_at 是 unix 秒；取最近一个未来到期日作重置点
        let resets_at = costs
            .get("grants")
            .and_then(|g| g.get("data"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g.get("expires_at").and_then(Value::as_i64))
                    .filter(|s| *s > 0 && (*s as u64) * 1000 > end_ms)
                    .map(|s| (s as u64) * 1000)
                    .min()
            })
            .flatten();
        let windows = match resets_at {
            Some(ms) => json!([{
                "label": "API 额度",
                "percent": percent_remaining,
                "exceeded": percent_remaining <= 0.5,
                "resets_at": ms,
            }]),
            None => json!([{
                "label": "API 额度",
                "percent": percent_remaining,
                "exceeded": percent_remaining <= 0.5,
            }]),
        };
        return ok_result(
            "openai",
            format!("${:.2}", available),
            format!("已用 ${:.2} / 共 ${:.2}", used, granted),
            windows,
            json!([
                {"label": "可用额度", "value": format!("{:.2} USD", available)},
                {"label": "累计消费", "value": format!("{:.2} USD", used)},
                {"label": "总授予", "value": format!("{:.2} USD", granted)},
            ]),
        );
    }

    // ─── 管理员分支：按天聚合 costs + usage ───
    fn day_totals(buckets: &Value) -> Vec<(u64, u64, f64)> {
        // 返回 (start_ms, end_ms, total)
        let mut out: Vec<(u64, u64, f64)> = Vec::new();
        let Some(arr) = buckets.get("data").and_then(Value::as_array) else { return out };
        for b in arr {
            let start_s = b.get("start_time").and_then(Value::as_i64).unwrap_or(0);
            let end_s = b.get("end_time").and_then(Value::as_i64).unwrap_or(0);
            if start_s <= 0 {
                continue;
            }
            let total: f64 = b
                .get("results")
                .and_then(Value::as_array)
                .map(|rs| {
                    rs.iter()
                        .map(|r| {
                            r.get("amount")
                                .and_then(|a| a.get("value"))
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0)
                        })
                        .sum()
                })
                .unwrap_or(0.0);
            out.push((start_s as u64 * 1000, end_s as u64 * 1000, total));
        }
        out.sort_by_key(|d| d.0);
        out
    }

    let cost_days = day_totals(costs);
    let today_total = cost_days
        .last()
        .map(|(s, e, t)| {
            let _ = s;
            if *e >= end_ms {
                (*t).max(0.0)
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);
    // 窗口内累计（前端按 30 天拉的区间，start_ms 起）
    // 负零要 clamp：`format!("${:.2}", -0.0)` 会打出「$-0.00」（浮点 -0.0 无法避免，
    // 上游金额是整数所以默认就是 0，但防御性 clamp 一行搞定）。
    let window_total: f64 = cost_days
        .iter()
        .filter(|(s, _, _)| *s >= start_ms)
        .map(|(_, _, t)| *t)
        .sum::<f64>()
        .max(0.0);

    // token / 请求数来自 usage/completions（可选）
    let mut tokens: i64 = 0;
    let mut requests: i64 = 0;
    if let Some(u) = usage {
        if let Some(arr) = u.get("data").and_then(Value::as_array) {
            for b in arr {
                let Some(results) = b.get("results").and_then(Value::as_array) else { continue };
                for r in results {
                    let input = r.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let cached = r.get("input_cached_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let output = r.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let audio_in = r.get("input_audio_tokens").and_then(Value::as_i64).unwrap_or(0);
                    let audio_out = r.get("output_audio_tokens").and_then(Value::as_i64).unwrap_or(0);
                    tokens += input + cached + output + audio_in + audio_out;
                    requests += r.get("num_model_requests").and_then(Value::as_i64).unwrap_or(0);
                }
            }
        }
    }

    let mut rows = vec![
        json!({"label": "今日消费", "value": format!("${:.2}", today_total)}),
        json!({"label": "近30天累计", "value": format!("${:.2}", window_total)}),
    ];
    if tokens > 0 {
        rows.push(json!({"label": "近30天 Tokens", "value": tokens.to_string()}));
        rows.push(json!({"label": "近30天请求数", "value": requests.to_string()}));
    }

    // 管理员接口没有「剩余比例」语义：给一个占位 window（percent=100），
    // UI 只把它当进度条画。真正信息量在 rows。
    let windows = json!([{
        "label": "近30天",
        "percent": if window_total > 0.0 { 100.0 } else { 0.0 },
    }]);

    ok_result(
        "openai",
        format!("30天 ${:.2}", window_total),
        format!("今日 ${:.2}", today_total),
        windows,
        json!(rows),
    )
}
