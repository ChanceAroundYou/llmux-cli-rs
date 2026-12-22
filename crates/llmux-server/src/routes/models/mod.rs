pub mod aggregate;
pub mod aliases;
pub mod available;
pub mod disabled;
pub mod health;
pub mod stream;
pub mod summary;
pub mod testing;
pub mod verify;

/// Only account metadata, never credentials. Load once per batch so retired
/// candidates can be skipped before scheduling work without changing indices.
#[derive(Default)]
pub(crate) struct RetiredTargets {
    policies: std::collections::HashMap<i64, (bool, llmux_core::adapters::Retirement)>,
    providers: std::collections::HashMap<String, Vec<i64>>,
    pub(crate) aliases: std::collections::HashMap<String, i64>,
}

pub(crate) fn retirement(row: &sqlx::sqlite::SqliteRow) -> llmux_core::adapters::Retirement {
    use sqlx::Row;
    llmux_core::adapters::Retirement::classify(row.get::<Option<&str>, _>("category").unwrap_or_default(),
        ["base_url", "chat_endpoint", "responses_endpoint", "messages_endpoint", "anthropic_base_url"]
            .map(|key| row.get::<Option<&str>, _>(key)))
}

impl RetiredTargets {
    pub(crate) async fn load(pool: &sqlx::SqlitePool) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT id, category, base_url, chat_endpoint, responses_endpoint, messages_endpoint,
            anthropic_base_url, alias, provider_id, is_active FROM accounts").fetch_all(pool).await?;
        let mut targets = Self::default();
        for row in rows {
            let id = row.try_get("id")?;
            let active = row.try_get::<i64, _>("is_active")? == 1;
            targets.policies.insert(id, (active, retirement(&row)));
            targets.aliases.insert(row.try_get("alias")?, id);
            if active {
                targets.providers.entry(row.try_get("provider_id")?).or_default().push(id);
            }
        }
        Ok(targets)
    }

    pub(crate) fn contains(&self, id: i64, model: &str) -> bool {
        self.policies.get(&id).is_some_and(|(_, policy)| policy.rejects(model))
    }

    pub(crate) fn routable(&self, id: i64, model: &str) -> bool {
        self.policies.get(&id).is_some_and(|(active, policy)| *active && !policy.rejects(model))
    }

    pub(crate) fn provider_retired(&self, provider: &str, model: &str) -> bool {
        if provider.is_empty() { return false; }
        match self.providers.get(provider) {
            Some(ids) => ids.iter().all(|id| self.contains(*id, model)),
            None => self.aliases.get(provider).is_some_and(|id| self.contains(*id, model)),
        }
    }
}

use serde::{Deserialize, Serialize};

pub use aggregate::{delete_aggregate_alias, list_aggregate_aliases, set_aggregate_active, set_aggregate_alias, set_aggregate_lock};
pub use aliases::{delete_model_alias, get_model_aliases, set_model_alias};
pub use available::{fetch_provider_models, fetch_provider_models_with_version, get_available_models};
pub use disabled::set_model_disabled;
pub use stream::stream_available_models;
pub use health::get_models_health;
pub use summary::get_models_summary;
pub use testing::{get_test_queue_status, start_test_queue, test_model};

/// 真实流量的「展示模型名」CTE，供 models/health 与 models/summary 共用。
///
/// usage_logs.model 记的是实际发出去的模型；gemini-pro 的家族名会在请求时按
/// effort 改写成 `-low/-medium/-high/-xhigh` 变体。模型页只展示家族名，所以
/// 健康/摘要的键必须折回家族，否则家族卡片会丢掉真实流量状态、页面反而多出
/// 几个不存在的变体行。`-tiered-*` 是独立模型（不在折叠范围内），不参与后缀剥离。
///
/// 后缀长度含连字符：low=4、medium=7、high=5、xhigh=6。
pub(crate) const TRAFFIC_CTE: &str = "traffic AS ( \
    SELECT u.id, u.account_id, u.timestamp, u.success, u.latency_ms, u.error_message, \
           CASE \
             WHEN a.provider_id = 'gemini-pro' AND u.model NOT LIKE '%-tiered-%' AND u.model LIKE '%-low' \
               THEN substr(u.model, 1, length(u.model) - 4) \
             WHEN a.provider_id = 'gemini-pro' AND u.model NOT LIKE '%-tiered-%' AND u.model LIKE '%-medium' \
               THEN substr(u.model, 1, length(u.model) - 7) \
             WHEN a.provider_id = 'gemini-pro' AND u.model NOT LIKE '%-tiered-%' AND u.model LIKE '%-high' \
               THEN substr(u.model, 1, length(u.model) - 5) \
             WHEN a.provider_id = 'gemini-pro' AND u.model NOT LIKE '%-tiered-%' AND u.model LIKE '%-xhigh' \
               THEN substr(u.model, 1, length(u.model) - 6) \
             ELSE u.model \
           END AS model \
    FROM usage_logs u JOIN accounts a ON a.id = u.account_id \
  )";

/// 每个 `(account_id, 展示模型名)` 最新一条真实流量的轻量 CTE，供
/// `models/health` 与 `models/summary` 共用。
///
/// 先在覆盖索引 `idx_usage_logs_account_model (account_id, model, id)` 上按原始
/// `(account_id, model)` 聚合 `MAX(id)`，只返回每个键的 id（不物化全历史行），
/// 再把 gemini-pro 的 effort 变体折回家族名并在折叠后的键上再取 `MAX(id)`。
/// 语义与旧的 `TRAFFIC_CTE` + 每个键的相关子查询一致：同一展示名下 id 最大的
/// usage_logs 行就是「最新记录」。
pub(crate) const LATEST_TRAFFIC_CTE: &str = "raw_latest AS ( \
    SELECT account_id, model, MAX(id) AS id \
    FROM usage_logs \
    GROUP BY account_id, model \
  ), \
  latest_traffic AS ( \
    SELECT account_id, model, MAX(id) AS id \
    FROM ( \
      SELECT g.account_id, \
             CASE \
               WHEN a.provider_id = 'gemini-pro' AND g.model NOT LIKE '%-tiered-%' AND g.model LIKE '%-low' \
                 THEN substr(g.model, 1, length(g.model) - 4) \
               WHEN a.provider_id = 'gemini-pro' AND g.model NOT LIKE '%-tiered-%' AND g.model LIKE '%-medium' \
                 THEN substr(g.model, 1, length(g.model) - 7) \
               WHEN a.provider_id = 'gemini-pro' AND g.model NOT LIKE '%-tiered-%' AND g.model LIKE '%-high' \
                 THEN substr(g.model, 1, length(g.model) - 5) \
               WHEN a.provider_id = 'gemini-pro' AND g.model NOT LIKE '%-tiered-%' AND g.model LIKE '%-xhigh' \
                 THEN substr(g.model, 1, length(g.model) - 6) \
               ELSE g.model \
             END AS model, \
             g.id \
      FROM raw_latest g JOIN accounts a ON a.id = g.account_id \
    ) \
    GROUP BY account_id, model \
  )";

#[cfg(test)]
mod traffic_cte_tests {
    use super::TRAFFIC_CTE;

    /// 只对 gemini-pro 账户的 effort 变体折回家族名；`-tiered-*`、`sonar` 和非
    /// gemini-pro 账户的模型保持原样（它们本来就不在折叠范围内）。
    #[tokio::test]
    async fn traffic_cte_collapses_only_gemini_effort_variants() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE accounts (id INTEGER PRIMARY KEY, provider_id TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE usage_logs (id INTEGER PRIMARY KEY, account_id INTEGER, model TEXT, \
             timestamp INTEGER, success INTEGER, latency_ms INTEGER, error_message TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO accounts (id, provider_id) VALUES (1,'gemini-pro'),(2,'custom')")
            .execute(&pool)
            .await
            .unwrap();
        for (account, model) in [
            (1, "gemini-4-hydrogen-low"),
            (1, "gemini-4-hydrogen-medium"),
            (1, "gemini-4-hydrogen-high"),
            (1, "gemini-4-hydrogen-xhigh"),
            (1, "gemini-4-hydrogen-tiered-high"),
            (1, "gemini-4-hydrogen-sonar"),
            (1, "gpt-oss-120b-medium"),
            (2, "gpt-oss-120b-medium"),
        ] {
            sqlx::query("INSERT INTO usage_logs (account_id, model, timestamp, success) VALUES (?, ?, 0, 1)")
                .bind(account)
                .bind(model)
                .execute(&pool)
                .await
                .unwrap();
        }
        let rows: Vec<(i64, String)> =
            sqlx::query_as(&format!("WITH {TRAFFIC_CTE} SELECT account_id, model FROM traffic ORDER BY id"))
                .fetch_all(&pool)
                .await
                .unwrap();
        let got: Vec<(i64, &str)> = rows.iter().map(|(a, m)| (*a, m.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (1, "gemini-4-hydrogen"),
                (1, "gemini-4-hydrogen"),
                (1, "gemini-4-hydrogen"),
                (1, "gemini-4-hydrogen"),
                (1, "gemini-4-hydrogen-tiered-high"),
                (1, "gemini-4-hydrogen-sonar"),
                (1, "gpt-oss-120b"),
                (2, "gpt-oss-120b-medium"),
            ]
        );
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestQueueState {
    pub is_running: bool,
    pub total: usize,
    pub current: usize,
    pub progress: usize,
    /// 谁起的队列：`aliases` / `aggregates` / `models`。三个拨测入口共用同一条
    /// 队列，但前端要各自独立显示进度 —— 页面刷新或换标签页后，只有靠这个字段
    /// 才知道该把进度归给哪个按钮。
    pub scope: String,
}
