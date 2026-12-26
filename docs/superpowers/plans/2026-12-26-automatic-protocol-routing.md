# Automatic protocol routing Implementation Plan

**Goal:** 自动选择每个候选的协议，客户端不改调用方式。

**Architecture:** Core 负责端点、能力和协议排序。Server 负责请求保真、重放边界和记账，UI 不参与协议决策。

**Tech Stack:** Rust / axum / SQLite / React / TypeScript

**Spec:** `docs/superpowers/specs/2026-12-26-automatic-protocol-routing-design.md`

## Global Constraints

不手动覆盖、不改变候选优先级、不新增外呼。最多 8192 条能力，成功 24h、拒绝 30min；最多 3N+2 次连接。只用本地 mock。

## Review Focus

- 同账户的不同模型不共享协议拒绝。
- 旧协议字段不能继续影响嵌套引用。
- 协议拒绝携带 usage 时必须停止。
- 流开始后不拼接第二次生成。
- 老日志缺路径不从配置推测。

## 1. 能力和探活（Sonnet）
- [x] `protocol.rs` 测模型隔离、时限、乱序和端点约束；`probe.rs` 测未知不覆盖成功。
- [x] `plan_protocols(Option<Protocol>, &Account, &str) -> Vec<Protocol>` 与 `observe_protocol(&Account, &str, Protocol, bool, Instant)` 共享证据。接 `aggregate_probe.rs`。
- [x] `cargo test --offline -p llmux-core --lib -- protocol probe` 通过后提交。

## 2. 旧配置兼容（Sonnet）
- [x] `aggregate_alias_candidate_contract` 将冲突用例改为允许保存，断言引用链不受旧字段影响。
- [x] `aggregate.rs`、`dispatcher.rs`、`routes/models/` 去掉继承与过滤，读写兼容值 `default`。
- [x] `cargo test --offline --test aggregate_alias_candidate_contract --test aggregate_candidate_contract` 通过后提交。

## 3. 请求执行（主线）
- [x] `responses_failed_body_contract` 覆盖明确拒绝、备用模型、未知错误及带 usage 停止，断言实际请求数量。
- [x] `routes/v1/openai.rs` 和 `compat.rs` 从原始请求重建，普通与聚合共用计划、预算和终止判定，流式在提交前完成选择。
- [x] `cargo test --offline --test responses_failed_body_contract --test e2e_protocol_split --test aggregate_stream_failure_contract` 通过后提交。

## 4. UI 与日志（Haiku + 主线）
- [x] `ui/tests` 覆盖旧字段不再提交及历史路径为空。
- [x] `RouteEditor.tsx`、账户、模型、日志移除强制项；服务端输出可空 `protocol_path`。
- [x] `node --test --test-concurrency=1 tests/*.test.mjs`、隔离构建、日志合约通过后提交。
