//! Antigravity 账户可用的静态模型目录。
//!
//! Antigravity 没有给第三方稳定消费的列模型接口；这里镜像官方模型文档 /
//! 社区客户端 registry 的 Gemini 4 家族。每次上游模型换代时更新这份表并跑
//! 契约测试，别把它当“上游实时清单”。Argon 于 2026-11-30 下线，不列入。

use serde_json::{json, Value};

/// 当前镜像的 Antigravity 模型日期（2026-11-30 查阅官方模型页）。
pub const CATALOG_DATE: &str = "2026-11-30";

pub const GEMINI_PRO_MODELS: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-neon-xhigh",
    "gemini-4-carbon",
    "gemini-4-carbon-high",
    "gemini-4-hydrogen",
    "gemini-4-hydrogen-xhigh",
];

/// 返回已经归一化的模型行，形状与 `normalize_model` 的产物一致。
pub fn model_rows() -> Vec<Value> {
    GEMINI_PRO_MODELS
        .iter()
        .map(|id| {
            json!({
                "id": *id,
                "name": *id,
                "object": "model",
                "created": 0,
                "owned_by": "gemini-pro",
                "context_length": crate::context::lookup_context_length(id).unwrap_or(1_000_000),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_non_empty_and_normalized() {
        assert!(!CATALOG_DATE.is_empty());
        assert!(GEMINI_PRO_MODELS.len() >= 5);
        assert!(GEMINI_PRO_MODELS.contains(&"gemini-4-neon"));
        assert!(GEMINI_PRO_MODELS.contains(&"gemini-4-hydrogen-xhigh"));
        assert!(!GEMINI_PRO_MODELS.iter().any(|id| id.contains("argon")));
        let rows = model_rows();
        assert_eq!(rows.len(), GEMINI_PRO_MODELS.len());
        for row in rows {
            assert_eq!(row["object"], "model");
            assert_eq!(row["owned_by"], "gemini-pro");
            assert!(row["id"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(row["context_length"].as_i64().unwrap_or(0) > 0);
        }
    }
}
