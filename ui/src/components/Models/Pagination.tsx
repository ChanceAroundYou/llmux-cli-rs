import React from 'react';
import { useTranslation } from 'react-i18next';
import { ChevronLeft, ChevronRight } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { cn } from '@/lib/utils';

export type PaginationMeta = {
  page: number;
  totalPages: number;
  pageSize: number;
  totalItems: number;
  startIndex: number;
  endIndex: number;
  from: number;
  to: number;
  hasPrev: boolean;
  hasNext: boolean;
};

export function paginationMeta(totalItems: number, page: number, pageSize: number): PaginationMeta {
  const safeTotal = Number.isFinite(totalItems) ? Math.max(0, Math.floor(totalItems)) : 0;
  const safeSize = Number.isFinite(pageSize) ? Math.max(1, Math.floor(pageSize)) : 1;
  const totalPages = Math.max(1, Math.ceil(safeTotal / safeSize));
  const requested = Number.isFinite(page) ? Math.floor(page) : 1;
  const current = Math.min(totalPages, Math.max(1, requested));
  const startIndex = (current - 1) * safeSize;
  const endIndex = Math.min(safeTotal, startIndex + safeSize);
  return {
    page: current,
    totalPages,
    pageSize: safeSize,
    totalItems: safeTotal,
    startIndex,
    endIndex,
    from: safeTotal === 0 ? 0 : startIndex + 1,
    to: endIndex,
    hasPrev: current > 1,
    hasNext: current < totalPages,
  };
}

export function paginate<T>(items: readonly T[], page: number, pageSize: number): T[] {
  const meta = paginationMeta(items.length, page, pageSize);
  return items.slice(meta.startIndex, meta.endIndex);
}

export function Pagination({
  page,
  pageSize,
  totalItems,
  onPageChange,
  className,
}: {
  page: number;
  pageSize: number;
  totalItems: number;
  onPageChange: (page: number) => void;
  className?: string;
}) {
  const { t } = useTranslation();
  const meta = paginationMeta(totalItems, page, pageSize);
  if (meta.totalItems === 0 || meta.totalPages <= 1) return null;
  return (
    <div className={cn('flex items-center justify-between gap-2 text-xs text-muted-foreground', className)}>
      <span>
        {t('models.pagination.range', {
          defaultValue: '第 {{from}}-{{to}} 条，共 {{total}} 条',
          from: meta.from,
          to: meta.to,
          total: meta.totalItems,
        })}
      </span>
      <div className="flex items-center gap-1.5">
        <Button
          type="button"
          variant="outline"
          size="icon"
          className="h-7 w-7"
          onClick={() => onPageChange(meta.page - 1)}
          disabled={!meta.hasPrev}
          aria-label={t('models.pagination.prev', '上一页')}
        >
          <ChevronLeft size={14} />
        </Button>
        <span className="min-w-[76px] text-center">
          {t('models.pagination.page', {
            defaultValue: '第 {{page}} / {{total}} 页',
            page: meta.page,
            total: meta.totalPages,
          })}
        </span>
        <Button
          type="button"
          variant="outline"
          size="icon"
          className="h-7 w-7"
          onClick={() => onPageChange(meta.page + 1)}
          disabled={!meta.hasNext}
          aria-label={t('models.pagination.next', '下一页')}
        >
          <ChevronRight size={14} />
        </Button>
      </div>
    </div>
  );
}
