export interface BalanceWindow {
  label: string;
  percent?: number;
  group?: string | null;
  period?: 'five_hour' | 'daily' | 'weekly' | 'monthly' | 'rolling' | 'custom';
  remaining_percent?: number;
  resets_at?: number;
  exceeded?: boolean;
  time_kind?: 'expiry' | 'reset';
}

export interface BalanceRow { label: string; value: string }

export interface BalanceResult {
  provider: string;
  ok: boolean;
  summary?: string;
  detail?: string;
  windows?: BalanceWindow[];
  rows?: BalanceRow[];
  error?: string;
  cached_at?: number;
  stale?: boolean;
  refresh_failed?: boolean;
}

const PERIOD_LABELS: Record<NonNullable<BalanceWindow['period']>, string> = {
  five_hour: '5小时',
  daily: '今日',
  weekly: '本周',
  monthly: '本月',
  rolling: '滚动',
  custom: '自定义',
};

const PERIOD_ORDER: Record<NonNullable<BalanceWindow['period']>, number> = {
  five_hour: 0, daily: 1, rolling: 2, weekly: 3, monthly: 4, custom: 5,
};

function legacyPeriod(phase: string): NonNullable<BalanceWindow['period']> {
  if (/^5\s*小时$/.test(phase)) return 'five_hour';
  if (/每日|今日|本日|天/.test(phase)) return 'daily';
  if (phase.includes('周')) return 'weekly';
  if (phase.includes('月')) return 'monthly';
  if (phase.includes('滚动')) return 'rolling';
  return 'custom';
}

const groupOrder = (group: string) => !group ? 0 : /gemini|google/i.test(group) ? 1 : 2;

export function groupWindows(windows: BalanceWindow[]) {
  const groups = new Map<string, (BalanceWindow & { phase: string; period: NonNullable<BalanceWindow['period']> })[]>();
  for (const w of windows) {
    const i = w.label.lastIndexOf(' · ');
    const legacyGroup = i < 0 ? '' : w.label.slice(0, i);
    const raw = i < 0 ? w.label : w.label.slice(i + 3);
    const group = w.group == null ? legacyGroup : w.group;
    const period = w.period ?? legacyPeriod(raw);
    const preserveDuration = period === 'custom' && /^\d+\s*(秒|分钟|小时|天|周|月)$/.test(raw);
    const phase = w.period && !preserveDuration ? PERIOD_LABELS[w.period]
      : raw === '每周' ? '本周' : raw === '5 小时' ? '5小时' : raw;
    const items = groups.get(group) ?? [];
    items.push({ ...w, group, period, phase });
    groups.set(group, items);
  }
  return [...groups].map(([group, items]) => ({
    group, windows: items.sort((a, b) => PERIOD_ORDER[a.period] - PERIOD_ORDER[b.period]),
  })).sort((a, b) => groupOrder(a.group) - groupOrder(b.group));
}

export function remainingPercent(window: BalanceWindow): number {
  return window.remaining_percent ?? window.percent ?? 0;
}

export function balanceUrl(id: number, force = false): string {
  return `/api/accounts/${id}/balance${force ? '?force=true' : ''}`;
}

export function parseBalanceResponse(payload: any): BalanceResult {
  const balance = payload?.balance && typeof payload.balance === 'object' ? payload.balance : payload;
  return {
    ...balance,
    windows: balance?.provider === 'opencode' ? balance.windows?.map((w: BalanceWindow) => ({
      ...w, remaining_percent: w.remaining_percent ?? (w.percent == null ? undefined : 100 - w.percent),
    })) : balance?.windows,
    cached_at: payload?.cached_at ?? balance?.cached_at,
    stale: payload?.stale ?? balance?.stale,
    refresh_failed: payload?.refresh_failed ?? balance?.refresh_failed,
  } as BalanceResult;
}

export function windowTime(time: string, kind?: BalanceWindow['time_kind'], language = 'zh') {
  if (time && language.startsWith('en')) return `${kind === 'expiry' ? 'Expires at' : 'Resets at'} ${time}`;
  return time ? `${kind === 'expiry' ? '过期于' : '重置于'} ${time}` : '—';
}

export type BalanceStatus = 'fresh' | 'stale' | 'failed' | 'refresh_failed' | 'disabled' | 'unknown';

const statusLabels = {
  fresh: ['余额已更新', 'Balance updated'],
  stale: ['余额缓存已过期', 'Balance cache expired'],
  failed: ['余额查询失败', 'Balance query failed'],
  refresh_failed: ['余额刷新失败，显示缓存', 'Balance refresh failed, showing cache'],
  disabled: ['未启用余额查询', 'Balance checks disabled'],
  unknown: ['', ''],
} satisfies Record<BalanceStatus, [string, string]>;

export function balanceStatusLabel(status: BalanceStatus | undefined, language: string, live?: BalanceResult) {
  if (live) {
    status = !live.ok ? 'failed' : live.refresh_failed ? 'refresh_failed' : live.stale ? 'stale' : 'fresh';
  }
  return statusLabels[status ?? 'unknown']?.[language?.toLowerCase().startsWith('zh') ? 0 : 1] ?? '';
}

export function tokenLimit(headers?: Record<string, unknown>) {
  const count = (value: unknown) => typeof value === 'number' ||
    (typeof value === 'string' && /^\d+$/.test(value)) ? Number(value) : NaN;
  for (const [left, cap] of [['x-ratelimit-remaining-tokens', 'x-ratelimit-limit-tokens'], ['x-quota-remaining', 'x-quota-total']]) {
    const remaining = count(headers?.[left]);
    const total = count(headers?.[cap]);
    if (Number.isSafeInteger(remaining) && remaining >= 0 && Number.isSafeInteger(total) && total > 0) {
      return { remaining, total, pct: Math.min(100, remaining / total * 100) };
    }
  }
  return null;
}
