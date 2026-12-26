use super::*;

// ─── OpenRouter ──────────────────────────────────────────────────────────────

pub(super) async fn fetch_openrouter(key: &str, endpoints: &[String]) -> Result<Value> {
    // Credits live on openrouter.ai itself; a proxied chat endpoint won't serve them.
    let base = endpoints
        .iter()
        .find_map(|ep| {
            let u = url::Url::parse(ep).ok()?;
            if u.host_str()?.contains("openrouter.ai") {
                // origin() serializes as scheme://host[:port]
                Some(u.origin().ascii_serialization())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://openrouter.ai".into());
    let base = format!("{base}/api/v1");

    let (_, credits) = get_json(
        &format!("{base}/credits"),
        &[("authorization", format!("Bearer {key}"))],
    )
    .await?;
    let data = credits
        .get("data")
        .ok_or_else(|| anyhow!("credits 响应缺少 data"))?;
    let total_credits = data
        .get("total_credits")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("缺少 total_credits"))?;
    let total_usage = data
        .get("total_usage")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("缺少 total_usage"))?;
    let balance = (total_credits - total_usage).max(0.0);

    // 官方仅提供累计使用量。
    let rows = vec![
        json!({"label": "累计已用", "value": format!("${total_usage:.2}")}),
    ];

    Ok(ok_result(
        "openrouter",
        format!("${balance:.2}"),
        format!("累计已用 ${total_usage:.2}"),
        json!([]),
        json!(rows),
    ))
}
