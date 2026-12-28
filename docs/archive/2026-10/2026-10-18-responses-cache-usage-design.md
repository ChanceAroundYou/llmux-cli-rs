## 目标（一句话）

统一 Responses 与 Chat/Anthropic 双向转换中的缓存用量语义，保证 `cache_read_input_tokens` 在流式、非流式转换中一致往返且不重复计入新输入。

## 架构（涉及模块、数据流、接口定义）

边界语义沿用 llmux 的 4-store-3-display 合约：Anthropic canonical `input_tokens` 表示新输入，`cache_read_input_tokens` 独立表示缓存读取；Responses/OpenAI 原始 `input_tokens`/`prompt_tokens` 是总输入，缓存读数从总数中拆出。Responses 的 `input_tokens_details.cached_tokens` 与 `cache_read_input_tokens` 都是缓存读数。创建缓存量对 OpenAI-compatible/Responses 固定为 0。

现有入口：`anthropic_openai::cache_usage_from_openai` 被 Responses 转换器与服务路由复用；非流式 Responses→Anthropic 走 `responses_resp_to_anthropic_resp`；流式走 `ResponsesToAnthropicConverter::{feed,finish}`；Anthropic→Responses 的非流式反向转换走 `anthropic_resp_to_responses_resp`。本次工作区两处修改分别涉及 canonical cache 字段优先级/负值归零，以及反向非流式输出缓存明细、流式 usage 归一化。

## 任务拆分

| ID | 文件 | 操作 | 说明 |
|---|---|---|---|
| T1 | `crates/llmux-core/src/proxy/anthropic_openai.rs`、`crates/llmux-core/tests/anthropic_openai_contract.rs` | 修改 | 钉住 canonical 字段优先级、负值归零与缺省创建量行为。 |
| T2 | `crates/llmux-core/src/proxy/responses.rs` | 修改 | 规范化 Responses→Anthropic 流式 usage，并确保反向非流式 usage 带缓存详情。 |
| T3 | `crates/llmux-core/src/proxy/responses.rs` | 修改 | 增加 Responses 双向流式/非流式缓存用量合约测试。 |

## 每个 Task 详细设计

### T1 — canonical 缓存用量字段

- 涉及文件：
  - 修改 `/home/xiaokubao/projects/llmux/crates/llmux-core/src/proxy/anthropic_openai.rs`
  - 修改 `/home/xiaokubao/projects/llmux/crates/llmux-core/tests/anthropic_openai_contract.rs`
- 函数签名保持：`pub fn cache_usage_from_openai(usage: &Value) -> (i64, i64)`。
- 规则：存在可解析整数 `cache_read_input_tokens` 时优先作为 authoritative canonical 值，负值归零；`cache_creation_input_tokens` 缺失或负值归零。否则按既有 vendor 顺序解析缓存读数，最终归零负值；OpenAI-compatible 创建量仍为 0。
- 不做：不新增别名字段；不把 `prompt_cache_miss_tokens` 计作创建量；不调整既有 vendor 字段优先级。
- 验收：测试覆盖 canonical 与 vendor 字段冲突、canonical 负值、创建量缺省/负值、既有各供应商字段；`cargo test -p llmux-core --test anthropic_openai_contract` 全绿。

### T2 — Responses 两个方向的 usage 保真

- 涉及文件：修改 `/home/xiaokubao/projects/llmux/crates/llmux-core/src/proxy/responses.rs`。
- 函数签名保持：`anthropic_resp_to_responses_resp(anth: &Value, model: &str) -> Value`；`ResponsesToAnthropicConverter::finish(&mut self) -> Vec<String>`；`ResponsesToAnthropicConverter::usage_cache(&self) -> (i64, i64)`。
- 规则：
  1. Anthropic→Responses 非流式响应将 `cache_read_input_tokens` 映射到 `usage.input_tokens_details.cached_tokens`，并保持总 `input_tokens` 不扣除此缓存值，因为 Anthropic canonical input 是新输入。
  2. Responses→Anthropic 流式终止时读取 `input_tokens`（回退 `prompt_tokens`）与 `output_tokens`（回退 `completion_tokens`），所有读数非负；缓存读数通过共享解析器取值并非负；Anthropic `input_tokens = max(raw_input - cache_read, 0)`；creation 按共享解析器固定为 0。
  3. 输出完整 canonical usage 字段，即使没有上游 usage 也输出零值，保持已修改路径的确定结构。
- 不做：不变更计费数据库/服务层、不改变 Responses 输入转换、不把缓存读数折入输出 token、不引入新依赖。
- 验收：Responses→Anthropic 流尾事件包含 4 个 canonical 字段；上游传 canonical 与 `input_tokens_details.cached_tokens` 冲突时 canonical 优先；总输入小于缓存读数时新输入为 0；旧 prompt/completion 字段回退正确。

### T3 — 端到端转换合约

- 涉及文件：修改 `/home/xiaokubao/projects/llmux/crates/llmux-core/src/proxy/responses.rs`（现有测试模块）。
- 函数签名无新增公共 API；测试直接调用现有纯转换器和转换函数。
- 参数依据：以现有既定计数语义构造小整数样例，无新增业务阈值。
- 不做：不触发真实上游请求；不改测试框架/依赖；不复制服务路由测试。
- 验收：分别覆盖非流式 Anthropic→Responses 的 cached_tokens 映射、Responses→Anthropic 非流式已有缓存读取映射、Responses→Anthropic 流式usage；断言 `input_tokens + cache_read_input_tokens` 与上游总输入相等（当总输入≥缓存读数），并断言创建量为 0。运行 `~/.cargo/bin/cargo test -p llmux-core` 全绿。

## 自检

- 无 TBD/TODO。
- 全部阈值来源为现有字段语义，未新增数值阈值。
- 每个任务涉及文件不超过 3 个；预计每文件改动不超过 300 行。
- 注意：工作区已有修改是设计输入，不得覆盖或回退；本轮只写规格文档。当前 `cargo test -p llmux-core` 已实际通过（185 单元测试及所有契约测试）；`git diff --check` 通过。现有编译警告为 `gateway_contract.rs` 未使用导入，与本需求无关。
