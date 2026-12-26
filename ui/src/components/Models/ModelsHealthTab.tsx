import React, { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCcw } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { parseServerDate } from '@/utils/date';
import { fmtSec } from '@/utils/format';
import { cn } from '@/lib/utils';
import { Pagination, paginate, paginationMeta } from './Pagination';
import { formatCooldownSeconds, useCooldownRemaining } from './CooldownCountdown';
import type { ModelHealthResult } from './types';

export type HealthAccount = {
  id: number | string;
  alias: string;
  provider_id?: string | null;
};

export type HealthRow = {
  key: string;
  accountId: number | null;
  accountAlias: string | null;
  providerId: string | null;
  model: string;
  result: ModelHealthResult;
};

export const HEALTH_PAGE_SIZE = 50;

export function parseHealthKey(key: string): { accountId: number | null; model: string } {
  const idx = key.indexOf(':');
  if (idx === -1) return { accountId: null, model: key };
  const prefix = key.slice(0, idx);
  if (prefix === 'na' || prefix === '') return { accountId: null, model: key.slice(idx + 1) };
  const accountId = Number(prefix);
  if (!Number.isFinite(accountId)) return { accountId: null, model: key };
  return { accountId, model: key.slice(idx + 1) };
}

export function buildHealthRows(
  testResults: Record<string, ModelHealthResult>,
  accounts: readonly HealthAccount[],
): HealthRow[] {
  const accountById = new Map<number, HealthAccount>();
  for (const account of accounts || []) {
    accountById.set(Number(account.id), account);
  }
  const rows: HealthRow[] = Object.entries(testResults || {}).map(([key, result]) => {
    const { accountId, model } = parseHealthKey(key);
    const account = accountId != null ? accountById.get(accountId) : undefined;
    return {
      key,
      accountId,
      accountAlias: account?.alias ?? null,
      providerId: account?.provider_id ?? null,
      model,
      result,
    };
  });
  rows.sort((a, b) => {
    const sa = a.result?.suspension?.suspended ? 0 : 1;
    const sb = b.result?.suspension?.suspended ? 0 : 1;
    if (sa !== sb) return sa - sb;
    const fa = a.result?.success ? 1 : 0;
    const fb = b.result?.success ? 1 : 0;
    if (fa !== fb) return fa - fb;
    const aa = a.accountAlias || '';
    const ab = b.accountAlias || '';
    return aa.localeCompare(ab) || a.model.localeCompare(b.model) || a.key.localeCompare(b.key);
  });
  return rows;
}

function formatHealthTime(value: string | undefined, language: string): string {
  if (!value) return '—';
  const date = parseServerDate(value);
  if (!date || Number.isNaN(date.getTime())) return value;
  return date.toLocaleString(language, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}

export function protocolEvidenceLabel(
  result: Pick<ModelHealthResult, 'supported' | 'unsupported' | 'historical' | 'protocolSources'>,
  language = 'en',
): string {
  const zh = language.toLowerCase().startsWith('zh');
  const label = (protocol: string, rejected: boolean) => {
    const source = result.historical ? undefined : result.protocolSources?.[protocol];
    const origin = source === 'traffic' ? (zh ? '真实请求' : 'traffic') : source === 'probe' ? (zh ? '拨测' : 'probe') : '';
    const suffix = rejected ? (zh ? ' 不支持' : ' unsupported') : '';
    return protocol + suffix + (origin ? (zh ? `（${origin}）` : ` (${origin})`) : '');
  };
  const evidence = [
    ...(result.supported ?? []).map(p => label(p, false)),
    ...(result.unsupported ?? []).map(p => label(p, true)),
  ].join(' · ');
  if (!evidence) return zh ? '未知' : 'Unknown';
  return result.historical ? (zh ? '历史记录：' : 'Historical: ') + evidence : evidence;
}

function useHealthRowDisplay(row: HealthRow) {
  const { t, i18n } = useTranslation();
  const susp = row.result?.suspension;
  const suspended = Boolean(susp?.suspended);
  const remainingSecs = useCooldownRemaining(suspended ? susp?.remaining_secs ?? 0 : 0);
  const cooldownText = formatCooldownSeconds(remainingSecs);

  let statusLabel: string;
  let statusClass: string;
  if (row.result?.loading) {
    statusLabel = t('models.testing');
    statusClass = 'text-muted-foreground';
  } else if (suspended) {
    statusLabel = t('models.health.suspended', '冷却中');
    statusClass = 'text-muted-foreground';
  } else if (row.result?.success) {
    statusLabel = t('models.health.ok', '正常');
    statusClass = 'text-success';
  } else {
    statusLabel = t('models.health.failed', '失败');
    statusClass = 'text-destructive';
  }

  const protocols = protocolEvidenceLabel(row.result, i18n.language);

  return {
    accountLabel: row.accountAlias || (row.accountId != null ? `#${row.accountId}` : '—'),
    error: row.result?.error,
    statusLabel,
    statusClass,
    protocols,
    latency: row.result?.latency != null ? fmtSec(row.result.latency) : '—',
    lastChecked: formatHealthTime(row.result?.lastChecked, i18n.language),
    cooldownLabel: suspended && remainingSecs > 0
      ? t('models.health.cooldown', '{{t}} 后可重试（连续失败 {{n}} 次）', {
        t: cooldownText,
        n: susp?.failures ?? 0,
      })
      : null,
  };
}

export function HealthRowView({ row }: { row: HealthRow }) {
  const { t } = useTranslation();
  const display = useHealthRowDisplay(row);

  return (
    <tr className="border-t border-border/60 align-top">
      <td className="px-3 py-2 text-xs text-muted-foreground whitespace-nowrap">
        {display.accountLabel}
        {row.providerId && <span className="block text-[10px] opacity-60">{row.providerId}</span>}
      </td>
      <td className="px-3 py-2 text-xs font-medium break-all">
        {row.model}
        {display.error && (
          <span className="block break-words text-[11px] font-normal text-destructive" title={display.error}>
            {display.error}
          </span>
        )}
      </td>
      <td className={cn('px-3 py-2 text-xs whitespace-nowrap', display.statusClass)}>
        {display.statusLabel}
        {display.cooldownLabel && (
          <span className="block whitespace-normal text-[11px] text-muted-foreground font-normal">
            {display.cooldownLabel}
          </span>
        )}
      </td>
      <td className="px-3 py-2 text-xs text-muted-foreground break-words">{display.protocols}</td>
      <td className="px-3 py-2 text-xs text-success font-bold whitespace-nowrap">{display.latency}</td>
      <td className="px-3 py-2 text-xs text-muted-foreground whitespace-nowrap">{display.lastChecked}</td>
    </tr>
  );
}

export function HealthCardView({ row }: { row: HealthRow }) {
  const { t } = useTranslation();
  const display = useHealthRowDisplay(row);

  return (
    <article className="rounded-xl border border-border bg-card p-3">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0 flex-1">
          <div className="break-words text-sm font-medium">{row.model}</div>
          {display.error && (
            <p className="mt-1 break-words text-[11px] text-destructive">{display.error}</p>
          )}
        </div>
        <div className={cn('shrink-0 text-right text-xs font-medium', display.statusClass)}>
          <div>{display.statusLabel}</div>
          {display.cooldownLabel && (
            <div className="mt-0.5 max-w-[9rem] whitespace-normal text-[11px] font-normal text-muted-foreground">
              {display.cooldownLabel}
            </div>
          )}
        </div>
      </div>
      <dl className="mt-2 grid grid-cols-2 gap-x-3 gap-y-1.5 border-t border-border/60 pt-2 text-xs">
        <div className="min-w-0">
          <dt className="text-[10px] uppercase tracking-wider text-muted-foreground">{t('models.health.account', '账户')}</dt>
          <dd className="break-words text-muted-foreground">
            {display.accountLabel}
            {row.providerId && <span className="block text-[10px] opacity-60">{row.providerId}</span>}
          </dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[10px] uppercase tracking-wider text-muted-foreground">{t('models.health.protocol', '协议')}</dt>
          <dd className="break-words text-muted-foreground">{display.protocols}</dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[10px] uppercase tracking-wider text-muted-foreground">{t('models.health.latency', '耗时')}</dt>
          <dd className="break-words text-success font-bold">{display.latency}</dd>
        </div>
        <div className="min-w-0">
          <dt className="text-[10px] uppercase tracking-wider text-muted-foreground">{t('models.health.lastChecked', '最近检查')}</dt>
          <dd className="break-words text-muted-foreground">{display.lastChecked}</dd>
        </div>
      </dl>
    </article>
  );
}

export function ModelsHealthTab({
  testResults,
  accounts,
  isRefreshing,
  onRefresh,
}: {
  testResults: Record<string, ModelHealthResult>;
  accounts: readonly HealthAccount[];
  isRefreshing?: boolean;
  onRefresh?: () => void;
}) {
  const { t } = useTranslation();
  const [page, setPage] = useState(1);
  const rows = useMemo(() => buildHealthRows(testResults, accounts), [testResults, accounts]);
  const summary = useMemo(() => {
    let ok = 0;
    let failed = 0;
    let suspended = 0;
    let loading = 0;
    for (const row of rows) {
      if (row.result?.loading) loading += 1;
      else if (row.result?.suspension?.suspended) suspended += 1;
      else if (row.result?.success) ok += 1;
      else failed += 1;
    }
    return { total: rows.length, ok, failed, suspended, loading };
  }, [rows]);
  const meta = paginationMeta(rows.length, page, HEALTH_PAGE_SIZE);
  const visibleRows = paginate(rows, page, HEALTH_PAGE_SIZE);

  return (
    <div className="space-y-4">
      <div className="flex flex-col gap-2 px-1 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0">
          <h2 className="text-xs font-semibold text-muted-foreground uppercase tracking-[0.2em] flex items-center gap-2">
            {t('models.health.title', '健康状态')}
          </h2>
          <p className="mt-1 text-xs text-muted-foreground">
            {t('models.health.subtitle', '按账户与模型隔离的最近拨测 / 真实流量健康结果')}
          </p>
        </div>
        {onRefresh && (
          <Button variant="outline" size="sm" onClick={onRefresh} disabled={isRefreshing} className="self-start sm:self-auto">
            <RefreshCcw size={14} className={cn(isRefreshing && 'animate-spin')} />
            {t('models.actions.refresh')}
          </Button>
        )}
      </div>

      <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
        {[
          [t('models.health.total', '总计'), summary.total, 'text-foreground'],
          [t('models.health.ok', '正常'), summary.ok, 'text-success'],
          [t('models.health.failed', '失败'), summary.failed, 'text-destructive'],
          [t('models.health.suspended', '冷却中'), summary.suspended, 'text-muted-foreground'],
          [t('models.testing'), summary.loading, 'text-muted-foreground'],
        ].map(([label, value, tone]) => (
          <div key={String(label)} className="rounded-lg border border-border bg-card px-3 py-2">
            <div className="text-[10px] font-bold uppercase tracking-wider text-muted-foreground">{label}</div>
            <div className={cn('mt-0.5 text-lg font-semibold tabular-nums', tone)}>{value}</div>
          </div>
        ))}
      </div>

      {rows.length === 0 ? (
        <div className="py-16 text-center border-2 border-dashed border-border rounded-3xl">
          <p className="text-sm text-muted-foreground font-medium italic">
            {t('models.health.empty', '暂无健康记录，刷新或拨测后出现')}
          </p>
        </div>
      ) : (
        <>
          <div className="space-y-2 md:hidden">
            {visibleRows.map(row => <HealthCardView key={row.key} row={row} />)}
          </div>
          <div className="hidden overflow-x-auto rounded-xl border border-border bg-card md:block">
            <table className="w-full min-w-[720px] border-collapse text-left">
              <thead className="bg-muted/30 text-[10px] uppercase tracking-wider text-muted-foreground">
                <tr>
                  <th className="px-3 py-2 font-semibold">{t('models.health.account', '账户')}</th>
                  <th className="px-3 py-2 font-semibold">{t('models.health.model', '模型')}</th>
                  <th className="px-3 py-2 font-semibold">{t('models.health.status', '状态')}</th>
                  <th className="px-3 py-2 font-semibold">{t('models.health.protocol', '协议')}</th>
                  <th className="px-3 py-2 font-semibold">{t('models.health.latency', '耗时')}</th>
                  <th className="px-3 py-2 font-semibold">{t('models.health.lastChecked', '最近检查')}</th>
                </tr>
              </thead>
              <tbody>
                {visibleRows.map(row => <HealthRowView key={row.key} row={row} />)}
              </tbody>
            </table>
          </div>
          <Pagination
            page={meta.page}
            pageSize={HEALTH_PAGE_SIZE}
            totalItems={rows.length}
            onPageChange={setPage}
          />
        </>
      )}
    </div>
  );
}
