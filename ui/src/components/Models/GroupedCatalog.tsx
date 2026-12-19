import React, { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ChevronDown, ChevronRight } from 'lucide-react';
import type { AvailableModel } from '@/stores/models';
import type { ModelHealthResult } from './types';
import { ModelGridCard, formatContextLength, type ModelGridCardProps } from './ModelGridCard';
import { Pagination, paginate, paginationMeta } from './Pagination';
import { cn } from '@/lib/utils';

// 同名模型分组：跨账户同 id 的模型归入一组，展开后按账户渲染原卡片。
// 搜索、分组分页、默认折叠都在本文件内完成；文案内建中英双语，不依赖 locale 改动。
// 性能：折叠组不渲染 ModelGridCard / 不调用 resolveCard；分页按组切页，组不会被拆开。

export type CatalogLanguage = 'zh' | 'en';

export interface GroupedCatalogCopy {
  expand: string;
  collapse: string;
  expandAll: string;
  collapseAll: string;
  account: string;
  accounts: string;
  group: string;
  groups: string;
  entry: string;
  entries: string;
  disabled: string;
  contextLengthTitle: string;
  emptyNoAccounts: string;
  emptyNoModels: string;
}

const COPY: Record<CatalogLanguage, GroupedCatalogCopy> = {
  zh: {
    expand: '展开账户',
    collapse: '收起账户',
    expandAll: '展开全部',
    collapseAll: '收起全部',
    account: '{{count}} 个账户',
    accounts: '{{count}} 个账户',
    group: '{{count}} 个模型',
    groups: '{{count}} 个模型',
    entry: '{{count}} 条账户模型',
    entries: '{{count}} 条账户模型',
    disabled: '{{count}} 个已禁用',
    contextLengthTitle: '最大上下文长度：{{value}}',
    emptyNoAccounts: '未连接任何账户',
    emptyNoModels: '未找到匹配的模型',
  },
  en: {
    expand: 'Show accounts',
    collapse: 'Hide accounts',
    expandAll: 'Expand all',
    collapseAll: 'Collapse all',
    account: '{{count}} account',
    accounts: '{{count}} accounts',
    group: '{{count}} model',
    groups: '{{count}} models',
    entry: '{{count}} account entry',
    entries: '{{count}} account entries',
    disabled: '{{count}} disabled',
    contextLengthTitle: 'Max context length: {{value}}',
    emptyNoAccounts: 'No accounts connected',
    emptyNoModels: 'No matching models found',
  },
};

export function normalizeCatalogLanguage(language?: string | null): CatalogLanguage {
  return (language ?? '').trim().toLowerCase().startsWith('zh') ? 'zh' : 'en';
}

export function catalogCopyFor(language?: string | null): GroupedCatalogCopy {
  return COPY[normalizeCatalogLanguage(language)];
}

export function fillCatalogCopy(template: string, count: number): string {
  return template.replace(/\{\{\s*count\s*\}\}/g, String(count));
}

function compareDisabledLast(a: AvailableModel, b: AvailableModel): number {
  return Number(Boolean(a.disabled)) - Number(Boolean(b.disabled));
}

export function normalizeCatalogQuery(search?: string | null): string {
  return (search ?? '').trim().toLowerCase();
}

export function catalogModelMatches(model: AvailableModel, normalizedQuery: string): boolean {
  if (!normalizedQuery) return true;
  const id = typeof model.id === 'string' ? model.id.toLowerCase() : '';
  const name = typeof model.name === 'string' ? model.name.toLowerCase() : '';
  const owner = typeof model.owned_by === 'string' ? model.owned_by.toLowerCase() : '';
  // 保留原目录搜索口径（id / owned_by），并把展示名 name 一并纳入。
  return id.includes(normalizedQuery) || name.includes(normalizedQuery) || owner.includes(normalizedQuery);
}

/** 现有目录搜索/排序语义的纯函数版本：禁用项稳定排在后面。 */
export function filterCatalogModels(models: readonly AvailableModel[], search?: string | null): AvailableModel[] {
  const q = normalizeCatalogQuery(search);
  return models.filter(model => catalogModelMatches(model, q)).sort(compareDisabledLast);
}

/** 分组身份：同一模型 id 跨账户视为同名模型；缺 id 时退回展示名，再退回账户占位。 */
export function catalogModelGroupKey(model: AvailableModel): string {
  const id = typeof model.id === 'string' ? model.id.trim() : '';
  if (id) return id;
  const name = typeof model.name === 'string' ? model.name.trim() : '';
  if (name) return `name:${name.toLowerCase()}`;
  const owner = typeof model.owned_by === 'string' ? model.owned_by.trim() : '';
  return `owner:${owner}`;
}

export interface ModelGroup {
  key: string;
  id: string;
  name: string;
  contextLength: number | null;
  accounts: string[];
  models: AvailableModel[];
  enabledCount: number;
  disabledCount: number;
  hasPlaceholder: boolean;
}

interface MutableGroup {
  key: string;
  id: string;
  name: string;
  contextLength: number | null;
  accountSet: Set<string>;
  accounts: string[];
  models: AvailableModel[];
  enabledCount: number;
  disabledCount: number;
  hasPlaceholder: boolean;
}

/** 把模型按同 id 分组；保持首次出现顺序，组内启用项在前，整组全禁用的沉底。 */
export function groupCatalogModels(models: readonly AvailableModel[]): ModelGroup[] {
  const map = new Map<string, MutableGroup>();
  for (const model of models) {
    const key = catalogModelGroupKey(model);
    let group = map.get(key);
    if (!group) {
      const displayId = typeof model.id === 'string' ? model.id.trim() : '';
      const displayName = typeof model.name === 'string' ? model.name.trim() : '';
      group = {
        key,
        id: displayId || displayName || (typeof model.owned_by === 'string' ? model.owned_by.trim() : ''),
        name: '',
        contextLength: null,
        accountSet: new Set<string>(),
        accounts: [],
        models: [],
        enabledCount: 0,
        disabledCount: 0,
        hasPlaceholder: false,
      };
      map.set(key, group);
    }
    if (!group.name) {
      const display = typeof model.name === 'string' ? model.name.trim() : '';
      if (display) group.name = display;
    }
    if (model.owned_by) {
      if (!group.accountSet.has(model.owned_by)) {
        group.accountSet.add(model.owned_by);
        group.accounts.push(model.owned_by);
      }
    }
    if (typeof model.context_length === 'number' && Number.isFinite(model.context_length) && model.context_length > 0) {
      group.contextLength = group.contextLength == null
        ? model.context_length
        : Math.max(group.contextLength, model.context_length);
    }
    if (model.disabled) group.disabledCount += 1;
    else group.enabledCount += 1;
    if (typeof model.id === 'string' && model.id.endsWith('-models-unavailable')) {
      group.hasPlaceholder = true;
    }
    group.models.push(model);
  }

  return Array.from(map.values())
    .map(group => ({
      key: group.key,
      id: group.id || group.key,
      name: group.name || group.id || group.key,
      contextLength: group.contextLength,
      accounts: group.accounts,
      models: [...group.models].sort(compareDisabledLast),
      enabledCount: group.enabledCount,
      disabledCount: group.disabledCount,
      hasPlaceholder: group.hasPlaceholder,
    }))
    .sort((a, b) => Number(a.enabledCount === 0) - Number(b.enabledCount === 0));
}

export interface GroupedCatalogData {
  filteredModels: AvailableModel[];
  groups: ModelGroup[];
}

export function buildGroupedCatalog(models: readonly AvailableModel[], search?: string | null): GroupedCatalogData {
  const filteredModels = filterCatalogModels(models, search);
  return { filteredModels, groups: groupCatalogModels(filteredModels) };
}

export function paginateCatalogGroups(
  groups: readonly ModelGroup[],
  page: number,
  pageSize: number,
): ModelGroup[] {
  return paginate(groups, page, pageSize);
}

export type GroupDefaultExpanded = 'auto' | 'all' | 'none';

/** auto：单账户组默认展开（与旧卡片一致），多账户同名组默认折叠按需展开。 */
export function defaultGroupExpanded(
  group: Pick<ModelGroup, 'models'>,
  mode: GroupDefaultExpanded = 'auto',
): boolean {
  if (mode === 'all') return true;
  if (mode === 'none') return false;
  return group.models.length <= 1;
}

export interface GroupCardResolution {
  accountId: number | null;
  result?: ModelHealthResult;
}

export interface GroupedCatalogProps {
  models: readonly AvailableModel[];
  search?: string;
  page: number;
  pageSize?: number;
  onPageChange: (page: number) => void;
  /** 复用父页现有的账户/健康解析（healthKey 由父页维护，组件不直接读写 store）。 */
  resolveCard: (model: AvailableModel) => GroupCardResolution;
  queueBusy: boolean;
  onTest: ModelGridCardProps['onTest'];
  onSetDisabled: (model: AvailableModel, accountId: number | null, disabled: boolean) => void;
  onAssign: (model: AvailableModel) => void;
  isLoading?: boolean;
  hasAccounts?: boolean;
  emptyState?: React.ReactNode;
  defaultExpanded?: GroupDefaultExpanded;
  language?: string;
  className?: string;
}

const DEFAULT_CATALOG_GROUP_PAGE_SIZE = 20;

export function GroupedCatalog({
  models,
  search = '',
  page,
  pageSize = DEFAULT_CATALOG_GROUP_PAGE_SIZE,
  onPageChange,
  resolveCard,
  queueBusy,
  onTest,
  onSetDisabled,
  onAssign,
  isLoading = false,
  hasAccounts = true,
  emptyState,
  defaultExpanded = 'auto',
  language,
  className,
}: GroupedCatalogProps) {
  const { i18n } = useTranslation();
  const activeLanguage = language ?? i18n?.resolvedLanguage ?? i18n?.language;
  const copy = catalogCopyFor(activeLanguage);

  const { filteredModels, groups } = useMemo(
    () => buildGroupedCatalog(models, search),
    [models, search],
  );
  const meta = useMemo(
    () => paginationMeta(groups.length, page, pageSize),
    [groups.length, page, pageSize],
  );
  const pageGroups = useMemo(
    () => paginateCatalogGroups(groups, meta.page, pageSize),
    [groups, meta.page, pageSize],
  );

  // 只记录用户显式覆盖的展开状态；未覆盖的组按 defaultExpanded 决定。
  const [expandedOverrides, setExpandedOverrides] = useState<Record<string, boolean>>({});
  const isGroupExpanded = (group: ModelGroup): boolean => {
    const override = expandedOverrides[group.key];
    return override != null ? override : defaultGroupExpanded(group, defaultExpanded);
  };
  const toggleGroup = (group: ModelGroup) => {
    const next = !isGroupExpanded(group);
    setExpandedOverrides(prev => ({ ...prev, [group.key]: next }));
  };
  const setPageExpanded = (expanded: boolean) => {
    setExpandedOverrides(prev => {
      const next = { ...prev };
      for (const group of pageGroups) next[group.key] = expanded;
      return next;
    });
  };

  if (groups.length === 0) {
    if (emptyState != null) {
      return <div className={className}>{emptyState}</div>;
    }
    if (isLoading) return null;
    return (
      <div className={className}>
        <div className="py-20 text-center border-2 border-dashed border-border rounded-3xl">
          <p className="text-sm text-muted-foreground font-medium italic">
            {hasAccounts ? copy.emptyNoModels : copy.emptyNoAccounts}
          </p>
        </div>
      </div>
    );
  }

  const multiGroupToolbar = groups.length > 1 || pageGroups.some(group => group.models.length > 1);

  return (
    <div className={className}>
      {multiGroupToolbar && (
        <div className="flex items-center justify-between gap-2 pb-2">
          <span className="text-xs text-muted-foreground">
            {fillCatalogCopy(groups.length === 1 ? copy.group : copy.groups, groups.length)}
            <span className="mx-1.5 opacity-40">·</span>
            {fillCatalogCopy(filteredModels.length === 1 ? copy.entry : copy.entries, filteredModels.length)}
          </span>
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => setPageExpanded(true)}
              className="text-[11px] text-muted-foreground hover:text-foreground px-2 py-1 rounded-md hover:bg-muted transition-colors"
            >
              {copy.expandAll}
            </button>
            <button
              type="button"
              onClick={() => setPageExpanded(false)}
              className="text-[11px] text-muted-foreground hover:text-foreground px-2 py-1 rounded-md hover:bg-muted transition-colors"
            >
              {copy.collapseAll}
            </button>
          </div>
        </div>
      )}

      <div className="space-y-3">
        {pageGroups.map(group => {
          const expanded = isGroupExpanded(group);
          const accountsLabel = fillCatalogCopy(
            group.accounts.length === 1 ? copy.account : copy.accounts,
            group.accounts.length,
          );
          const shownAccounts = group.accounts.slice(0, 3);
          const hiddenAccountCount = group.accounts.length - shownAccounts.length;
          return (
            <section
              key={group.key}
              data-model-group={group.key}
              className={cn(
                'rounded-2xl border border-border bg-card/40 overflow-hidden transition-colors',
                expanded && 'border-primary/20',
              )}
            >
              <button
                type="button"
                onClick={() => toggleGroup(group)}
                aria-expanded={expanded}
                className="w-full flex items-center gap-3 px-4 py-3 text-left hover:bg-muted/30 transition-colors"
              >
                <span className="shrink-0 text-muted-foreground">
                  {expanded ? <ChevronDown size={15} /> : <ChevronRight size={15} />}
                </span>
                <span className="min-w-0 flex-1">
                  <span className="flex flex-wrap items-center gap-1.5">
                    <span role="heading" aria-level={3} className="font-semibold text-sm tracking-tight truncate">
                      {group.name}
                    </span>
                    {group.name !== group.id && (
                      <span className="text-[10px] font-mono text-muted-foreground/70 truncate">{group.id}</span>
                    )}
                    {group.contextLength != null && (
                      <span
                        className="shrink-0 text-[10px] font-bold text-muted-foreground/60 bg-muted/50 border border-border/50 rounded px-1.5 py-0.5"
                        title={copy.contextLengthTitle.replace('{{value}}', group.contextLength.toLocaleString())}
                      >
                        {formatContextLength(group.contextLength)}
                      </span>
                    )}
                  </span>
                  <span className="mt-1 flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
                    <span>{accountsLabel}</span>
                    {shownAccounts.map(account => (
                      <span
                        key={account}
                        className="max-w-[9rem] truncate rounded-full border border-border/60 bg-muted/40 px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground/80"
                      >
                        {account}
                      </span>
                    ))}
                    {hiddenAccountCount > 0 && (
                      <span className="text-[10px] text-muted-foreground/60">+{hiddenAccountCount}</span>
                    )}
                    {group.disabledCount > 0 && (
                      <span className="text-[10px] text-warning/80">
                        {fillCatalogCopy(copy.disabled, group.disabledCount)}
                      </span>
                    )}
                  </span>
                </span>
                <span className="shrink-0 text-[11px] text-muted-foreground/70">
                  {expanded ? copy.collapse : copy.expand}
                </span>
              </button>

              {expanded && (
                <div className="border-t border-border/60 p-3 bg-background/40">
                  <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 2xl:grid-cols-5 gap-3">
                    {group.models.map(model => {
                      const { accountId, result } = resolveCard(model);
                      return (
                        <ModelGridCard
                          key={`${model.owned_by}:${model.id}`}
                          model={model}
                          cardAccountId={accountId}
                          cardResult={result}
                          queueBusy={queueBusy}
                          onTest={onTest}
                          onSetDisabled={disabled => onSetDisabled(model, accountId, disabled)}
                          onAssign={() => onAssign(model)}
                        />
                      );
                    })}
                  </div>
                </div>
              )}
            </section>
          );
        })}
      </div>

      <Pagination
        page={meta.page}
        pageSize={pageSize}
        totalItems={groups.length}
        onPageChange={onPageChange}
      />
    </div>
  );
}

export default GroupedCatalog;
