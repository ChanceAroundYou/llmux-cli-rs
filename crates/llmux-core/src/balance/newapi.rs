use super::*;

// ─── New API / 驭风 ─────────────────────────────────────────────────────────

// Contract boundary (checked against QuantumNous/new-api public source,
// 2026-11-08: controller/user.go, controller/token.go, middleware/auth.go,
// router/api-router.go). That proves upstream's shape at that commit, not any
// particular deployment's version or customization. Update this single
// contract and its synthetic fixtures rather than trying multiple endpoints.
const NEWAPI_TOKEN_USAGE_PATH: &str = "/api/usage/token/";
const NEWAPI_WALLET_PATH: &str = "/api/user/self";
const NEWAPI_STATUS_PATH: &str = "/api/status";

/// Fetch the wallet/money conversion factor from the public status endpoint.
///
/// `GET /api/status` is public — no credential required — and carries
/// `data.quota_per_unit`. It is the upstream's own factor (`quota / unit` is
/// the USD figure its front end shows), so it is the only source we convert
/// from. Returns None whenever the endpoint is unreachable or the factor is
/// missing/invalid: the balance then stays in raw quota instead of guessing a
/// unit. The credential is never sent to this endpoint.
pub(super) async fn fetch_newapi_quota_unit(base: &str) -> Option<f64> {
    let url = format!("{base}{NEWAPI_STATUS_PATH}");
    let (status, payload) = get_json(&url, &[("Accept", "application/json".into())])
        .await
        .ok()?;
    if !status.is_success() {
        return None;
    }
    newapi_data(&payload)
        .ok()
        .and_then(|data| newapi_num(data, "quota_per_unit"))
        .filter(|n| *n > 0.0)
}

/// Derive the New API deployment base from an account endpoint.
///
/// Account endpoints point at the OpenAI-compatible surface: the deployment
/// root, a `/v1` suffix, or a full `/v1/...` path. New API's management routes
/// live at the deployment root, so strip only that API surface and keep any
/// deployment sub-path in front of it (`https://host/newapi/v1` →
/// `https://host/newapi`). Anything else is a hard error — never fall back to
/// a hard-coded host.
pub fn newapi_base_url(endpoint: &str) -> Result<String> {
    let url = url::Url::parse(endpoint).map_err(|e| anyhow!("无效的 New API 地址: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!("New API 地址必须是 http(s)"));
    }
    let mut path = url.path().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/completions", "/messages", "/responses", "/embeddings", "/models"] {
        if let Some(rest) = path.strip_suffix(suffix) {
            path = rest.to_string();
            break;
        }
    }
    if path == "/v1" {
        path.clear();
    } else if let Some(rest) = path.strip_suffix("/v1") {
        path = rest.to_string();
    }
    Ok(format!("{}{}", url.origin().ascii_serialization(), path))
}

pub(super) async fn fetch_newapi(credential: &str, use_api_key: bool, endpoints: &[String]) -> Result<Value> {
    let base = endpoints
        .iter()
        .filter_map(|endpoint| newapi_base_url(endpoint).ok())
        .next()
        .ok_or_else(|| anyhow!("无法从账户端点确定 New API 地址"))?;
    let path = if use_api_key {
        NEWAPI_TOKEN_USAGE_PATH
    } else {
        NEWAPI_WALLET_PATH
    };
    let url = format!("{base}{path}");
    let (status, payload) = get_json(
        &url,
        &[
            ("authorization", format!("Bearer {}", credential.trim())),
            ("accept", "application/json".into()),
        ],
    )
    .await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("New API 凭据无效或无权限（HTTP {}）", status.as_u16()));
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {}: {}", status.as_u16(), truncate_for_err(&payload.to_string())));
    }
    match path {
        NEWAPI_TOKEN_USAGE_PATH => {
            let mut parsed = newapi_token_result(&payload);
            if let Some(unit) = fetch_newapi_quota_unit(&base).await {
                parsed["quota_per_unit"] = json!(unit);
                parsed = newapi_token_result(&with_unit(&payload, unit));
            }
            Ok(parsed)
        }
        _ => {
            let mut parsed = newapi_wallet_result(&payload);
            if let Some(unit) = fetch_newapi_quota_unit(&base).await {
                parsed["quota_per_unit"] = json!(unit);
                parsed = newapi_wallet_result_with_unit(&with_unit(&payload, unit));
            }
            Ok(parsed)
        }
    }
}

/// Return a copy of `payload` with the conversion factor attached at the top
/// level, the shape the `*_with_unit` parsers read. The original response is
/// never mutated (parsers take `&Value`).
fn with_unit(payload: &Value, unit: f64) -> Value {
    let mut copy = payload.clone();
    if let Some(object) = copy.as_object_mut() {
        object.insert("quota_per_unit".to_string(), json!(unit));
    }
    copy
}

fn newapi_num(v: &Value, key: &str) -> Option<f64> {
    v.get(key)
        .and_then(Value::as_f64)
        .or_else(|| v.get(key).and_then(Value::as_str).and_then(|s| s.trim().parse().ok()))
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)
}

/// Accept the successful envelope of either New API handler: `/api/user/self`
/// answers `{"success": true, ...}` while `/api/usage/token/` answers
/// `{"code": true, ...}`. An explicit `false` on either flag is a failure.
fn newapi_data(v: &Value) -> Result<&Value> {
    if v.get("code").and_then(Value::as_bool) == Some(false)
        || v.get("success").and_then(Value::as_bool) == Some(false)
    {
        return Err(anyhow!("上游返回失败"));
    }
    if v.get("success").and_then(Value::as_bool) != Some(true)
        && v.get("code").and_then(Value::as_bool) != Some(true)
    {
        return Err(anyhow!("响应缺少成功标记"));
    }
    v.get("data").ok_or_else(|| anyhow!("响应缺少 data"))
}

/// Extract a wallet-balance `quota_per_unit` attached to an upstream response.
///
/// `GET /api/user/self` does not carry the factor, but the public
/// `GET /api/status` response does as `data.quota_per_unit` (no auth needed).
/// The caller in `fetch_newapi` attaches it as a top-level key before parsing,
/// so a response that already carries one — or a synthetic fixture — parses
/// the same way. Only a finite positive number counts; anything else leaves
/// the raw quota unconverted instead of guessing a unit.
pub fn newapi_wallet_result_with_unit(v: &Value) -> Value {
    let data = match newapi_data(v) {
        Ok(data) => data,
        Err(e) => return err_result("newapi", &e.to_string()),
    };
    let Some(quota) = newapi_num(data, "quota") else {
        return err_result("newapi", "缺少有效 quota");
    };
    let Some(used) = newapi_num(data, "used_quota") else {
        return err_result("newapi", "缺少有效 used_quota");
    };
    // New API's user quota is remaining; used_quota is cumulative, not a deduction.
    let rows = json!([
        {"label": "可用 quota", "value": format_quota(quota)},
        {"label": "累计已用 quota", "value": format_quota(used)},
    ]);
    let unit = v
        .get("quota_per_unit")
        .and_then(Value::as_f64)
        .filter(|n: &f64| n.is_finite() && *n > 0.0);
    match unit {
        Some(unit) => ok_result(
            "newapi",
            format!("${:.2}", quota / unit),
            format!("钱包余额：{:.0} quota ÷ quota_per_unit={unit}", quota),
            json!([]),
            rows,
        ),
        None => ok_result(
            "newapi",
            format_quota(quota),
            "钱包余额（未取到 QuotaPerUnit，显示原始 quota）".to_string(),
            json!([]),
            rows,
        ),
    }
}

/// Parse the user-level wallet/quota response without assuming a currency unit.
pub fn newapi_wallet_result(v: &Value) -> Value {
    newapi_wallet_result_with_unit(v)
}

/// Parse a token-level quota response.
///
/// Upstream's usage endpoint optionally nests `user_quota` — the wallet balance
/// of the token's owner — whenever the token has `allow_user_quota_query` (the
/// default for newly created tokens; it can be switched off per token). When
/// present, the wallet figure is what the user wants and it is shown as such;
/// a token without it only ever shows its own token quota, which is never
/// presented as money. `quota_per_unit` (see `fetch_newapi`) may be attached
/// as a top-level key by the fetch layer; when present the wallet figure is
/// converted to USD with it.
pub fn newapi_token_result(v: &Value) -> Value {
    let data = match newapi_data(v) {
        Ok(data) => data,
        Err(e) => return err_result("newapi", &e.to_string()),
    };
    if let Some(wallet) = data.get("user_quota") {
        let Some(available) = newapi_num(wallet, "total_available") else {
            return err_result("newapi", "缺少有效 user_quota.total_available");
        };
        let Some(used) = newapi_num(wallet, "total_used") else {
            return err_result("newapi", "缺少有效 user_quota.total_used");
        };
        let rows = json!([
            {"label": "钱包可用 quota", "value": format_quota(available)},
            {"label": "钱包累计已用 quota", "value": format_quota(used)},
        ]);
        let unit = v
            .get("quota_per_unit")
            .and_then(Value::as_f64)
            .filter(|n: &f64| n.is_finite() && *n > 0.0);
        return match unit {
            Some(unit) => ok_result(
                "newapi",
                format!("${:.2}", available / unit),
                format!("钱包余额：{:.0} quota ÷ quota_per_unit={unit}", available),
                json!([]),
                rows,
            ),
            None => ok_result(
                "newapi",
                format_quota(available),
                "钱包余额（未取到 QuotaPerUnit，显示原始 quota）".to_string(),
                json!([]),
                rows,
            ),
        };
    }
    if data.get("unlimited_quota").and_then(Value::as_bool) == Some(true) {
        return ok_result("newapi", "无限(令牌无限制)".to_string(), "Token 令牌本身无限制；未允许查询钱包余额".to_string(), json!([]), json!([]));
    }
    let Some(remain) = newapi_num(data, "total_available") else {
        return err_result("newapi", "缺少有效 total_available");
    };
    let Some(used) = newapi_num(data, "total_used") else {
        return err_result("newapi", "缺少有效 total_used");
    };
    ok_result(
        "newapi",
        format!("Token 剩余 {}", format_quota(remain)),
        format!("Token 配额，非钱包余额；已用 {}", format_quota(used)),
        json!([]),
        json!([
            {"label": "Token 剩余 quota", "value": format_quota(remain)},
            {"label": "Token 已用 quota", "value": format_quota(used)},
        ]),
    )
}

fn format_quota(value: f64) -> String {
    if value.fract() == 0.0 { format!("{value:.0}") } else { format!("{value:.4}") }
}
