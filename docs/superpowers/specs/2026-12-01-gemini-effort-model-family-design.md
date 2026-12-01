# gemini-pro 按 effort 聚合模型家族

日期：2026-12-01

## 意图

Antigravity 账户的模型清单把同一模型的思考档位拆成多个独立 id：
`gemini-4-hydrogen-low/-medium/-high/-xhigh`、`gemini-3.8-flash-low/...`。
模型页和别名选择器因此出现大量只差后缀的行。希望只暴露一个名字，由请求里的
reasoning effort 决定实际调用哪个变体。这一层属于 **provider 内部**，别名仍是
普通别名，绑定家族名即可，不新增别名层级。

## 决策

- **展示层折叠**：模型列表把 `family-{low,medium,high,xhigh}` 合并为 `family`。
  `account_model_cache`、路由和探活继续保存/使用上游真实 id；折叠只发生在
  API 响应上，避免缓存丢失变体信息。
- **请求时选档**：`code_assist::build_request` 读取 Gemini body 的
  `generationConfig.thinkingConfig.thinkingBudget`。
  - 未带预算 → `medium`（用户确认的默认档）。
  - ≤ 2048 → low；≤ 12000 → medium；≤ 24000 → high；> 24000 → xhigh。
  - 请求档位不可用时按最近的低档回落；没有更低档才用最近的高档。
- **xhigh 必须可区分**：OpenAI `reasoning_effort=xhigh` 映射
  `thinkingBudget=32768`（high 保持 16384），否则永远选不中 `-xhigh`。
- **单点控制**：只有在重写成变体时才移除 `thinkingBudget`，保留
  `includeThoughts` 等其它字段。
- **独立模型不折叠**：`sonar`、`tiered-*` 不是 effort 档位，继续作为独立模型
  暴露；已经绑定具体变体（如 `gemini-4-hydrogen-high`）的旧别名行为不变。
- **诊断**：路由日志打印 `🧬 [账户] 家族名 + effort 档位 → 实际变体`；
  `usage_logs.model` 记实际变体（`ProviderRequest.upstream_model`），
  `requested_model` 仍是客户端请求名，客户端响应里的 `model` 保持家族名。

## 非目标

- 不自动创建别名，不改变「裸 `gemini-*` 必须显式绑定 gemini-pro 账户」的规则。
- 不改上游请求协议、认证或 Antigravity 端点。
- 不处理用户对家族名做 disable 的语义（禁用仍按原始模型 id 生效）。

## 验证

- 纯函数：预算→档位、最近低档回落、`sonar`/`tiered` 不折叠、缓存 id 过滤
  disabled 行、移除预算保留其它 thinking 选项。
- 契约：`build_request` 用缓存中的变体把家族名改写成实际 id；无 effort 时选
  medium；显式变体别名和 `sonar` 不被改写。
- 全量 `cargo test` 通过后部署，再用真实请求确认日志中的实际变体。