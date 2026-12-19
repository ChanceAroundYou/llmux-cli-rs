import React from 'react';
import { useTranslation } from 'react-i18next';
import {
  LayoutGrid,
  PauseCircle,
  RefreshCcw,
  Zap,
  RotateCcw,
  Ban,
  ChevronRight,
} from 'lucide-react';
import { CopyButton } from '@/components/CopyButton';
import { parseServerDate } from '@/utils/date';
import { fmtSec } from '@/utils/format';
import { cn } from '@/lib/utils';
import type { AvailableModel } from '@/stores/models';
import type { ModelHealthResult } from './types';
import { formatCooldownSeconds, useCooldownRemaining } from './CooldownCountdown';

export function formatContextLength(n: number): string {
  if (n >= 1_000_000) {
    const m = n / 1_000_000;
    return Number.isInteger(m) ? `${m}M` : `${m.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const k = n / 1_000;
    return Number.isInteger(k) ? `${k}K` : `${k.toFixed(1)}K`;
  }
  return `${n}`;
}

export interface ModelGridCardProps {
  model: AvailableModel;
  cardAccountId: number | null;
  cardResult?: ModelHealthResult;
  queueBusy: boolean;
  onTest: (modelId: string, providerId: string, accountId?: number) => void;
  onSetDisabled: (disabled: boolean) => void;
  onAssign: () => void;
}

export function ModelGridCard({
  model,
  cardAccountId,
  cardResult,
  queueBusy,
  onTest,
  onSetDisabled,
  onAssign,
}: ModelGridCardProps) {
  const { t, i18n } = useTranslation();
  const isPlaceholder = model.id?.endsWith('-models-unavailable');
  // 连续失败暂停中（方案 A）：整卡打灰。倒计时只在本卡内递减。
  const susp = cardResult?.suspension;
  const suspended = Boolean(susp?.suspended);
  const remainingSecs = useCooldownRemaining(suspended ? susp?.remaining_secs ?? 0 : 0);
  const cooldownText = remainingSecs > 0 ? formatCooldownSeconds(remainingSecs) : '';

  return (
    <div
      className={cn(
        "p-4 rounded-xl border bg-card hover:border-primary/40 transition-all group flex flex-col justify-between min-h-[160px]",
        isPlaceholder ? "border-dashed border-warning/30 bg-warning/5" : "border-border",
        suspended && "opacity-60 grayscale-[0.5] border-muted-foreground/20",
        model.disabled && "opacity-50 grayscale border-muted-foreground/20",
      )}
    >
      <div className="space-y-1">
        <div className="flex items-center justify-between">
          <span className="text-xs font-bold text-primary uppercase tracking-widest">{model.owned_by}</span>
          <div className="flex items-center gap-1.5">
            {suspended ? (
              // 暂停中优先显示暂停图标 —— 此前的红点会让人以为要立刻处理，
              // 但自动拨测已经停了，不需要任何动作。
              <span title={t('models.probeSuspendedHint', { defaultValue: '连续失败 {{n}} 次，已暂停自动拨测，{{t}} 后再试', n: susp?.failures ?? 0, t: cooldownText || '—' })}>
                <PauseCircle size={11} className="text-muted-foreground" />
              </span>
            ) : !isPlaceholder && cardResult?.loading ? (
              <RefreshCcw size={10} className="animate-spin text-muted-foreground" />
            ) : !isPlaceholder && cardResult ? (
              <div
                className={cn(
                  "w-1.5 h-1.5 rounded-full",
                  cardResult?.success
                    ? "bg-success shadow-[0_0_8px_rgba(34,197,94,0.6)]"
                    : "bg-destructive shadow-[0_0_8px_rgba(239,68,68,0.6)]"
                )}
                title={cardResult?.error}
              />
            ) : null}
            <LayoutGrid size={12} className="text-muted-foreground/30" />
          </div>
        </div>
        <div className="flex items-start justify-between gap-2">
          <div className="flex items-center gap-1.5 min-w-0">
            <h3 className="font-semibold text-sm tracking-tight line-clamp-2 leading-snug">{model.name || model.id}</h3>
            {model.context_length != null && model.context_length > 0 && (
              <span
                className="shrink-0 text-[10px] font-bold text-muted-foreground/60 bg-muted/50 border border-border/50 rounded px-1.5 py-0.5"
                title={`${t('models.contextLength')}: ${model.context_length.toLocaleString()}`}
              >
                {formatContextLength(model.context_length)}
              </span>
            )}
          </div>
          <CopyButton
            value={model.id}
            size={12}
            className="mt-0.5 opacity-40 hover:opacity-100 transition-opacity"
            title={t('models.actions.copyName')}
          />
        </div>
        <div className="flex items-center gap-2">
          {cardResult?.supported?.length ? (
            <span
              className="flex items-center gap-0.5"
              title={t('models.probeVia', '探测到该模型可用的上游协议，按 chat > messages > responses 排序（仅作提示，实际路由按别名配置）')}
            >
              {cardResult.supported.map((proto: string, idx: number) => (
                <span
                  key={proto}
                  className={cn(
                    "text-[10px] font-bold uppercase rounded px-1.5 py-0.5 border",
                    idx === 0
                      ? "text-primary/80 bg-primary/10 border-primary/30"
                      : "text-muted-foreground/50 bg-muted/40 border-border/50"
                  )}
                >
                  {proto.slice(0, 4)}
                </span>
              ))}
            </span>
          ) : cardResult?.via ? (
            <span className="text-[10px] font-bold uppercase text-muted-foreground/60 bg-muted/50 border border-border/50 rounded px-1.5 py-0.5">
              {cardResult.via.slice(0, 4)}
            </span>
          ) : null}
          {cardResult?.latency != null && (
            <span className="text-xs text-success font-bold">{fmtSec(cardResult.latency)}</span>
          )}
        </div>
        {!isPlaceholder && (
          // 两行高度**恒定占位**：出错时不再往下挤动布局。报错原文常常远超
          // 一行，层内滚动，之前 line-clamp-1 把关键信息截掉了。
          // 暂停中改为显示冷却倒计时 —— 那才是此刻需要知道的信息。
          suspended ? (
            <p className="text-xs text-muted-foreground font-medium h-8 overflow-hidden leading-4">
              {t('models.probeSuspended', { defaultValue: '已暂停自动拨测（连续失败 {{n}} 次）· {{t}} 后重试', n: susp?.failures ?? 0, t: cooldownText })}
            </p>
          ) : (
            <p
              className="text-xs text-destructive font-medium opacity-80 h-8 overflow-y-auto whitespace-pre-wrap break-words leading-4"
              title={cardResult?.error}
            >{cardResult?.error}</p>
          )
        )}
        {/* 限额进度条：只有厂商返回了 ratelimit 数据才显示 */}
        {(() => {
          const limits = cardResult?.limitsCache;
          const limitsUpdatedAt = cardResult?.limitsUpdatedAt;
          if (!limits) return null;
          const remaining = parseInt(limits['x-ratelimit-remaining-tokens'] ?? limits['x-quota-remaining'] ?? -1);
          const total = parseInt(limits['x-ratelimit-limit-tokens'] ?? limits['x-quota-total'] ?? -1);
          if (remaining < 0 || total <= 0) return null;
          const pct = Math.max(0, Math.min(100, (remaining / total) * 100));
          const color = pct > 50 ? 'bg-success' : pct > 15 ? 'bg-warning' : 'bg-destructive';
          return (
            <div className="mt-1.5 space-y-0.5">
              <div className="flex justify-between text-xs text-muted-foreground">
                <span>Tokens</span>
                <span>{remaining.toLocaleString()} / {total.toLocaleString()}</span>
              </div>
              <div className="h-1 w-full rounded-full bg-muted/50 overflow-hidden">
                <div
                  className={cn("h-full rounded-full transition-all duration-700", color)}
                  style={{ width: `${pct}%` }}
                />
              </div>
              {limitsUpdatedAt && (
                <div className="text-xs text-muted-foreground/40 text-right">
                  更新于 {parseServerDate(limitsUpdatedAt).toLocaleString(i18n.language, {
                    month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit'
                  })}
                </div>
              )}
            </div>
          );
        })()}
      </div>

      <div className="pt-3 mt-3 border-t border-border/40 flex items-center justify-between text-xs font-bold text-muted-foreground uppercase tracking-tighter">
        {isPlaceholder ? (
          <p className="text-xs text-warning font-normal normal-case truncate" title={(model as any).error}>{(model as any).error || t('models.apiUnavailable')}</p>
        ) : !model.disabled && (
          <button
            onClick={() => onTest(model.id, model.owned_by, cardAccountId ?? undefined)}
            // 刻意**不**因 suspended 而禁用：暂停只拦自动拨测，用户明确要
            // 单独测一次时照常放行（成功还会顺手解除暂停）。
            disabled={cardResult?.loading || queueBusy}
            className="flex items-center gap-1 hover:text-foreground transition-colors disabled:opacity-50"
          >
            <Zap size={12} className={cn(cardResult?.success && "text-warning")} />
            {cardResult?.loading ? t('models.testing') : t('models.testBtn')}
          </button>
        )}
        {!isPlaceholder && cardAccountId != null && (
          model.disabled ? (
            <button
              onClick={() => onSetDisabled(false)}
              disabled={queueBusy}
              className="flex items-center gap-1 text-muted-foreground hover:text-success transition-colors disabled:opacity-50"
              title={t('models.actions.enable', '解除禁用（恢复探测与曝光）')}
            >
              <RotateCcw size={12} />
              {t('models.enableBtn', '解除禁用')}
            </button>
          ) : (
            <button
              onClick={() => onSetDisabled(true)}
              disabled={queueBusy}
              className="flex items-center gap-1 text-muted-foreground hover:text-destructive transition-colors disabled:opacity-50"
              title={t('models.actions.disable', '禁用此模型（该账户不再探测/曝光，别名不受影响）')}
            >
              <Ban size={12} />
              {t('models.disableBtn', '禁用')}
            </button>
          )
        )}
        {!isPlaceholder && !model.disabled && (
          <button
            onClick={onAssign}
            className="flex items-center gap-1 text-primary hover:opacity-80 transition-opacity"
          >
            {t('models.actions.assign')}
            <ChevronRight size={12} />
          </button>
        )}
      </div>
    </div>
  );
}
