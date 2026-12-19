export const strategies = ['direct', 'fallback', 'adaptive'] as const;
export type Strategy = typeof strategies[number];

export type RouteDraft =
  | { alias: string; kind: 'ordinary' }
  | { alias: string; kind: 'aggregate'; adaptiveSplit: boolean };

export function routeDraft(name: string, strategy: Strategy): RouteDraft | null {
  const alias = name.trim();
  if (!alias) return null;
  return strategy === 'direct'
    ? { alias, kind: 'ordinary' as const }
    : { alias, kind: 'aggregate' as const, adaptiveSplit: strategy === 'adaptive' };
}

export const DOWNSTREAM_MODES = ['default', 'chat', 'responses', 'messages'] as const;
export type DownstreamMode = typeof DOWNSTREAM_MODES[number];

export function normalizeMode(value: unknown): DownstreamMode {
  return typeof value === 'string' && (DOWNSTREAM_MODES as readonly string[]).includes(value)
    ? value as DownstreamMode
    : 'chat';
}

export const downstreamLabelKey = (mode: string) => `models.downstream.${mode}`;
export const downstreamHintKey = (mode: string) => `models.downstreamHint.${mode}`;

/// 账户是否支持某协议：default 不调用（调用方已跳过）
export const supports = (acc: any, proto: string): boolean =>
  proto === 'chat' ? !!acc?.chat_endpoint
  : proto === 'responses' ? !!acc?.responses_endpoint
  : !!acc?.messages_endpoint;

/// 固定端点账户的下游协议不是可选项 —— `supports` 会照端点字段回答，而这些账户的
/// 端点由后端钉死（codex → responses，gemini-pro / Antigravity → chat），
/// 所以这里单独判：别让表单给出一个存不下来的选择。混合绑定时返回 null。
export const fixedProtocolFor = (acc: any): 'chat' | 'responses' | null =>
  acc?.category === 'codex' ? 'responses'
  : acc?.category === 'gemini-pro' ? 'chat'
  : null;

/// 别名没配 first_byte_timeout_secs 时后端实际用的值。
/// 与 `crates/llmux-core/src/adapters/mod.rs` 的 `FIRST_BYTE_TIMEOUT_SECS` 一致；
/// 这里只用于「显示生效值」，不参与请求构造 —— 改了后端要同步改这里。
export const DEFAULT_FIRST_BYTE_TIMEOUT_SECS = 30;

export const FIXED_TIMEOUT_MAX_SECS = 600;

export function strategyForRoute(kind: 'ordinary' | 'aggregate', adaptiveSplit = false): Strategy {
  if (kind === 'ordinary') return 'direct';
  return adaptiveSplit ? 'adaptive' : 'fallback';
}

export function routeKindForStrategy(strategy: Strategy): 'ordinary' | 'aggregate' {
  return strategy === 'direct' ? 'ordinary' : 'aggregate';
}

export function sameRouteStrategy(route: { kind: 'ordinary' | 'aggregate'; adaptiveSplit?: boolean }, strategy: Strategy): boolean {
  return routeKindForStrategy(strategy) === route.kind
    && (strategy === 'direct' || ((strategy === 'adaptive') === !!route.adaptiveSplit));
}

export type OrdinaryDraft = {
  id?: number | null;
  alias: string;
  target: string;
  provider: string;
  selectedAccountIds: number[];
  preferredAccountId: number | null;
  downstreamMode: string;
  firstByteTimeoutSecs: number | null;
};

export type AggregateCandidateDraft = {
  account_id: number | '';
  model: string;
  alias_ref?: string;
  aggregate_ref?: string;
  via_alias?: string;
  via_aggregate?: string;
  upstream_api?: string;
  first_byte_timeout_secs?: number;
};

export type AggregateDraft = {
  id?: number | null;
  alias: string;
  downstreamMode: string;
  candidates: AggregateCandidateDraft[];
  intervalSecs?: number;
  firstByteTimeoutSecs: number | '';
  adaptiveSplit: boolean;
  adaptiveMaxSpillPct: number;
};

export type StoredRoute =
  | { kind: 'ordinary'; id?: number | null; alias: string }
  | { kind: 'aggregate'; id?: number | null; alias: string };
