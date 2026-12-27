import type { ModelHealthResult } from './types';

export const healthKey = (accountId: number | null | undefined, model: string) => `${accountId ?? 'na'}:${model}`;

type HealthRow = Pick<ModelHealthResult, 'latency' | 'error' | 'supported' | 'unsupported' | 'via' | 'historical' | 'suspension'> & {
  account_id: number;
  model: string;
  success: number | boolean;
  last_checked?: ModelHealthResult['lastChecked'];
  limits_cache?: unknown;
  limits_cache_updated_at?: string;
  protocol_sources?: ModelHealthResult['protocolSources'];
};

export type AccountLimits = Record<string, { limits_cache: unknown; limits_cache_updated_at?: string | null }>;

export function expandCompactHealthRows(rows: HealthRow[], accountLimits: AccountLimits = {}): HealthRow[] {
  return rows.map(row => {
    const limits = accountLimits[String(row.account_id)];
    return limits ? { ...row, limits_cache: limits.limits_cache, limits_cache_updated_at: limits.limits_cache_updated_at ?? undefined } : row;
  });
}

export function mergeHealthRows(previous: Record<string, ModelHealthResult>, rows: HealthRow[], accountLimits: AccountLimits = {}) {
  const next = { ...previous };
  for (const row of expandCompactHealthRows(rows, accountLimits)) {
    const key = healthKey(row.account_id, row.model);
    if (next[key]?.loading) continue;
    const supported = Array.isArray(row.supported) ? row.supported : undefined;
    next[key] = {
      success: Boolean(row.success), latency: row.latency, error: row.error,
      lastChecked: row.last_checked, limitsCache: row.limits_cache,
      limitsUpdatedAt: row.limits_cache_updated_at, suspension: row.suspension ?? null,
      via: supported?.[0] ?? row.via ?? null, supported,
      unsupported: Array.isArray(row.unsupported) ? row.unsupported : undefined,
      historical: row.historical, protocolSources: row.protocol_sources,
    };
  }
  return next;
}

type QueueProgress = { current: number; total: number; isRunning: boolean; scope?: string };

export function healthPollChanged(previous: QueueProgress | undefined, next: QueueProgress) {
  return !previous || !next.isRunning || previous.scope !== next.scope ||
    previous.current !== next.current || previous.total !== next.total;
}

export function subscribeVisibleInterval(refresh: () => void, ms: number, page = document) {
  let timer: ReturnType<typeof setInterval> | undefined;
  function sync(resume: boolean) {
    clearInterval(timer);
    if (page.hidden) return;
    timer = setInterval(refresh, ms);
    if (resume) refresh();
  }
  const changed = () => sync(true);
  page.addEventListener('visibilitychange', changed);
  sync(false);
  return () => {
    clearInterval(timer);
    page.removeEventListener('visibilitychange', changed);
  };
}
