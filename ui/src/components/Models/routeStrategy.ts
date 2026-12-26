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
  firstByteTimeoutSecs: number | null;
};

export type AggregateCandidateDraft = {
  account_id: number | '';
  model: string;
  alias_ref?: string;
  aggregate_ref?: string;
  via_alias?: string;
  via_aggregate?: string;
  first_byte_timeout_secs?: number;
};

export type AggregateDraft = {
  id?: number | null;
  alias: string;
  candidates: AggregateCandidateDraft[];
  intervalSecs?: number;
  firstByteTimeoutSecs: number | '';
  adaptiveSplit: boolean;
  adaptiveMaxSpillPct: number;
};

export type StoredRoute =
  | { kind: 'ordinary'; id?: number | null; alias: string }
  | { kind: 'aggregate'; id?: number | null; alias: string };
