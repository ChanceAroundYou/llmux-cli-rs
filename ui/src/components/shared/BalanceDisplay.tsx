import { groupWindows, remainingPercent, windowTime, type BalanceResult } from '@/lib/balance';
import { cn } from '@/lib/utils';

function formatAbsMs(ms: number, english: boolean): string {
  const t = ms > 1e12 ? ms : ms * 1000;
  if (Number.isNaN(new Date(t).getTime())) return '';
  const cstMs = t + 8 * 3600 * 1000;
  const d = new Date(cstMs);
  const pad = (n: number) => String(n).padStart(2, '0');
  if (english) return `${pad(d.getUTCMonth() + 1)}/${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC+8`;
  return `${pad(d.getUTCMonth() + 1)}月${pad(d.getUTCDate())}日 ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
}

export function BalanceDetails({ balance, language = 'zh' }: { balance: BalanceResult; language?: string }) {
  const english = language.startsWith('en');
  const groups = groupWindows(balance.windows ?? []);
  // Older cached responses include summaries that repeat these exact windows.
  const rows = balance.provider === 'antigravity' && groups.length ? [] : balance.rows ?? [];
  const detail = groups.length && (balance.provider === 'antigravity' || balance.provider === 'chatgpt')
    ? undefined : balance.detail;

  return (
    <div className="space-y-2.5">
      {groups.map((g, gi) => (
        <div key={g.group || `__g${gi}`} className={cn(gi > 0 && 'pt-2.5 border-t border-border/40')}>
          {g.group && (
            <div className="mb-1.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">{g.group}</div>
          )}
          <div className="space-y-2.5">
            {g.windows.map((w, wi) => {
              const pct = Math.round(remainingPercent(w));
              const timeStr = w.resets_at ? formatAbsMs(w.resets_at, english) : '';
              return (
                <div key={`${w.label}-${wi}`} className="grid grid-cols-[5.5rem_3.5rem_minmax(0,1fr)] items-baseline gap-x-2 min-w-0">
                  <span className="text-xs font-semibold text-foreground break-words">{w.phase}</span>
                  <span className={cn('font-mono text-xs font-semibold tabular-nums shrink-0', w.exceeded ? 'text-muted-foreground' : 'text-success')}>{pct}%</span>
                  <span className="text-xs text-muted-foreground font-mono text-right">{timeStr ? windowTime(timeStr, w.time_kind, language) : english ? 'Time unavailable' : '时间未提供'}</span>
                </div>
              );
            })}
          </div>
        </div>
      ))}

      {rows.length > 0 && (
        <div className={cn((groups.length > 0 || detail) && 'pt-2.5 border-t border-border/40', 'space-y-1.5')}>
          {rows.map((row, i) => (
            <div key={`${row.label}-${i}`} className="flex items-baseline justify-between gap-3 text-xs">
              <span className="text-muted-foreground">{row.label}</span>
              <span className="font-mono font-medium text-foreground text-right">{row.value}</span>
            </div>
          ))}
        </div>
      )}

      {detail && <p className="text-xs leading-relaxed text-muted-foreground">{detail}</p>}

      {(balance.stale || balance.refresh_failed || balance.cached_at != null) && (
        <div className="pt-2 border-t border-border/40 text-[10px] text-muted-foreground">
          {english
            ? balance.refresh_failed ? 'Refresh failed, showing cached data' : balance.stale ? 'Stale data' : 'Cached'
            : balance.refresh_failed ? '刷新失败，当前显示缓存' : balance.stale ? '缓存数据' : '已缓存'}
          {balance.cached_at != null && ` · ${formatAbsMs(balance.cached_at, english)}`}
        </div>
      )}
    </div>
  );
}
