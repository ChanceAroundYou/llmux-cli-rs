import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Plus, Zap, Layers } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { cn } from '@/lib/utils';

export function AddMenu({
  onCreateAlias,
  onCreateAggregate,
  className,
}: {
  onCreateAlias: () => void;
  onCreateAggregate: () => void;
  className?: string;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setOpen(false);
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  const choose = (handler: () => void) => {
    setOpen(false);
    handler();
  };

  return (
    <div ref={rootRef} className={cn('relative', className)}>
      <Button
        type="button"
        variant="default"
        size="sm"
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen(prev => !prev)}
      >
        <Plus size={16} />
        {t('models.addMenu.label', '新增')}
      </Button>
      {open && (
        <div
          role="menu"
          className="absolute right-0 z-50 mt-1.5 w-72 rounded-lg border border-border bg-popover p-1.5 text-popover-foreground shadow-lg"
        >
          <button
            type="button"
            role="menuitem"
            className="flex w-full items-start gap-2 rounded-md px-2.5 py-2 text-left hover:bg-muted focus:bg-muted focus:outline-none"
            onClick={() => choose(onCreateAlias)}
          >
            <Zap size={15} className="mt-0.5 shrink-0 text-primary" />
            <span className="min-w-0">
              <span className="block text-sm font-medium">{t('models.createAlias')}</span>
              <span className="mt-0.5 block text-xs text-muted-foreground">
                {t('models.addMenu.aliasHint', '新建普通别名：可绑定账户 / 重定向到模型或聚合别名，并设置下游模式与超时')}
              </span>
            </span>
          </button>
          <button
            type="button"
            role="menuitem"
            className="flex w-full items-start gap-2 rounded-md px-2.5 py-2 text-left hover:bg-muted focus:bg-muted focus:outline-none"
            onClick={() => choose(onCreateAggregate)}
          >
            <Layers size={15} className="mt-0.5 shrink-0 text-primary" />
            <span className="min-w-0">
              <span className="block text-sm font-medium">{t('models.aggregateAlias')}</span>
              <span className="mt-0.5 block text-xs text-muted-foreground">
                {t('models.addMenu.aggregateHint', '新建聚合别名：多候选轮转 / 故障转移，可引用普通别名与聚合别名')}
              </span>
            </span>
          </button>
        </div>
      )}
    </div>
  );
}
