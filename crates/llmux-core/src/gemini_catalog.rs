//! Code Assist 账户可用的静态模型目录。
//!
//! Gemini CLI 的模型清单来自内置 `defaultModelConfigs.ts`，Code Assist 私有
//! 端点没有公开的模型列表 API；因此这里镜像当前版本的主流模型 id。每次同步
//! Gemini CLI 版本时更新这份表并跑契约测试，别把它当“上游实时清单”。

use serde_json::{json, Value};

/// 当前镜像的 Gemini CLI 版本日期（2026-11-30 查阅 main 分支）。
pub const CATALOG_DATE: &str = "2026-11-30";

pub const GEMINI_PRO_MODELS: &[&str] = &[
    "gemini-3-pro-preview",
    "gemini-3-flash-preview",
    "gemini-3.1-pro-preview",
    "gemini-3.1-pro-preview-customtools",
    "gemini-3.1-flash-lite-preview",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.8-flash",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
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
