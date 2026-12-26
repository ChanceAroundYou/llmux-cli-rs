import React from 'react';
import { tokenLimit } from '@/lib/balance';
import { parseServerDate } from '@/utils/date';
import { cn } from '@/lib/utils';
import type { ModelHealthResult } from './types';

export function ModelLimits({ result, language }: {
  result?: Pick<ModelHealthResult, 'limitsCache' | 'limitsUpdatedAt'>;
  language: string;
}) {
  const limit = tokenLimit(result?.limitsCache);
  if (!limit) return null;
  const { remaining, total, pct } = limit;
  const limitsUpdatedAt = result?.limitsUpdatedAt;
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
          {language.startsWith('zh') ? '更新于' : 'Updated'} {parseServerDate(limitsUpdatedAt).toLocaleString(language, {
            month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit'
          })}
        </div>
      )}
    </div>
  );
}
