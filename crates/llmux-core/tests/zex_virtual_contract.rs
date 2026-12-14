//! zex 虚拟模型 `gemini-4` 契约：只聚合 zex 容器的 c/n/h 三档，
//! 按客户端 effort 分流到底部模型；Antigravity（gemini-pro）路径不受影响。

use serde_json::{json, Value};

fn zex_tier_body(effort: Option<&str>) -> Value {
    match effort {
        Some(e) => json!({"reasoning_effort": e}),
        None => json!({}),
    }
}

#[test]
fn virtual_model_maps_effort_to_zex_bottom_models() {
    use llmux_core::gemini_catalog;
    // none / low（含未带）→ hydrogen；medium / high → neon；xhigh / max → carbon。
    for (effort, want) in [
        (None, "gemini-4-hydrogen"),
        (Some("none"), "gemini-4-hydrogen"),
        (Some("minimal"), "gemini-4-hydrogen"),
        (Some("low"), "gemini-4-hydrogen"),
        (Some("medium"), "gemini-4-neon"),
        (Some("high"), "gemini-4-neon"),
        (Some("xhigh"), "gemini-4-carbon"),
        (Some("max"), "gemini-4-carbon"),
    ] {
        assert_eq!(
            gemini_catalog::zex_virtual_bottom_model("gemini-4", &zex_tier_body(effort))
                .as_deref(),
            Some(want),
            "effort={effort:?}"
        );
    }
}

#[test]
fn virtual_model_only_for_gemini4_name() {
    use llmux_core::gemini_catalog;
    // 其他模型名（包括 Antigravity 家族名）不触发。
    for name in ["gemini-4-neon", "gemini-4-hydrogen", "gemini-3.6-flash", "gemini"] {
        assert_eq!(
            gemini_catalog::zex_virtual_bottom_model(name, &zex_tier_body(Some("high"))),
            None,
            "name={name}"
        );
    }
}

#[test]
fn anthropic_thinking_budget_also_diverts() {
    use llmux_core::gemini_catalog;
    // Anthropic 入口：thinking.budget_tokens 数值分档（与 Antigravity 同阈值）。
    let low = json!({"thinking": {"type": "enabled", "budget_tokens": 1024}});
    assert_eq!(
        gemini_catalog::zex_virtual_bottom_model("gemini-4", &low).as_deref(),
        Some("gemini-4-hydrogen")
    );
    let mid = json!({"thinking": {"type": "enabled", "budget_tokens": 8192}});
    assert_eq!(
        gemini_catalog::zex_virtual_bottom_model("gemini-4", &mid).as_deref(),
        Some("gemini-4-neon")
    );
    let top = json!({"thinking": {"type": "enabled", "budget_tokens": 32768}});
    assert_eq!(
        gemini_catalog::zex_virtual_bottom_model("gemini-4", &top).as_deref(),
        Some("gemini-4-carbon")
    );
}

#[test]
fn responses_effort_diverts() {
    use llmux_core::gemini_catalog;
    let body = json!({"reasoning": {"effort": "xhigh"}});
    assert_eq!(
        gemini_catalog::zex_virtual_bottom_model("gemini-4", &body).as_deref(),
        Some("gemini-4-carbon")
    );
}
