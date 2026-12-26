use super::*;

/// 预付费 USD 钱包（无订阅窗口），`GET /v1/billing/me/balance` 用账户自己的
/// `sk-teamo-…` key 直接鉴权 —— 不需要 cookie，所以走 `balance_uses_api_key` 的
/// 「cookie 为空 → 用 key」分支即可，无需特判。
pub(super) async fn fetch_teamorouter(key: &str, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("teamorouter.cn") {
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://api.teamorouter.cn".into());
    let url = format!("{}/v1/billing/me/balance", base.trim_end_matches('/'));
    let (status, v) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", key.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("API Key 无效或已过期（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!(
            "HTTP {}: {}",
            status.as_u16(),
            truncate_for_err(&v.to_string())
        ));
    }
    Ok(teamorouter_result(&v))
}

/// Pure: build the TeamoRouter balance result from the `GET /v1/billing/me/balance`
/// payload. Exposed for contract tests.
///
/// 金额字段同时有字符串（`available_balance`）与数值（`availableBalance`）两种形态，
/// 数值优先、字符串兜底 —— 字符串兜底是为了防上游某天只回其中一种。
pub fn teamorouter_result(v: &Value) -> Value {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = v.get("message").and_then(Value::as_str).unwrap_or("未知错误");
            return err_result("teamorouter", &format!("上游返回 code={code}: {msg}"));
        }
    }
    let data = match v.get("data") {
        Some(d) => d,
        None => return err_result("teamorouter", "响应缺少 data"),
    };

    let num = |camel: &str, snake: &str| -> Option<f64> {
        data.get(camel).and_then(Value::as_f64).or_else(|| {
            data.get(snake)
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse::<f64>().ok())
        })
    };

    let Some(available) = num("availableBalance", "available_balance") else {
        return err_result("teamorouter", "缺少 available_balance");
    };
    let frozen = num("frozenBalance", "frozen_balance").unwrap_or(0.0);
    let spent = num("lifetimeSpent", "lifetime_spent").unwrap_or(0.0);
    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("USD");

    let rows = vec![
        json!({"label": "可用余额", "value": format!("{:.2} {currency}", available)}),
        json!({"label": "冻结", "value": format!("{:.2} {currency}", frozen)}),
        json!({"label": "累计消费", "value": format!("{:.2} {currency}", spent)}),
    ];
    ok_result(
        "teamorouter",
        format!("${available:.2}"),
        format!("累计消费 ${spent:.2}"),
        json!([]),
        json!(rows),
    )
}
