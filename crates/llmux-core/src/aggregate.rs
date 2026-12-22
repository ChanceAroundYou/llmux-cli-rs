use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Candidate & DB row
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateCandidate {
    pub account_id: i64,
    pub model: String,
    /// 这一候选是从哪个**普通别名**展开来的（`expand_alias_candidate` 写的）。
    /// `None` = 手工挑的 (账户, 模型) 对，与旧数据完全一致。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_alias: Option<String>,
    /// 这一候选是从哪个**聚合别名**展开来的（`expand_aggregate_candidate` 写的）。
    ///
    /// 与 `via_alias` 互斥：展开时来源聚合的候选会整体拍平进来，来源标记统一
    /// 记成那条聚合 —— 否则「删掉被引用的聚合，引用方还在照常打它的候选」
    /// 会变成一条查不动的静默行为。来源聚合被删后运行时按 `stale_source` 跳过。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_aggregate: Option<String>,
    /// 转发自来源别名的配置。
    ///
    /// ⚠️ 运行时的**线路形状仍由聚合别名自己的 `upstream_api` 决定** —— endpoint 在
    /// 候选循环之前就已经定死了，一个候选不能中途换协议。这两个字段的作用是把来源
    /// 别名的约束带到**保存侧和 UI**：不兼容在保存时就报出来，而不是等线上运行时
    /// 被 `target_protocol` 静默跳过（那正是聚合别名最难查的一类「为什么没走到它」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_byte_timeout_secs: Option<u64>,
    /// 运行时判定，**不落库**（`serde(skip)`）：来源别名已经不在 `model_aliases` 里了。
    ///
    /// 这种候选是「配置失效」不是「上游坏了」：dispatch 跳过它且不记
    /// `note_candidate_failure` —— 否则删掉一个普通别名就能在几轮里把聚合别名的
    /// 主候选挤下线（3-confirm 迁移把它当成连续失败）。
    #[serde(skip, default)]
    pub stale_source: bool,
    /// 运行时判定，**不落库**：来源里**哪一个**已经不在了（`alias 'd4'` /
    /// `aggregate alias 'G'`）。一个候选可能同时带着两种来源标记（聚合拍平进来的
    /// 候选会保留里面原来的 `via_alias`），只说 `via_alias` 会把「删掉的是那条聚合」
    /// 错报成「删掉的是一条还活着的普通别名」—— 诊断串指错方向比没有更糟。
    #[serde(skip, default)]
    pub stale_via: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AggregateAliasRow {
    pub id: Option<i64>,
    pub alias: String,
    pub candidates: String,
    pub interval_secs: Option<i64>,
    pub upstream_api: Option<String>,
    pub first_byte_timeout_secs: Option<i64>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub active_idx: Option<i64>,
    pub locked: Option<i64>,
    /// 性能自适应分流开关（0/1，默认 0）。见 `PerfRegistry` / `split_roll`。
    pub adaptive_split: Option<i64>,
    /// 最大分流比例（百分比，0–90，默认 50）。
    pub adaptive_max_spill_pct: Option<i64>,
}

pub fn parse_candidates(raw: &str) -> anyhow::Result<Vec<AggregateCandidate>> {
    let v: Vec<AggregateCandidate> = serde_json::from_str(raw)?;
    if v.is_empty() {
        anyhow::bail!("candidates must not be empty");
    }
    for c in &v {
        if c.account_id <= 0 {
            anyhow::bail!("invalid account_id {}", c.account_id);
        }
        if c.model.trim().is_empty() {
            anyhow::bail!("candidate model must not be empty");
        }
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// 候选引用普通别名 / 聚合别名（拍平一层）
// ---------------------------------------------------------------------------

/// 候选里引用到的普通别名名（去重、保序）。保存校验、重展开、运行时陈旧判定共用。
pub fn referenced_aliases(candidates: &[AggregateCandidate]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in candidates {
        if let Some(name) = c.via_alias.as_deref() {
            if !name.is_empty() && !out.iter().any(|n| n == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// 候选里引用到的聚合别名名（去重、保序）。与 [`referenced_aliases`] 同一套用法。
pub fn referenced_aggregates(candidates: &[AggregateCandidate]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in candidates {
        if let Some(name) = c.via_aggregate.as_deref() {
            if !name.is_empty() && !out.iter().any(|n| n == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

pub async fn is_aggregate_alias(pool: &SqlitePool, name: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>("SELECT id FROM aggregate_aliases WHERE alias = ?")
        .bind(name)
        .fetch_optional(pool)
        .await?
        .is_some())
}

/// 这个名字是不是一条普通别名。普通与聚合**可以同名**，且全仓口径是「普通别名优先」
/// （`resolve_aggregate` 遇到同名普通别名就返回 None）；候选里只写 `{"alias": X}` 时
/// 靠它决定该按哪种展开，否则同名场景会跟运行时的选择反着来。
pub async fn is_ordinary_alias(pool: &SqlitePool, name: &str) -> bool {
    matches!(
        sqlx::query_scalar::<_, i64>("SELECT id FROM model_aliases WHERE alias = ?")
            .bind(name)
            .fetch_optional(pool)
            .await,
        Ok(Some(_))
    )
}

/// 哪些聚合别名的候选引用了这条普通别名。
///
/// 别名被**删除**时靠它立刻作废这些聚合的解析缓存（`HOT_CACHE_TTL` = 60s）——
/// 不作废的话运行时最长一分钟还拿着「来源健在」的旧快照，跳过要等缓存过期才生效，
/// 而这一分钟正是用户会拿来问「为什么没走到那个候选」的时间。
pub async fn aggregates_referencing(pool: &SqlitePool, alias: &str) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query_as::<_, (String, String)>("SELECT alias, candidates FROM aggregate_aliases")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, candidates)| {
            parse_candidates(candidates)
                .map(|c| referenced_aliases(&c).iter().any(|n| n == alias))
                .unwrap_or(false)
        })
        .map(|(alias, _)| alias)
        .collect())
}

/// 哪些聚合别名的候选引用了这条**聚合**别名（保存/删除被引用方时要重展开或失效缓存）。
pub async fn aggregates_referencing_aggregate(
    pool: &SqlitePool,
    alias: &str,
) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query_as::<_, (String, String)>("SELECT alias, candidates FROM aggregate_aliases")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, candidates)| {
            parse_candidates(candidates)
                .map(|c| referenced_aggregates(&c).iter().any(|n| n == alias))
                .unwrap_or(false)
        })
        .map(|(alias, _)| alias)
        .collect())
}

/// 把一个普通别名**完整转发**成聚合候选：它的 target_model、它绑定的账户集、
/// 它的 upstream_api 与首字节超时。
///
/// 解释与路由侧对普通别名一致（见 `dispatcher::resolve_model`）：
///   - `account_ids` 为空 → 该 provider 下的全部启用账户
///   - `target_model` 指向另一条别名 → 沿链解析到具体模型（候选里存的必须是具体模型，
///     dispatch 直接把候选的 model 发给上游，不会再解析一次）
///   - `preferred_account_id` 排在这批候选的最前 —— 别名自己的偏好带到聚合里
///
/// 返回 `(候选, 被丢掉的账户 id)`：来源别名里已停用的账户不进候选集，调用方要把
/// 丢掉了哪些明确说出来（否则用户以为「跟着别名走」，实际少了两个账户）。
///
/// 报错的三种情况：名字是聚合别名（只允许一层）、名字不是任何别名、没有可用账户。
pub async fn expand_alias_candidate(
    pool: &SqlitePool,
    alias: &str,
) -> anyhow::Result<(Vec<AggregateCandidate>, Vec<i64>)> {
    let name = alias.trim();
    if name.is_empty() {
        anyhow::bail!("alias candidate name must not be empty");
    }
    if is_aggregate_alias(pool, name).await? {
        anyhow::bail!(
            "alias candidate '{name}' is an aggregate alias — aggregate candidates may only reference an ordinary alias (one level)"
        );
    }
    if crate::dispatcher::find_alias(pool, name).await?.is_none() {
        anyhow::bail!("alias candidate '{name}' does not exist (no such ordinary alias)");
    }
    // 沿链解析：拿具体 target 模型、绑定账户集、协议、超时（和普通别名共用这条解析）
    let resolution = crate::dispatcher::resolve_model(pool, name).await?;
    // 别名本身是「重定向到聚合别名」的写法（provider/账户都空，target_model 落到
    // 一条聚合别名上）：候选里不能跟着走 —— dispatch 不会把候选再当聚合解析一次，
    // 存进去只会变成「打一个叫 G 的模型」。当场说清楚，别让用户拿到 400 猜。
    //
    // ⚠️ 判据必须是 `redirect_target`，不能看 `resolution`：重定向走到底时
    // `resolve_model` 回退到按前缀兜底，会无条件填一个 provider_id，"G" 这种名字
    // 会被判成 openai，于是「重定向」和「裸模型名」分不开（详见该函数的注释）。
    if let Some(target) = crate::dispatcher::redirect_target(pool, name).await? {
        if is_aggregate_alias(pool, &target).await? {
            anyhow::bail!(
                "alias candidate '{name}' redirects to aggregate alias '{target}' — reference that aggregate directly, or point the ordinary alias at a concrete model"
            );
        }
    }

    let preferred = resolution.preferred_account_id;
    let mut active_ids: Vec<i64> = Vec::new();
    let mut declared: Vec<i64> = Vec::new();
    if !resolution.account_ids.is_empty() {
        let ids = &resolution.account_ids;
        let placeholders: Vec<String> = ids.iter().map(|_| "?".to_string()).collect();
        let sql = format!(
            "SELECT id FROM accounts WHERE id IN ({}) AND is_active = 1 AND COALESCE(category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY weight DESC, id ASC",
            placeholders.join(",")
        );
        let mut query = sqlx::query(&sql);
        for id in ids {
            query = query.bind(id);
        }
        for row in query.fetch_all(pool).await? {
            use sqlx::Row;
            let id: i64 = row.try_get("id")?;
            active_ids.push(id);
        }
        declared = ids.clone();
    } else if !resolution.provider_id.is_empty() {
        let rows = sqlx::query(
            "SELECT id FROM accounts WHERE provider_id = ? AND is_active = 1 AND COALESCE(category, '') NOT IN ('dots','zen_free','zen-free') ORDER BY weight DESC, id ASC",
        )
        .bind(&resolution.provider_id)
        .fetch_all(pool)
        .await?;
        for row in rows {
            use sqlx::Row;
            let id: i64 = row.try_get("id")?;
            active_ids.push(id);
        }
    }
    if active_ids.is_empty() {
        anyhow::bail!(
            "alias candidate '{name}' has no usable account (all bound accounts are missing or inactive)"
        );
    }

    // 别名的偏好排在前面；其余按 weight/id 顺序（与 get_accounts_by_ids 一致）。
    let mut ordered: Vec<i64> = Vec::with_capacity(active_ids.len());
    if let Some(p) = preferred {
        if active_ids.contains(&p) {
            ordered.push(p);
        }
    }
    ordered.extend(active_ids.iter().copied().filter(|id| Some(*id) != preferred));
    // 声明顺序里有、但没进候选集的 = 已停用/已删除
    let dropped: Vec<i64> = declared
        .iter()
        .copied()
        .filter(|id| !ordered.contains(id))
        .collect();

    let candidates = ordered
        .into_iter()
        .map(|account_id| AggregateCandidate {
            account_id,
            model: resolution.target_model.clone(),
            via_alias: Some(name.to_string()),
            via_aggregate: None,
            upstream_api: Some(resolution.upstream_api.as_str().to_string()),
            first_byte_timeout_secs: resolution.first_byte_timeout_secs,
            stale_source: false,
            stale_via: None,
        })
        .collect();
    Ok((candidates, dropped))
}

/// 把一个**聚合别名**拍平成候选列表：引用它当前的候选、顺序，以及它自己的
/// `upstream_api` / 首字节超时。
///
/// 与普通别名引用同一套「保存时展开」的口径（库里存的永远是具体 (账户, 模型)），
/// 所以运行时的候选循环、探活、`active_idx` / `locked` / 3-confirm 全都不用动。
///
/// 三个约定：
///   - **顺序从被引用聚合的 active 起点开始轮转** —— 用户引用它是想要「它现在先打谁」，
///     不是想要它很久以前的第 0 条。
///   - **聚合级 `upstream_api` 落到每个候选上**（`default` 不覆盖）：被引用聚合强制
///     `responses` 时，引用方按自己的协议发就是错的；写进候选后，引用方保存时的
///     「候选强制 X、本聚合强制 Y」冲突检查会当场 400，而不是线上静默跳过。
///   - 聚合级 `first_byte_timeout_secs` 只补候选没写的那些（候选自带的优先）。
///
/// **保存侧**不递归：拍平后存的是具体候选，A→G→H 在保存 A 时只展开 G 当前存的那一份，
/// 不会再沿 H 展开。沿链的跟动由 [`resync_aggregate_candidates`] 负责（G 变了会触发
/// 引用 G 的 A 重展开，见那里的级联）。
pub async fn expand_aggregate_candidate(
    pool: &SqlitePool,
    alias: &str,
) -> anyhow::Result<Vec<AggregateCandidate>> {
    let name = alias.trim();
    if name.is_empty() {
        anyhow::bail!("aggregate candidate name must not be empty");
    }
    let row = sqlx::query_as::<_, AggregateAliasRow>(
        "SELECT id, alias, candidates, interval_secs, upstream_api, first_byte_timeout_secs, active_idx, locked, adaptive_split, adaptive_max_spill_pct, created_at, updated_at FROM aggregate_aliases WHERE alias = ?",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| anyhow::anyhow!("'{name}' is not an aggregate alias"))?;
    // `parse_candidates` 已经拒绝空列表（「candidates must not be empty」），
    // 所以下面的 `% candidates.len()` 不可能除以 0。
    let mut candidates = parse_candidates(&row.candidates)?;
    let active = row.active_idx.unwrap_or(0).max(0) as usize % candidates.len();
    candidates.rotate_left(active);
    let agg_mode =
        crate::protocol::DownstreamMode::from_str(row.upstream_api.as_deref().unwrap_or("chat"));
    let agg_timeout = row
        .first_byte_timeout_secs
        .and_then(|v| u64::try_from(v).ok());
    for c in &mut candidates {
        c.via_aggregate = Some(name.to_string());
        if agg_mode != crate::protocol::DownstreamMode::Default {
            c.upstream_api = Some(agg_mode.as_str().to_string());
        }
        if c.first_byte_timeout_secs.is_none() {
            c.first_byte_timeout_secs = agg_timeout;
        }
    }
    Ok(candidates)
}

/// 保存聚合别名时保住「哪一格是 active、锁着没锁」的同一套判据（按候选身份
/// account_id+model 把旧 active 映射到新列表）。
///
/// 保存路径和「普通别名变了 → 引用它的聚合别名重展开」都必须走这里 —— 此前这段
/// 逻辑只有一份内联在保存路由里，重展开另写一份就会分叉（这个仓已经因「同一份
/// 载荷写三处」踩过锁定修不好的坑）。
pub fn preserve_active_state(
    old_candidates_json: &str,
    old_active_idx: Option<i64>,
    old_locked: Option<i64>,
    new_candidates: &[AggregateCandidate],
) -> (i64, i64) {
    if new_candidates.is_empty() {
        return (0, 0);
    }
    let locked = old_locked.unwrap_or(0) == 1;
    let old_list = parse_candidates(old_candidates_json).unwrap_or_default();
    let pinned = old_list.get(old_active_idx.unwrap_or(0).max(0) as usize);
    let moved = pinned.and_then(|old| {
        new_candidates.iter().position(|c| {
            c.account_id == old.account_id && c.model == old.model
        })
    });
    match moved {
        Some(idx) => (idx as i64, i64::from(locked)),
        None => (0, 0),
    }
}

/// 「候选从哪来」——普通别名和聚合别名共用同一套重展开逻辑，只有
/// 「怎么判断引用」和「怎么展开」两步不同。
#[derive(Clone, Copy)]
enum CandidateSource<'a> {
    OrdinaryAlias(&'a str),
    AggregateAlias(&'a str),
}

impl CandidateSource<'_> {
    fn kind(&self) -> &'static str {
        match self {
            Self::OrdinaryAlias(_) => "普通别名",
            Self::AggregateAlias(_) => "聚合别名",
        }
    }

    /// 这份候选里有没有**归本来源管**的（判定与 [`Self::matches`] 必须同一口径，
    /// 否则会进到一个「全都不归我管」的空轮：白改写一次、还把级联的 visited 占掉）。
    fn is_referenced_by(&self, list: &[AggregateCandidate]) -> bool {
        list.iter().any(|c| self.matches(c))
    }

    /// 这个候选是不是**归本来源管**。
    ///
    /// 普通别名这一支必须排除 `via_aggregate` 有值的候选：从聚合拍平下来的候选会
    /// **保留**里面原来的 `via_alias`（删掉那条普通别名时要靠它连带判失效），但那
    /// 只是继承来的细节，刷新该由它真正挂靠的那条聚合负责。两边都认就会互相覆盖 ——
    /// 普通别名那次展开会把 `via_aggregate` 洗掉，聚合再跟动时就找不到这个候选了。
    fn matches(&self, c: &AggregateCandidate) -> bool {
        match self {
            Self::OrdinaryAlias(n) => c.via_aggregate.is_none() && c.via_alias.as_deref() == Some(*n),
            Self::AggregateAlias(n) => c.via_aggregate.as_deref() == Some(*n),
        }
    }

    async fn expand(
        &self,
        pool: &SqlitePool,
    ) -> anyhow::Result<(Vec<AggregateCandidate>, Vec<i64>)> {
        match self {
            Self::OrdinaryAlias(n) => expand_alias_candidate(pool, n).await,
            Self::AggregateAlias(n) => Ok((expand_aggregate_candidate(pool, n).await?, Vec::new())),
        }
    }
}

/// 普通别名被保存 / 停用后，把引用它的聚合别名候选**重展开**成该别名当前的绑定。
///
/// 「跟着别名走」是这条机制的全部意义：别名改了绑定而聚合里留着旧快照，用户就会
/// 在聚合里用到早就停用的账户。所以别名侧的每次保存都要回头刷新。
///
/// 别名被**删除**时不删候选：留着，由 `resolve_aggregate` 标成 `stale_source`
/// 在运行时跳过（Deferred）。删掉会让「只剩这一个候选」的聚合别名变成空列表，
/// 那是 `parse_candidates` 直接拒绝的非法状态，等于替用户删了别名。
///
/// 返回被改写的聚合别名名（调用方据此逐个失效它们的解析缓存）。**含级联**：
/// 引用被改写聚合的那些聚合也会被刷新并一并返回，见 [`resync_references`]。
pub async fn resync_alias_candidates(pool: &SqlitePool, alias: &str) -> anyhow::Result<Vec<String>> {
    resync_references(pool, CandidateSource::OrdinaryAlias(alias)).await
}

/// 聚合别名被保存后，重展开**引用它的那些聚合别名**的候选（与普通别名同一套语义：
/// 引用方存的是快照，被引用方变了就跟着刷新），并沿引用链继续级联。
pub async fn resync_aggregate_candidates(
    pool: &SqlitePool,
    alias: &str,
) -> anyhow::Result<Vec<String>> {
    resync_references(pool, CandidateSource::AggregateAlias(alias)).await
}

/// 沿引用链把「来源变了 → 引用方重展开」传下去。
///
/// 必须级联：A 引用聚合 G、G 又引用普通别名 d4 时，改 d4 只刷新 G 是不够的 ——
/// A 里存的是 G 当时那份快照，**不跟着刷就会一直打在 d4 早就换掉的账户上**，而且
/// 没有任何界面会提示。级联到没有下一个引用方为止。
///
/// 环（A 引用 B、B 又引用 A）在保存侧是合法的（两次保存各自都能展开对方当前的快照），
/// 所以这里必须按 `visited` 去重 —— 否则两个聚合会互相「重展开」到栈溢出。
/// `visited` 同时以「本轮来源方自己」打底：保存 A 时 A 的候选刚由保存路由写好，
/// 绝不能再被「B 引用了 A」这条反向路径覆盖成 B 的旧快照。
async fn resync_references(
    pool: &SqlitePool,
    source: CandidateSource<'_>,
) -> anyhow::Result<Vec<String>> {
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<(bool, String)> = std::collections::VecDeque::new();
    match source {
        CandidateSource::OrdinaryAlias(n) => queue.push_back((false, n.to_string())),
        CandidateSource::AggregateAlias(n) => {
            visited.insert(n.to_string());
            queue.push_back((true, n.to_string()));
        }
    }
    let mut touched: Vec<String> = Vec::new();
    while let Some((is_aggregate, alias)) = queue.pop_front() {
        let source = if is_aggregate {
            CandidateSource::AggregateAlias(&alias)
        } else {
            CandidateSource::OrdinaryAlias(&alias)
        };
        let rows = sqlx::query_as::<_, (String, String, Option<i64>, Option<i64>, Option<String>)>(
            "SELECT alias, candidates, active_idx, locked, upstream_api FROM aggregate_aliases",
        )
        .fetch_all(pool)
        .await?;
        for (agg_alias, candidates_json, active_idx, locked, agg_api) in rows {
            // 引用方不能是自己：保存 A 时只展开「别的聚合」对 A 的引用，A 自己的候选
            // 刚刚由保存路由写好，这里再刷一次会把用户这次提交覆盖成旧快照。
            // 已经在本轮刷过的也不再重写 —— 环 A↔B 的第二圈会拿刚刷出来的快照
            // 把第一圈的结果又盖回去，白跑一轮。
            if agg_alias == alias || visited.contains(&agg_alias) {
                continue;
            }
            let stored = match parse_candidates(&candidates_json) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("[agg:{agg_alias}] 候选解析失败，跳过重展开: {e}");
                    continue;
                }
            };
            if !source.is_referenced_by(&stored) {
                continue;
            }
            let expanded = match source.expand(pool).await {
                Ok((c, dropped)) => {
                    if !dropped.is_empty() {
                        tracing::info!(
                            "[agg:{agg_alias}] 重展开别名 {alias}：丢掉 {} 个已不可用的账户 {dropped:?}",
                            dropped.len()
                        );
                    }
                    c
                }
                Err(e) => {
                    tracing::warn!(
                        "[agg:{agg_alias}] 引用的{} {alias} 现在展不开（{e}）—— 候选保留，运行时按配置失效跳过，请到别名页重新保存这个聚合别名",
                        source.kind()
                    );
                    continue;
                }
            };
        let mut refreshed: Vec<AggregateCandidate> = Vec::with_capacity(stored.len());
        for stored_cand in &stored {
            if source.matches(stored_cand) {
                refreshed.extend(expanded.clone());
            } else {
                refreshed.push(stored_cand.clone());
            }
        }
        let (keep_active, keep_locked) =
            preserve_active_state(&candidates_json, active_idx, locked, &refreshed);
        // 改这条别名的**协议**会把「候选强制 X、聚合强制 Y」直接写进已存的聚合别名 ——
        // 保存路由的 400 拦不到这条路（这里不经过它），只能靠运行时跳过兜住。
        // 不记一行日志，现场就只剩「为什么没走到这个候选」这种查不动的问题。
        // 兜底值取 "chat"：库里 `upstream_api` 为 NULL 的历史行按 chat 强制（与
        // `resolve_aggregate` 的 `unwrap_or("chat")` 同一口径），别在这儿给出不一致的判定。
        let agg_mode = crate::protocol::DownstreamMode::from_str(agg_api.as_deref().unwrap_or("chat"));
        if agg_mode != crate::protocol::DownstreamMode::Default {
            for c in &refreshed {
                let Some(api) = c.upstream_api.as_deref() else { continue };
                let cand_mode = crate::protocol::DownstreamMode::from_str(api);
                if cand_mode != crate::protocol::DownstreamMode::Default && cand_mode != agg_mode {
                    tracing::warn!(
                        "[agg:{agg_alias}] 候选 {}（{}）强制 {}，本聚合强制 {} —— 保存侧的 400 管不到这条路，运行时会跳过它；请到别名页重新保存这个聚合别名",
                        c.account_id, c.model, cand_mode.as_str(), agg_mode.as_str()
                    );
                }
            }
        }
        let json = serde_json::to_string(&refreshed)?;
        sqlx::query(
            "UPDATE aggregate_aliases SET candidates = ?, active_idx = ?, locked = ?, updated_at = CURRENT_TIMESTAMP WHERE alias = ?",
        )
        .bind(&json)
        .bind(keep_active)
        .bind(keep_locked)
        .bind(&agg_alias)
        .execute(pool)
        .await?;
        touched.push(agg_alias.clone());
            tracing::info!(
                "[agg:{agg_alias}] {} {} 变了 → 候选跟着刷新（{} 个候选，active #{keep_active}）",
                source.kind(),
                alias,
                refreshed.len()
            );
            // 级联：这个聚合变了，引用**它**的聚合也得跟着刷一层。
            // `visited` 保证环（A↔B）只走一遍，也保证本轮来源方自己不会被反向覆盖。
            if visited.insert(agg_alias.clone()) {
                queue.push_back((true, agg_alias));
            }
        }
    }
    Ok(touched)
}

// ---------------------------------------------------------------------------
// Resolution returned to dispatchers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AggregateResolution {
    pub alias: String,
    pub candidates: Vec<AggregateCandidate>,
    pub active: usize,
    pub upstream_api: crate::upstream_api::UpstreamApi,
    pub first_byte_timeout_secs: Option<u64>,
    /// 库里的 `locked`。调用点据此把锁种进内存 entry（见 app.rs）—— 此前只有
    /// 「调 lock 接口」和「探活跑到这一轮」两条路径会写内存，所以重启后、探活
    /// 第一轮之前，已锁定的别名在请求侧是不锁定的，会被照常迁移。
    pub locked: bool,
    /// 性能自适应分流开关。开启后主候选相对自身基线恶化时按比例向下一级分流。
    pub adaptive_split: bool,
    /// 最大分流比例（百分比，0–90）。
    pub adaptive_max_spill_pct: u8,
}

// ---------------------------------------------------------------------------
// Router state machine — V-anchored, asymmetric confirmation (3 降级 / 1 回升)
// ---------------------------------------------------------------------------

/// 探活退避的**基准值**，也是退避翻倍与初始的下限。
/// 语义是「健康时隔多久探一次」—— 别名的 `interval_secs` 若比它大，
/// 由后台探活取两者较大者（见 `server::aggregate_probe::is_due`）。
pub const PROBE_BACKOFF_BASE_SECS: u64 = 300;
/// 退避翻倍的上限。
pub const PROBE_BACKOFF_MAX_SECS: u64 = 600;
/// **硬证据**迁移需要的连续确认次数：请求侧命中下游候选（降级），以及
/// 全链失败后复位到 0（`record_request_all_failed`）。
///
/// 请求侧每命中一次下游候选就攒 1 次，三次（窗口内）才换位置 —— 否则一次抖动
/// 就能把主力换掉。全链失败复位同理：三条路一起挂才值得动位置。
pub const CONFIRMATIONS_REQUIRED: u8 = 3;

/// **回升**（探活判定更靠前的候选活着）需要的确认次数：只要 1 次。
///
/// 回升的唯一证据来源是探活 —— 请求侧从 `active..` 开始派发，永远打不到更靠前
/// 的候选 —— 而探活每轮每个候选最多贡献 1 次确认。此前回升也走 3 次，等于要
/// 3 轮探活；更糟的是第 2、3 轮读到的常常是第 1 轮那条 `model_test_results` 的
/// **信任窗口复用**（`probe_trust_secs` = clamp(4×300s, 15min, 2h) = 20 分钟 >
/// 2×300s），两轮零请求，同一份证据被数了三遍。生产 `os` 实测降级→回升
/// p50 = 913s ≈ 3×300s。2026-11-23 用户要求：自部署 DeepSeek 繁忙/偶尔故障
/// 是正常的，恢复后要积极抬回去。
///
/// 1 次不等于「一次抖动就抬」：能构成回升的只有 `fresh_evidence`（本轮真发了
/// 探活请求且成功），而不花请求的旧证据（成功流量 / 信任窗口内的上次探活成功）
/// 一概不算 —— 见 [`AggregateRouter::record_probe_candidate`]。比 active 更靠前的
/// 候选还会被后台探活强制每轮真探（`aggregate_probe` 的 `must_probe`），所以
/// 恢复后的第一轮探活就能把它抬回去，而不会被信任窗口拖着等 20 分钟。
pub const CONFIRMATIONS_FOR_RECOVERY: u8 = 1;

/// 降级确认必须落在的这个窗口内（从第一次确认起算）。
///
/// 取 30 分钟不是随手拍的：最长退避 600s，探活侧跑满 3 轮正好 20 分钟。窗口
/// 再小就会和退避互相卡死（永远攒不满 3 次），再大就允许跨小时的漂移。
/// 回升只要 1 次确认，不受这个窗口约束。
pub const PENDING_WINDOW_SECS: u64 = 1800;

/// Bounded recent traffic outcome window per candidate. Smart routing uses
/// these aggregates only (counts and a 0..1 rate), never request content.
pub const OUTCOME_WINDOW: usize = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CandidateHistory {
    pub last_status: Option<bool>,
    pub attempts: u32,
    pub successes: u32,
    pub success_rate: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct AggregateEntry {
    pub active: usize,
    pub pending_target: Option<usize>,
    pub confirm_count: u8,
    /// 本轮 pending 的第一次确认时刻，供窗口判定。
    pub pending_started: Option<Instant>,
    pub probe_backoff_secs: u64,
    pub last_probe: Instant,
    pub last_status: Vec<Option<bool>>,
    /// Bounded recent traffic outcomes (true=success, false=failure), one
    /// window per candidate. Used only for selection scoring/explanation;
    /// failure status semantics stay in `last_status`.
    pub recent_outcomes: Vec<VecDeque<bool>>,
    /// C-B2：锁定后该别名的探测与升降级全部冻结，直至解锁。
    /// 只在内存 + `aggregate_aliases.locked` 列（重启恢复），pending 状态不落库。
    pub locked: bool,
    /// 自适应分流的迟滞锁存：severity ≥ `T_START` 置真，≤ `T_STOP` 归假。
    /// 纯运行时状态，不落库（重启/保存后重新积累）。
    pub degraded: bool,
    /// 确定性分流累加器：每请求加 `p`，≥1 时分流一次并减去 1。
    pub split_acc: f64,
}

impl Default for AggregateEntry {
    fn default() -> Self {
        Self {
            active: 0,
            pending_target: None,
            confirm_count: 0,
            pending_started: None,
            probe_backoff_secs: PROBE_BACKOFF_BASE_SECS,
            last_probe: Instant::now(),
            last_status: Vec::new(),
            recent_outcomes: Vec::new(),
            locked: false,
            degraded: false,
            split_acc: 0.0,
        }
    }
}

#[derive(Debug, Default)]
pub struct AggregateRouter {
    pub entries: HashMap<String, AggregateEntry>,
}

// Compare a fixed workload only, not an estimate of the actual request length.
// A recommendation is meaningful only when at least two candidates have evidence.
const SHADOW_OUTPUT_TOKENS: u32 = 512;
fn shadow_pick(
    reg: &crate::perf::PerfRegistry, candidates: &[AggregateCandidate],
    status: &[Option<bool>], active: usize, now: Instant,
) -> Option<(usize, f64)> {
    let mut eligible = candidates.iter().enumerate().skip(active).filter_map(|(i, c)| {
        if c.stale_source || status.get(i) == Some(&Some(false)) { return None; }
        reg.estimate_ms(c.account_id, &c.model, SHADOW_OUTPUT_TOKENS, now).map(|cost| (i, cost))
    });
    let first = eligible.next()?;
    let second = eligible.next()?;
    [first, second].into_iter().chain(eligible).min_by(|a, b| a.1.total_cmp(&b.1))
}

impl AggregateRouter {
    pub fn get_active(&self, alias: &str) -> usize {
        self.entries.get(alias).map(|e| e.active).unwrap_or(0)
    }

    /// 该别名当前的探活退避秒数。后台探活按别名各自排期时用（见
    /// `server::aggregate_probe`）—— 取全局最大值会让一个连续全失败的别名
    /// 把健康的别名一起拖慢，方向正好相反。
    pub fn get_backoff_secs(&self, alias: &str) -> u64 {
        self.entries.get(alias).map(|e| e.probe_backoff_secs).unwrap_or(0)
    }

    /// 距上次探该别名过了多少秒；从未探过则返回一个很大的值（= 立即可探）。
    pub fn secs_since_probe(&self, alias: &str, now: Instant) -> u64 {
        self.entries
            .get(alias)
            .map(|e| now.saturating_duration_since(e.last_probe).as_secs())
            .unwrap_or(u64::MAX / 2)
    }

    pub fn remove(&mut self, alias: &str) {
        self.entries.remove(alias);
    }

    /// C-B2：锁定/解锁。锁定只冻结「迁移」（三个 record_* no-op），不碰
    /// active 值本身 —— 手动指定的起点还在，解锁后探活从它开始择优。
    pub fn set_locked(&mut self, alias: &str, locked: bool, len: usize) {
        let e = self.ensure_entry(alias, len);
        e.locked = locked;
        // 加锁时清掉半截的 pending：否则解锁瞬间旧计数接着攒，老迁移穿过去。
        if locked {
            e.pending_target = None;
            e.confirm_count = 0;
            e.pending_started = None;
        }
    }

    pub fn is_locked(&self, alias: &str) -> bool {
        self.entries.get(alias).map(|e| e.locked).unwrap_or(false)
    }

    /// Current bounded traffic history for each candidate (aligned to `len`).
    /// Missing entries/candidates read as no attempts. Does not mutate state.
    pub fn candidate_history(&self, alias: &str, len: usize) -> Vec<CandidateHistory> {
        let Some(e) = self.entries.get(alias) else {
            return vec![CandidateHistory::default(); len];
        };
        (0..len)
            .map(|i| {
                let last_status = e.last_status.get(i).copied().flatten();
                let window = e.recent_outcomes.get(i);
                let attempts = window.map(|w| w.len() as u32).unwrap_or(0);
                let successes = window.map(|w| w.iter().filter(|&&ok| ok).count() as u32).unwrap_or(0);
                let success_rate = if attempts > 0 {
                    Some(successes as f64 / attempts as f64)
                } else {
                    None
                };
                CandidateHistory { last_status, attempts, successes, success_rate }
            })
            .collect()
    }

    /// True when the adaptive hysteresis latch is currently degraded.
    pub fn is_degraded(&self, alias: &str) -> bool {
        self.entries.get(alias).map(|e| e.degraded).unwrap_or(false)
    }

    /// 性能自适应分流：返回本请求应**先走**的下游候选下标。
    ///
    /// 只在 `adaptive_split` 开启且未锁定时由调用方调用。语义：
    /// - severity 越过 `T_START` 进入分流，跌到 `T_STOP` 以下停止（迟滞，防抖）；
    /// - 分流比例随 severity 线性升到 `max_spill`，用累加器实现确定性比例；
    /// - 目标只在 `active+1..len` 里选，跳过来源失效 / 最近失败的候选；
    /// - **不改变 `active`**，也不参与 3-confirm 迁移 —— 慢不是坏。
    pub fn split_roll(
        &mut self,
        alias: &str,
        active: usize,
        len: usize,
        severity: f64,
        max_spill: f64,
        candidates: &[AggregateCandidate],
    ) -> Option<usize> {
        use crate::perf::{T_FULL, T_START, T_STOP};
        let e = self.ensure_entry(alias, len);
        if !severity.is_finite() {
            e.degraded = false;
            e.split_acc = 0.0;
            return None;
        }
        let was = e.degraded;
        if severity >= T_START {
            e.degraded = true;
        }
        if severity <= T_STOP {
            e.degraded = false;
        }
        if e.degraded != was {
            if e.degraded {
                tracing::info!(
                    "⚠️ [agg:{}] 检测到主候选性能恶化 sev={:.2} → 开始性能分流（上限 {:.0}%）",
                    alias,
                    severity,
                    max_spill.clamp(0.0, 0.9) * 100.0
                );
            } else {
                tracing::info!(
                    "✅ [agg:{}] 主候选性能恢复 sev={:.2} → 停止性能分流",
                    alias,
                    severity
                );
            }
        }
        if !e.degraded {
            e.split_acc = 0.0;
            return None;
        }
        // 只在 active 之后找目标：绝不把流量分给已被降级掉的更靠前候选。
        let target = (active + 1..len).find(|&i| {
            candidates.get(i).map(|c| !c.stale_source).unwrap_or(false)
                && e.last_status.get(i).copied().flatten() != Some(false)
        });
        let Some(target) = target else {
            e.split_acc = 0.0;
            return None;
        };
        let p = max_spill.clamp(0.0, 0.9)
            * ((severity - T_STOP) / (T_FULL - T_STOP)).clamp(0.0, 1.0);
        if p <= 0.0 {
            return None;
        }
        e.split_acc += p;
        if e.split_acc >= 1.0 {
            e.split_acc -= 1.0;
            // Never block a routing decision waiting for telemetry, or modify its result.
            if let Ok(reg) = crate::perf::global().try_lock() {
                if let Some((suggested, ms)) = shadow_pick(&reg, candidates, &e.last_status, active, Instant::now()) {
                    tracing::info!(alias, active, target, suggested, estimated_ms = ms.round(),
                        output_tokens = SHADOW_OUTPUT_TOKENS, "[split-shadow] latency comparison");
                }
            }
            Some(target)
        } else {
            None
        }
    }

    /// C-A3：内存没有 entry 时用库里的 `active_idx` 播种（clamp：越界归 0，
    /// 与 C-A4 的 reset 语义一致）。`stored_locked` 同样要种下去（C-B2 的「重启恢复」
    /// 此前只恢复 active）—— 否则重启后到探活跑到那一轮之前，已锁定的别名在请求侧
    /// 是裸的。已有内存 entry 不动 —— 内存是运行时的真实位置，库只是重启后的起点。
    /// 返回 true 表示存量越界、调用点应把库回写为 0（ensure_entry 拿不到 pool，由调用点落库）。
    pub fn seed_active_if_absent(&mut self, alias: &str, stored: usize, len: usize, stored_locked: bool) -> bool {
        if self.entries.contains_key(alias) || len == 0 {
            return false;
        }
        let (active, need_reset) = if stored < len { (stored, false) } else { (0, true) };
        let mut e = AggregateEntry::default();
        e.active = active;
        e.locked = stored_locked;
        e.last_status = vec![None; len];
        e.recent_outcomes = vec![VecDeque::new(); len];
        self.entries.insert(alias.to_string(), e);
        need_reset
    }

    pub fn set_active(&mut self, alias: &str, target: usize, len: usize) -> bool {
        let e = self.ensure_entry(alias, len);
        if target >= len {
            return false;
        }
        if e.active == target && e.pending_target.is_none() {
            return false;
        }
        e.active = target;
        e.pending_target = None;
        e.confirm_count = 0;
        e.pending_started = None;
        e.probe_backoff_secs = PROBE_BACKOFF_BASE_SECS;
        e.last_probe = Instant::now();
        if target < e.last_status.len() {
            e.last_status[target] = Some(true);
        }
        true
    }

    fn ensure_entry(&mut self, alias: &str, len: usize) -> &mut AggregateEntry {
        let e = self.entries.entry(alias.to_string()).or_default();
        if e.last_status.len() != len {
            e.last_status.resize(len, None);
            e.recent_outcomes.resize_with(len, VecDeque::new);
        } else if e.recent_outcomes.len() != len {
            e.recent_outcomes.resize_with(len, VecDeque::new);
        }
        if e.active >= len && len > 0 {
            e.active = 0;
            e.pending_target = None;
            e.confirm_count = 0;
        }
        if let Some(pt) = e.pending_target {
            if pt >= len {
                e.pending_target = None;
                e.confirm_count = 0;
            }
        }
        e
    }

    fn note_outcome(e: &mut AggregateEntry, idx: usize, ok: bool) {
        if let Some(window) = e.recent_outcomes.get_mut(idx) {
            if window.len() == OUTCOME_WINDOW {
                window.pop_front();
            }
            window.push_back(ok);
        }
    }

    pub fn note_candidate_failure(&mut self, alias: &str, idx: usize, len: usize) {
        let e = self.ensure_entry(alias, len);
        if idx < e.last_status.len() {
            e.last_status[idx] = Some(false);
            Self::note_outcome(e, idx, false);
        }
    }

    pub fn note_candidate_success(&mut self, alias: &str, idx: usize, len: usize) {
        let e = self.ensure_entry(alias, len);
        if idx < e.last_status.len() {
            e.last_status[idx] = Some(true);
            Self::note_outcome(e, idx, true);
        }
    }

    /// Called when a request succeeds at `hit` (hit may equal active or downstream).
    /// 连续 3 次命中同一非 active 候选才迁移；命中 active 只中断**降级**方向的
    /// 计数（目标是 active 之后的候选），倾「更靠前」方向（目标在 active 之前，
    /// 唯一来源是 `record_request_all_failed` 的复位）不清零，否则兜底的持续流量
    /// 会把那条路攒的确认无限冲掉。
    /// `anchor_attempted` = 这一轮**真的尝试了锚点且它真的失败了**。被跳过不算
    /// （冷却 / 装不下 / max_tokens 不合规 / 账户不存在都是「没试过」，不是「坏了」）
    /// —— 否则一次 30 分钟的限流休息就能把主候选永久挤下线。见 dispatch 路径。
    /// C-B2：锁定后 no-op（只观察、不迁移）—— 命中 active 的清零/退避恢复
    /// 也一起冻结，否则锁定时请求仍在改状态机，"暂停"名存实亡。
    /// Returns true if V actually migrated.
    pub fn record_request_outcome(&mut self, alias: &str, hit: usize, len: usize, now: Instant, anchor_attempted: bool) -> bool {
        let e = self.ensure_entry(alias, len);
        if e.locked {
            return false;
        }
        if hit < e.last_status.len() {
            e.last_status[hit] = Some(true);
            Self::note_outcome(e, hit, true);
        }
        if hit == e.active {
            // 命中当前活跃：只中断**降级**方向（pending_target 在 active 之后）。
            //
            // 「更靠前」方向（pending_target < active，想把位置挪回更优候选）不能被兜底
            // 候选的成功清零：兜底成功只证明它能服务，不证明首选候选已经恢复或更差。
            // 清零会让持续流量把这条路上攒的确认无限冲掉 —— 首选明明活着，
            // 别名也会永远停在兜底上（2026-11-21 生产 `os`：降级后兜底每小时几百次
            // 成功反复打断，probe 连续 7 小时报 best=V0 也没能切回去）。
            // 探活侧的回升现在是 1 次确认（`CONFIRMATIONS_FOR_RECOVERY`），不会在这里
            // 攒等待；真正会走到这里的「更靠前」pending 只剩 `record_request_all_failed`
            // 那条 3 次确认的复位。
            let pending_is_downgrade = matches!(e.pending_target, Some(t) if t > e.active);
            if pending_is_downgrade {
                Self::break_pending(e);
            }
            e.probe_backoff_secs = PROBE_BACKOFF_BASE_SECS;
            return false;
        }
        if !anchor_attempted {
            // 锚点这一轮没被试过：记成功、不推进。
            return false;
        }
        // 命中下游候选：按同一 target 连续 3 次（且在窗口内）才切。
        // 请求侧只会从 `active..` 开始派发，命中的必然是**降级**方向。
        Self::advance_pending(e, alias, hit, now, CONFIRMATIONS_REQUIRED)
    }

    /// Called when a request exhausts all candidates (502). Treat as pending V=0.
    /// 同样要求连续 3 次才生效，不连续清零。
    /// C-B2：锁定后 no-op。
    /// Returns true if V migrated.
    pub fn record_request_all_failed(&mut self, alias: &str, len: usize, now: Instant, anchor_attempted: bool) -> bool {
        let e = self.ensure_entry(alias, len);
        if e.locked {
            return false;
        }
        if !anchor_attempted {
            // 锚点没被试过（例如正在冷却）→ 这一轮没有「全链失败」可言。
            return false;
        }
        // ponytail: 这里把没尝试过的候选（例如正在冷却）也标 false。只影响 UI 角标，
        // 不参与任何决策。要精确就得按本轮尝试集合逐个标，不值得。
        for v in e.last_status.iter_mut() {
            *v = Some(false);
        }
        if e.active == 0 {
            // 已在 0：无迁移，但「连续全失败」仍要 3 次（窗口内）才触发退避翻倍。
            // 中断（锚点成功过一次）由 record_request_outcome 的 break_pending 负责。
            if !Self::bump_pending(e, alias, 0, now, CONFIRMATIONS_REQUIRED) {
                return false;
            }
            Self::break_pending(e);
            e.probe_backoff_secs = (e.probe_backoff_secs * 2).min(PROBE_BACKOFF_MAX_SECS);
            return false;
        }
        // active != 0 且全失败：视为连续 3 次要求切回 0，中断则清零
        let switched = Self::advance_pending(e, alias, 0, now, CONFIRMATIONS_REQUIRED);
        if switched {
            e.probe_backoff_secs = (e.probe_backoff_secs * 2).min(PROBE_BACKOFF_MAX_SECS);
        }
        switched
    }

    /// Probe gives candidate V'.
    /// 位置可以上下走：`set_active` 的值只是**起点**，不是地板也不是上限。
    /// 此前（C-A1）这里拒绝 `v_prime < active`，等于把一次性的降级结果当成永久位置
    /// —— 探活看不见更优的候选，别名会永久停在付费兜底上，而 `/v1/models` 报的窗口
    /// 仍是 candidates[0] 的（两处语义打架）。要钉住某个位置用「锁定」（C-B2），
    /// 不是靠拒绝回升。
    /// C-B2：锁定后 no-op（后台探活也会跳过，这是请求侧探活都绕过内存直调
    /// 状态机时的兜底）。
    ///
    /// `fresh_evidence` = 这一轮的判活结论来自**本轮真的发出去的探活请求**。
    /// 判活还有两条不花请求的路（近期成功流量、信任窗口内的上次探活成功），
    /// 它们对**非活跃**候选读到的都是降级**之前**的旧证据 —— 拿它去抬回刚被
    /// 流量判死的候选，就是每轮探活一次的 ping-pong（回升只要 1 次确认，所以
    /// 这道门必须在这里守住）。非新鲜证据仍可作**降级**方向（3 次确认，
    /// 而且旧成功本来也不该把位置往下推），只是不能单独构成回升。
    /// Returns true if switched.
    pub fn record_probe_candidate(
        &mut self,
        alias: &str,
        v_prime: usize,
        len: usize,
        now: Instant,
        fresh_evidence: bool,
    ) -> bool {
        let e = self.ensure_entry(alias, len);
        if e.locked {
            return false;
        }
        if v_prime >= len && len > 0 {
            return false;
        }
        if v_prime == e.active {
            // 探测确认当前 V 健康：升降级等待均视为中断，清零
            Self::break_pending(e);
            e.last_probe = Instant::now();
            e.probe_backoff_secs = PROBE_BACKOFF_BASE_SECS;
            if v_prime < e.last_status.len() {
                e.last_status[v_prime] = Some(true);
            }
            return false;
        }
        // 探活的两个方向确认次数不同：更靠前 = 回升，只要 1 次；更靠后 = 降级，
        // 要 3 次硬证据。回升的证据只有探活能给（请求侧从 active.. 派发，打不到
        // 更靠前的候选），而探活每轮最多 1 次确认 —— 3 次 = 3 轮 ≈ 15 分钟，
        // 生产 `os` 实测 p50 913s。
        //
        // 回升还要求 `fresh_evidence`：不花请求的判活对这一侧是旧证据（见上）。
        // 没新鲜证据就不动状态机 —— 连 pending 都不碰，免得把一次真确认冲掉。
        let recovering = v_prime < e.active;
        let required = if recovering {
            CONFIRMATIONS_FOR_RECOVERY
        } else {
            CONFIRMATIONS_REQUIRED
        };
        if recovering && !fresh_evidence {
            // 旧证据仍算「活着」：不往下降、状态角标照常 —— 但绝不据此抬位置，
            // 也不动退避（退避描述的是「探过且全挂」，旧证据没提供这类新信息）。
            e.last_probe = Instant::now();
            if v_prime < e.last_status.len() {
                e.last_status[v_prime] = Some(true);
            }
            return false;
        }
        let switched = Self::advance_pending(e, alias, v_prime, now, required);
        e.last_probe = Instant::now();
        switched
    }

    /// 推进一次确认：窗口内才继续攒，超窗口从头计数（是从 1 重新开始，不是清零）。
    /// 返回是否达到 `required` 次。窗口判据只在这一处 —— 请求侧和探活侧共用同一个
    /// pending，所以「N 次」是 N 次观察，证据来源可以混合。
    ///
    /// `required` 由调用点按方向决定（见 [`CONFIRMATIONS_REQUIRED`] /
    /// [`CONFIRMATIONS_FOR_RECOVERY`]）：降级要 3 次硬证据，回升只要 1 次。
    /// `required <= 1` 时不套窗口 —— 单次确认没有「连续性」可言，套上只会让
    /// 一次本该生效的确认在窗口过期后反而被丢掉。
    fn bump_pending(e: &mut AggregateEntry, alias: &str, target: usize, now: Instant, required: u8) -> bool {
        if required <= 1 {
            e.pending_target = Some(target);
            e.pending_started = Some(now);
            e.confirm_count = 1;
            return true;
        }
        if e.pending_target == Some(target) {
            let started = e.pending_started.unwrap_or(now);
            if now.saturating_duration_since(started).as_secs() > PENDING_WINDOW_SECS {
                // 窗口判据是这条规则唯一能被观察到的地方 —— 以前它静默重置，
                // 线上看不出「3 次」到底是连着的还是跨了窗口。
                tracing::info!(
                    "🔀 [agg:{}] pending target {target} 跨过 {} 分钟窗口，之前攒的 {} 次作废，从 1 重新计数",
                    alias,
                    PENDING_WINDOW_SECS / 60,
                    e.confirm_count
                );
                e.pending_started = Some(now);
                e.confirm_count = 1;
                return false;
            }
            e.confirm_count = e.confirm_count.saturating_add(1);
        } else {
            e.pending_target = Some(target);
            e.pending_started = Some(now);
            e.confirm_count = 1;
        }
        e.confirm_count >= required
    }

    fn advance_pending(e: &mut AggregateEntry, alias: &str, target: usize, now: Instant, required: u8) -> bool {
        if !Self::bump_pending(e, alias, target, now, required) {
            return false;
        }
        e.active = target;
        Self::break_pending(e);
        e.probe_backoff_secs = PROBE_BACKOFF_BASE_SECS;
        if target < e.last_status.len() {
            e.last_status[target] = Some(true);
        }
        true
    }

    /// 中断：任何一次 active 成功（或被探活确认存活）就清零。
    fn break_pending(e: &mut AggregateEntry) {
        e.pending_target = None;
        e.confirm_count = 0;
        e.pending_started = None;
    }

    /// Snapshot for background loop (clone active map without holding lock long).
    pub fn snapshot_actives(&self) -> HashMap<String, usize> {
        self.entries
            .iter()
            .map(|(k, v)| (k.clone(), v.active))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// DB helpers
// ---------------------------------------------------------------------------

/// 状态机真正迁移后落库（此前只有手动 `set_active` 落库，所以重启会把运行时位置
/// 丢掉、回到手动起点）。只在确认次数成立时调用，频率很低（回升 1 次 / 降级 3 次）。
/// 写失败只打日志：内存已经切过去了，落库失败不能把一次成功的迁移变成错误。
pub async fn persist_active(pool: &SqlitePool, alias: &str, idx: usize) {
    if let Err(e) = sqlx::query("UPDATE aggregate_aliases SET active_idx = ? WHERE alias = ?")
        .bind(idx as i64)
        .bind(alias)
        .execute(pool)
        .await
    {
        tracing::warn!("🔀 [agg:{}] active_idx persist failed: {e}", alias);
    }
}

async fn find_aggregate_row(
    pool: &SqlitePool,
    alias: &str,
) -> anyhow::Result<Option<AggregateAliasRow>> {
    Ok(sqlx::query_as::<_, AggregateAliasRow>(
        "SELECT id, alias, candidates, interval_secs, upstream_api, first_byte_timeout_secs, active_idx, locked, adaptive_split, adaptive_max_spill_pct, created_at, updated_at FROM aggregate_aliases WHERE alias = ?",
    )
    .bind(alias)
    .fetch_optional(pool)
    .await?)
}

/// 一次查询判掉所有 `via_alias` 来源还在不在。
///
/// 没有别名候选时**一条查询都不发** —— 现存的聚合别名全是手工候选，热路径
/// （生产 ~43 req/s）不该为用不到的东西多付一次查询。
///
/// 查询失败时**不标**（宁可照常去试这个候选，也不要把一批好候选集体判成配置失效）：
/// 试了失败会被现有的「account not found」分支接住，比静默跳过更容易查。
async fn mark_stale_alias_sources(pool: &SqlitePool, candidates: &mut [AggregateCandidate]) {
    let names = referenced_aliases(candidates);
    let agg_names = referenced_aggregates(candidates);
    if names.is_empty() && agg_names.is_empty() {
        return;
    }
    let alive = match aliases_alive(pool, "model_aliases", &names).await {
        Some(v) => v,
        None => return,
    };
    let aggs_alive = match aliases_alive(pool, "aggregate_aliases", &agg_names).await {
        Some(v) => v,
        None => {
            // 聚合来源查不动时只跳过这批判定，普通别名那批照常标 —— 宁可少标，
            // 也不要把一批好候选集体判成配置失效（试了失败还有别兜底）。
            for c in candidates.iter_mut() {
                c.stale_via = c
                    .via_alias
                    .as_deref()
                    .filter(|via| !alive.contains(*via))
                    .map(|via| format!("alias '{via}'"));
                c.stale_source = c.stale_via.is_some();
            }
            return;
        }
    };
    for c in candidates.iter_mut() {
        // 两份来源都活着的候选最省事；只死一个时点名**死掉的那个**（两种标记可以
        // 同时存在：聚合拍平的候选会保留内部原来的 via_alias）。
        c.stale_via = c
            .via_alias
            .as_deref()
            .filter(|via| !alive.contains(*via))
            .map(|via| format!("alias '{via}'"))
            .or_else(|| {
                c.via_aggregate
                    .as_deref()
                    .filter(|via| !aggs_alive.contains(*via))
                    .map(|via| format!("aggregate alias '{via}'"))
            });
        c.stale_source = c.stale_via.is_some();
    }
}

/// `table` 里这些名字还有哪些活着；查询失败返回 `None`（调用方按「别标」处理）。
async fn aliases_alive(
    pool: &SqlitePool,
    table: &str,
    names: &[String],
) -> Option<std::collections::HashSet<String>> {
    if names.is_empty() {
        return Some(std::collections::HashSet::new());
    }
    let placeholders: Vec<String> = names.iter().map(|_| "?".to_string()).collect();
    // `table` 只来自本模块的两个常量调用点，不是用户输入。
    let sql = format!(
        "SELECT alias FROM {table} WHERE alias IN ({})",
        placeholders.join(",")
    );
    let mut query = sqlx::query(&sql);
    for name in names {
        query = query.bind(name);
    }
    match query.fetch_all(pool).await {
        Ok(rows) => {
            use sqlx::Row;
            Some(
                rows.iter()
                    .filter_map(|r| r.try_get::<String, _>("alias").ok())
                    .collect(),
            )
        }
        Err(e) => {
            tracing::warn!("检查聚合别名候选的来源失败（按原样继续）：{e}");
            None
        }
    }
}

pub async fn resolve_aggregate(
    pool: &SqlitePool,
    model_name: &str,
    router: &AggregateRouter,
) -> anyhow::Result<Option<AggregateResolution>> {
    let m = crate::dispatcher::sanitize_model_name(model_name);
    if m.is_empty() {
        return Ok(None);
    }
    // Ordinary alias takes precedence
    if crate::dispatcher::find_alias(pool, &m).await?.is_some() {
        return Ok(None);
    }
    // 聚合别名同样可能带着 `/v1/models` 广告的 `claude-` 前缀进来（见
    // dispatcher::strip_client_prefix），精确匹配落空时再去前缀重查一次。
    let row = match find_aggregate_row(pool, &m).await? {
        Some(row) => row,
        None => match crate::dispatcher::strip_client_prefix(&m) {
            Some(stripped) => match find_aggregate_row(pool, stripped).await? {
                Some(row) => row,
                None => return Ok(None),
            },
            None => return Ok(None),
        },
    };
    let mut candidates = parse_candidates(&row.candidates)?;
    mark_stale_alias_sources(pool, &mut candidates).await;
    // C-A3：内存无 entry（重启刚起来、探活还没跑到这一轮）时回退到库里的
    // active_idx，而不是 0 —— 否则重启后第一次请求永远从 0 开始，手动起点
    // 要等探活跑一轮才恢复。有 entry 时内存是真实位置，库只是起点。
    let stored = row.active_idx.unwrap_or(0).max(0) as usize;
    let active = match router.entries.get(&row.alias) {
        Some(_) => router.get_active(&row.alias),
        None => stored,
    };
    let active = if active < candidates.len() {
        active
    } else {
        0
    };
    let upstream_api = crate::upstream_api::UpstreamApi::from_str(row.upstream_api.as_deref().unwrap_or("chat"));
    Ok(Some(AggregateResolution {
        alias: row.alias,
        candidates,
        active,
        upstream_api,
        first_byte_timeout_secs: row.first_byte_timeout_secs.and_then(|v| u64::try_from(v).ok()),
        locked: row.locked.unwrap_or(0) == 1,
        adaptive_split: row.adaptive_split.unwrap_or(0) != 0,
        adaptive_max_spill_pct: row
            .adaptive_max_spill_pct
            .unwrap_or(50)
            .clamp(0, 90) as u8,
    }))
}

pub async fn get_account_by_id(
    pool: &SqlitePool,
    id: i64,
    encryption_secret: &str,
) -> anyhow::Result<Option<crate::adapters::Account>> {
    let row = sqlx::query(
        "SELECT id, alias, provider_id, api_key, base_url, anthropic_base_url, is_active, weight, openai_compatible, chat_endpoint, responses_endpoint, messages_endpoint, default_protocol, balance_provider, balance_auth, codex_auth_json, category FROM accounts WHERE id = ? AND is_active = 1 AND COALESCE(category, '') NOT IN ('dots','zen_free','zen-free')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    use sqlx::Row;
    let enc: String = row.try_get("api_key")?;
    let api_key = match crate::crypto::decrypt_api_key(&enc, encryption_secret) {
        Ok(k) => k,
        Err(_) => {
            tracing::warn!("failed to decrypt API key for account id={}", id);
            return Ok(None);
        }
    };
    let category = row.try_get::<Option<String>, _>("category").ok().flatten().unwrap_or_default();
    Ok(Some(crate::adapters::Account {
        id: row.try_get("id")?,
        alias: row.try_get("alias")?,
        provider_id: crate::dispatcher::normalize_account_provider_id(
            row.try_get("provider_id")?,
            &category,
        ),
        api_key,
        base_url: row.try_get("base_url").ok(),
        anthropic_base_url: row.try_get("anthropic_base_url").ok(),
        is_active: row.try_get::<i64, _>("is_active").unwrap_or(1),
        weight: row.try_get("weight").unwrap_or(1),
        openai_compatible: row.try_get("openai_compatible").unwrap_or(0),
        chat_endpoint: row.try_get("chat_endpoint").ok(),
        responses_endpoint: row.try_get("responses_endpoint").ok(),
        messages_endpoint: row.try_get("messages_endpoint").ok(),
        default_protocol: row.try_get("default_protocol").ok(),
        balance_provider: row.try_get::<Option<String>, _>("balance_provider").ok().flatten().unwrap_or_default(),
                balance_auth: row.try_get::<Option<String>, _>("balance_auth").ok().flatten().unwrap_or_default(),
                codex_auth_json: row.try_get::<Option<String>, _>("codex_auth_json").ok().flatten().unwrap_or_default(),
        category,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 手动 set_active 只是起点，不是地板也不是上限：探活判定更优的候选活着就该
    /// 把位置挪回去。（此前 C-A1 拒绝 `v_prime < active`，等于把一次性
    /// 的降级结果当成永久位置 —— 别名会永久停在付费兜底上。）
    /// 回升只要 1 次确认（2026-11-23）：再等 3 轮探活就是 15 分钟。
    #[test]
    fn the_anchor_can_move_back_above_a_manually_set_start() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        assert!(r.set_active("a", 2, 3));
        assert!(r.record_probe_candidate("a", 0, 3, t, true));
        assert_eq!(r.get_active("a"), 0);
    }

    /// 回升 1 次就够，降级仍要 3 次 —— 两个方向必须不对称，否则「积极抬回去」
    /// 会把「一次抖动就换掉主力」一起放开。
    #[test]
    fn promotion_and_demotion_require_different_confirmation_counts() {
        assert_eq!(CONFIRMATIONS_FOR_RECOVERY, 1);
        assert_eq!(CONFIRMATIONS_REQUIRED, 3);

        // 回升：一轮探活就抬回
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 2, 4);
        assert!(r.record_probe_candidate("a", 0, 4, t, true));

        // 降级：探活说更靠后的候选活着，3 轮才切
        let mut r = AggregateRouter::default();
        r.set_active("a", 0, 4);
        assert!(!r.record_probe_candidate("a", 2, 4, t, true));
        assert!(!r.record_probe_candidate("a", 2, 4, t + Duration::from_secs(300), true));
        assert!(r.record_probe_candidate("a", 2, 4, t + Duration::from_secs(600), true));
        assert_eq!(r.get_active("a"), 2);
    }

    /// 回升只认**本轮真探过**的证据：不花请求的判活（成功流量 / 信任窗口内的
    /// 旧探活成功）读到的是降级之前的旧结论，拿它抬回刚被流量判死的候选，就是
    /// 每轮探活一次的 ping-pong（回升只要 1 次确认）。旧证据仍允许「不打扰」。
    #[test]
    fn stale_evidence_cannot_promote_but_still_counts_as_alive() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 2, 4);
        // 旧证据说 0 活着：不迁移，也不进入 pending
        assert!(!r.record_probe_candidate("a", 0, 4, t, false));
        assert_eq!(r.get_active("a"), 2);
        assert!(r.entries.get("a").unwrap().pending_target.is_none());
        // 但还是被记成「活着」（UI 角标 / 不往下降）
        assert_eq!(r.entries.get("a").unwrap().last_status[0], Some(true));
        // 换成新鲜证据：一轮就抬回
        assert!(r.record_probe_candidate("a", 0, 4, t + Duration::from_secs(300), true));
        assert_eq!(r.get_active("a"), 0);
    }

    /// 3 次确认必须落在窗口内（从第一次确认起算）。超窗口从头计数。
    /// 这条只覆盖降级方向 —— 回升只要 1 次，没有「连续性」可言。
    #[test]
    fn pending_confirmations_expire_after_the_window() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(60), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 2);
        // 第 31 分钟：窗口已过 → 从头计数，不切
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(31 * 60), true));
        assert_eq!(r.get_active("a"), 0);
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 1);
        // 窗口内接着攒满 3 次才切
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(31 * 60 + 30), true));
        assert!(r.record_request_outcome("a", 2, 3, t + Duration::from_secs(31 * 60 + 60), true));
        assert_eq!(r.get_active("a"), 2);
    }

    /// 被跳过不是「坏了」：锚点在冷却时三个请求落到下游，不能推进计数。
    /// 真死的候选照样靠探活连续 3 轮确认切过去。
    #[test]
    fn a_skipped_anchor_is_not_migration_evidence() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        for k in 0..3 {
            assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(k * 10), false));
        }
        assert_eq!(r.get_active("a"), 0);
        assert!(r.entries.get("a").unwrap().pending_target.is_none());
    }

    /// 锚点成功一次就打断计数（失败 2 次 → 成功 → 重新从 1 开始）。
    #[test]
    fn a_success_at_the_anchor_breaks_the_count() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(10), true));
        assert!(!r.record_request_outcome("a", 0, 3, t + Duration::from_secs(20), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 0);
        assert_eq!(r.get_active("a"), 0);
        // 重新从 1 开始
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(30), true));
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(40), true));
        assert!(r.record_request_outcome("a", 2, 3, t + Duration::from_secs(50), true));
        assert_eq!(r.get_active("a"), 2);
    }

    /// 探活扫全表之后，best 比锚点更优就要把位置**往上**挪。此前探活范围是
    /// `0..=active` 且 `record_probe_candidate` 有个「不得比手动起点更优」的地板，
    /// 两处合起来把状态机钉成只能降。手动起点和自发迁移现在是同一回事；要钉住
    /// 位置用 `locked`（C-B2），不是靠拒绝回升。
    #[test]
    fn a_probe_best_better_than_the_anchor_moves_position_up() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 2, 3);
        assert!(r.record_probe_candidate("a", 0, 3, t, true));
        assert_eq!(r.get_active("a"), 0);
        // 抬上去之后 pending 已经清空（不留残余确认给下一轮）
        assert!(r.entries.get("a").unwrap().pending_target.is_none());
    }

    /// 兜底候选（active=1）的成功**不能**清掉「回升到 0」的确认。
    /// 生产形状：降级后 os 的持续流量全命中兜底，每轮探活攒的确认都被下一次
    /// 成功请求清零，probe 连续 7 小时报 best=V0 也回不去（2026-11-21）。
    ///
    /// 探活回升现在 1 次就生效、没有等待窗口可言，所以这条守卫的实际适用场景
    /// 是**请求侧的全链失败复位**（`record_request_all_failed` 攒的是
    /// 「升到 0」方向，同样要 3 次）。
    #[test]
    fn a_fallback_success_does_not_clear_an_upgrade_confirmation() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 1, 2);
        // 全链失败开始攒「复位到 0」的确认（回升方向）
        assert!(!r.record_request_all_failed("a", 2, t, true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 1);
        assert_eq!(r.entries.get("a").unwrap().pending_target, Some(0));
        // 兜底候选自己的成功流量（锚点=兜底，被真试过且成功）不清零它
        assert!(!r.record_request_outcome("a", 1, 2, t + Duration::from_secs(10), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 1);
        assert!(!r.record_request_all_failed("a", 2, t + Duration::from_secs(300), true));
        assert!(!r.record_request_outcome("a", 1, 2, t + Duration::from_secs(310), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 2);
        assert!(r.record_request_all_failed("a", 2, t + Duration::from_secs(600), true));
        assert_eq!(r.get_active("a"), 0);
    }

    /// 反方向保留：降级确认（目标在 active 之后）仍被锚点成功打断。
    #[test]
    fn an_anchor_success_still_breaks_a_downgrade_confirmation() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 1, 3);
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(10), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 2);
        assert!(!r.record_request_outcome("a", 1, 3, t + Duration::from_secs(20), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 0);
        assert!(r.entries.get("a").unwrap().pending_target.is_none());
        // 重新从 1 开始，不会凭前两次直接切
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(30), true));
        assert_eq!(r.get_active("a"), 1);
    }

    /// 探活明确说 active 就是最好的，**降级**确认照样清零 —— 那是真证据。
    #[test]
    fn a_probe_verdict_for_the_anchor_clears_a_switch_confirmation() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_active("a", 1, 3);
        // 请求侧攒了两条「降级到 2」的确认
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(10), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 2);
        // 探活说 active(1) 活着 → 清零
        assert!(!r.record_probe_candidate("a", 1, 3, t + Duration::from_secs(300), true));
        assert_eq!(r.entries.get("a").unwrap().confirm_count, 0);
        // 之后重新攒，不会凭前两条直接切
        assert!(!r.record_request_outcome("a", 2, 3, t + Duration::from_secs(310), true));
        assert_eq!(r.get_active("a"), 1);
    }

    /// C-A3/A4：重启播种—— 库值在界内则恢复，越界归 0 并要求调用点回写。
    /// 已有内存 entry 不动（内存是运行时的真实位置）。
    #[test]
    fn seed_active_restores_stored_value_and_reports_out_of_range() {
        let mut r = AggregateRouter::default();
        assert!(!r.seed_active_if_absent("a", 2, 3, false));
        assert_eq!(r.get_active("a"), 2);
        // 已有 entry：库里哪怕是别的值也不覆盖
        assert!(!r.seed_active_if_absent("a", 0, 3, false));
        assert_eq!(r.get_active("a"), 2);

        let mut r = AggregateRouter::default();
        assert!(r.seed_active_if_absent("b", 5, 3, false));
        assert_eq!(r.get_active("b"), 0);
    }

    /// 重启播种必须连 `locked` 一起恢复。此前只恢复 active：`locked` 只有两条路径
    /// 会写内存 —— 调 lock 接口，或探活跑到那一轮时从库同步。所以重启后到探活第一轮
    /// 之前，库里 `locked=1` 的别名在请求侧是裸的，会被照常迁移。
    /// 线上实测：`of` 的 lock 是 2026-10-15 设的，10-19 重启后 10:12 / 10:37 两次
    /// `V migrated` 都发生了。
    #[test]
    fn seeding_from_db_restores_the_lock_too() {
        let mut r = AggregateRouter::default();
        assert!(!r.seed_active_if_absent("a", 2, 3, true));
        assert_eq!(r.get_active("a"), 2);
        assert!(r.is_locked("a"), "库里锁着，播种就要把锁一起种上");
        // 锁着的别名即使被连中 3 次也不切
        let t = Instant::now();
        for k in 1..=3 {
            assert!(!r.record_request_outcome("a", 1, 3, t + Duration::from_secs(k * 10), true));
        }

        let mut r = AggregateRouter::default();
        assert!(!r.seed_active_if_absent("b", 0, 3, false));
        assert!(!r.is_locked("b"), "没锁的别名不能被凭空锁上");
    }

    /// C-B2：锁定时请求侧的升降级全部冻结 —— 下游连中 3 次也不切，
    /// 全失败也不回 0；解锁后恢复正常。
    #[test]
    fn locked_alias_freezes_migration() {
        let mut r = AggregateRouter::default();
        let t = Instant::now();
        r.set_locked("a", true, 3);
        assert!(r.is_locked("a"));
        // 下游连中 3 次：不迁移
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert_eq!(r.get_active("a"), 0);
        // 全失败：不回 0、不翻倍
        assert!(!r.record_request_all_failed("a", 3, t, true));
        assert_eq!(r.get_active("a"), 0);
        // 探活 V'：不启动 pending
        assert!(!r.record_probe_candidate("a", 1, 3, t, true));
        assert!(r.entries.get("a").unwrap().pending_target.is_none());

        // 解锁后恢复：下游 3 次切过去
        r.set_locked("a", false, 3);
        assert!(!r.is_locked("a"));
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(!r.record_request_outcome("a", 2, 3, t, true));
        assert!(r.record_request_outcome("a", 2, 3, t, true));
        assert_eq!(r.get_active("a"), 2);
    }

    // ----- 性能自适应分流 -----

    fn cands(n: usize) -> Vec<AggregateCandidate> {
        (0..n)
            .map(|i| AggregateCandidate {
                account_id: i as i64,
                model: format!("m{i}"),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn shadow_compares_fresh_peers_without_moving_traffic() {
        use crate::perf::{PerfRegistry, MIN_SAMPLES, STALE_AFTER};
        let now = Instant::now();
        let mut reg = PerfRegistry::new();
        let mut c = cands(4);
        let mut r = AggregateRouter::default();
        for (i, ms) in [800., 900., 200., 100.].into_iter().enumerate() {
            for _ in 0..MIN_SAMPLES {
                reg.record(i as i64, &c[i].model, ms, Some(50.), now);
            }
        }
        r.note_candidate_failure("a", 3, 4);
        let status = &r.entries["a"].last_status;
        assert_eq!(super::shadow_pick(&reg, &c, status, 0, now).unwrap().0, 2);
        assert!(super::shadow_pick(&reg, &c, status, 0, now + STALE_AFTER + std::time::Duration::from_secs(1)).is_none());
        c[2].stale_source = true;
        assert_eq!(super::shadow_pick(&reg, &c, status, 0, now).unwrap().0, 0);
        // The actual spill target must remain the first healthy backup.
        c[2].stale_source = false;
        assert_eq!((0..4).find_map(|_| r.split_roll("a", 0, 4, 5., 0.9, &c)), Some(1));
        assert_eq!(r.get_active("a"), 0);
    }

    #[test]
    fn split_roll_targets_only_downstream() {
        let mut r = AggregateRouter::default();
        let c = cands(3);
        // active=1 → 只可能分到 2，绝不分给 0。
        for _ in 0..20 {
            if let Some(t) = r.split_roll("a", 1, 3, 3.0, 0.9, &c) {
                assert_eq!(t, 2);
            }
        }
        // active 在末位时没有下游 → 不分流。
        for _ in 0..20 {
            assert!(r.split_roll("b", 2, 3, 3.0, 0.9, &c).is_none());
        }
    }

    #[test]
    fn split_roll_accumulator_matches_ratio() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        // severity=3.0、max_spill=0.5 → 每题 0.5，100 次应正好 50 次。
        let spilled = (0..100)
            .filter(|_| r.split_roll("a", 0, 2, 3.0, 0.5, &c).is_some())
            .count();
        assert_eq!(spilled, 50);
    }

    #[test]
    fn split_roll_hysteresis_between_thresholds() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        // 1.9 进入分流
        assert!(r.split_roll("a", 0, 2, 1.9, 0.9, &c).is_some() || r.entries["a"].degraded);
        assert!(r.entries["a"].degraded);
        // 1.5 在 [T_STOP, T_START) 区间：保持分流（迟滞内不退出）
        let spilled = (0..100)
            .filter(|_| r.split_roll("a", 0, 2, 1.5, 0.9, &c).is_some())
            .count();
        assert!(spilled > 0, "迟滞区间内应继续分流");
        assert!(r.entries["a"].degraded);
        // 1.2 < T_STOP：立即停止，且绝不再分流
        assert!(r.split_roll("a", 0, 2, 1.2, 0.9, &c).is_none());
        assert!(!r.entries["a"].degraded);
        for _ in 0..50 {
            assert!(r.split_roll("a", 0, 2, 1.2, 0.9, &c).is_none());
        }
    }

    #[test]
    fn split_roll_skips_failed_and_stale_targets() {
        let mut r = AggregateRouter::default();
        let mut c = cands(2);
        // 下游最近失败 → 不分流（慢至少还在服务，别把请求扔给已知坏节点）。
        r.note_candidate_failure("a", 1, 2);
        for _ in 0..20 {
            assert!(r.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        }
        // 下游来源失效 → 同样不分流。
        let mut r2 = AggregateRouter::default();
        c[1].stale_source = true;
        for _ in 0..20 {
            assert!(r2.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        }
    }

    #[test]
    fn split_roll_clamps_max_spill() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        // max_spill 超过 0.9 → 按 0.9 计，不是每题都分。
        let spilled = (0..100)
            .filter(|_| r.split_roll("a", 0, 2, 3.0, 5.0, &c).is_some())
            .count();
        // 累加器是 f64，100 次 0.9 相加可能因表示误差只触发 89 次。
        assert!((89..=90).contains(&spilled), "实际 {spilled}/100");
    }

    #[test]
    fn split_roll_non_finite_severity_is_safe() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        assert!(r.split_roll("a", 0, 2, f64::NAN, 0.5, &c).is_none());
        assert!(!r.entries["a"].degraded);
        for _ in 0..10 {
            // 再次进入恶化仍能正常工作（累加器没被 NaN 污染）。
            let _ = r.split_roll("a", 0, 2, 3.0, 0.5, &c);
        }
        assert!(r.entries["a"].split_acc.is_finite());
    }

    #[test]
    fn a_failed_spill_target_resumes_after_success_is_recorded() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        // 失败标记只影响"这一刻不往坏节点扔"，不是永久黑名单：派发成功路径和
        // 探活成功路径都会把它写回 Some(true)，分流随即恢复。
        r.note_candidate_failure("a", 1, 2);
        assert!(r.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        r.note_candidate_success("a", 1, 2);
        assert!(r.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        assert_eq!(r.split_roll("a", 0, 2, 3.0, 0.9, &c), Some(1));
    }

    #[test]
    fn recovery_clears_the_spill_accumulator() {
        let mut r = AggregateRouter::default();
        let c = cands(2);
        assert!(r.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        assert!(r.split_roll("a", 0, 2, 1.0, 0.9, &c).is_none());
        assert!(!r.entries["a"].degraded);
        assert_eq!(r.entries["a"].split_acc, 0.0);
        // 再次恶化不能因为上次残留的小数立刻连分两次。
        assert!(r.split_roll("a", 0, 2, 3.0, 0.9, &c).is_none());
        assert_eq!(r.split_roll("a", 0, 2, 3.0, 0.9, &c), Some(1));
    }
}
