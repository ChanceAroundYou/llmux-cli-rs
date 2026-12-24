import React, { useEffect, useState, useMemo, useRef } from 'react';
import { apiFetch } from "@/lib/api";
import { useModelsStore } from '../stores/models';
import {
  Box,
  Search,
  RefreshCcw,
  Save,
  Trash2,
  Zap,
  ArrowRight,
  Layers,
  ChevronUp,
  ChevronDown,
} from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Dialog, ConfirmDialog } from '../components/Modal';
import { CopyButton } from '../components/CopyButton';
import { fmtSec } from '../utils/format';
import { cn } from '../lib/utils'
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { isRedirect, routeReferences } from '@/components/Models/routeReferences';
import { RouteEditor, seedFromDraft, seedFromModelAssignment, type RouteEditorSeed } from '@/components/Models/RouteEditor';
import { AddMenu } from '@/components/Models/AddMenu';
import { Pagination, paginate, paginationMeta } from '@/components/Models/Pagination';
import { ModelGridCard } from '@/components/Models/ModelGridCard';
import { RouteDecisions } from '@/components/Models/RouteDecisions';
import { ModelsHealthTab } from '@/components/Models/ModelsHealthTab';
import type { ModelHealthResult } from '@/components/Models/types';

const ALIAS_PAGE_SIZE = 12;
const AGGREGATE_PAGE_SIZE = 12;
const MODEL_PAGE_SIZE = 20;

type TestScope = 'aliases' | 'aggregates' | 'models';
type QueueStatus = { isRunning: boolean; current: number; total: number; progress: number };
const IDLE_QUEUE: QueueStatus = { isRunning: false, current: 0, total: 0, progress: 0 };
const TEST_SCOPES: TestScope[] = ['aliases', 'aggregates', 'models'];

/// 别名没配 first_byte_timeout_secs 时后端实际用的值。
/// 与 `crates/llmux-core/src/adapters/mod.rs` 的 `FIRST_BYTE_TIMEOUT_SECS` 一致；
/// 这里只用于「显示生效值」，不参与请求构造 —— 改了后端要同步改这里。
const DEFAULT_FIRST_BYTE_TIMEOUT_SECS = 30;

/// 拨测入口按钮。三个入口（别名 / 聚合 / 模型）视觉与交互完全一致，只有待测集合
/// 不同；各自持有独立状态，所以点其中一个不会让另外两个也显示「测试中」。
function ScopeTestButton({
  label, hint, queue, disabled, done, onClick,
}: {
  label: string;
  hint: string;
  queue: QueueStatus;
  disabled: boolean;
  done?: { label: string; count: number } | null;
  onClick: () => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="flex items-center gap-2 shrink-0">
      <Button
        variant="outline"
        size="sm"
        onClick={onClick}
        disabled={disabled}
        className="bg-warning/10 text-warning hover:bg-warning/20 border-0"
        title={hint}
      >
        <Zap size={16} className={cn(queue.isRunning && "animate-pulse")} />
        {queue.isRunning
          ? t('models.testingQueue', { current: queue.current, total: queue.total })
          : label}
      </Button>
      {done && !queue.isRunning && (
        <span className="text-xs text-muted-foreground whitespace-nowrap">
          {t('models.queueDone', '{{label}}：已完成 {{count}} 个', { label: done.label, count: done.count })}
        </span>
      )}
    </div>
  );
}

export default function Models() {
  const { t } = useTranslation();
  const { availableModels, aliases, aggregateAliases, accounts, isLoading, streaming, error: modelsError, routeDecisions, healthCache, streamModels, fetchAliases, fetchAggregateAliases, fetchAccounts, fetchSummary, addAlias, deleteAlias, saveAggregateAlias, deleteAggregateAlias, setAggregateActive, setAggregateLock, setModelDisabled, testModel } = useModelsStore();
  const safeModels = availableModels || [];
  const safeAccounts = accounts || [];
  const [activeTab, setActiveTab] = useState<'routing' | 'catalog' | 'health'>('routing');
  const [aliasPage, setAliasPage] = useState(1);
  const [aggregatePage, setAggregatePage] = useState(1);
  const [modelPage, setModelPage] = useState(1);
  const [healthError, setHealthError] = useState<string | null>(null);
  const [healthLoading, setHealthLoading] = useState(false);
  const [queueError, setQueueError] = useState<{ scope: TestScope; label: string; message: string } | null>(null);

  // Account / model / alias indexes: render loops and modals look these up instead of
  // repeatedly scanning the arrays with find/some/filter on every keystroke or tick.
  const accountById = useMemo(() => {
    const map = new Map<number, typeof safeAccounts[number]>();
    for (const account of safeAccounts) map.set(Number(account.id), account);
    return map;
  }, [safeAccounts]);
  const accountByAlias = useMemo(() => {
    const map = new Map<string, typeof safeAccounts[number]>();
    for (const account of safeAccounts) {
      if (account.alias) map.set(account.alias, account);
    }
    return map;
  }, [safeAccounts]);
  const activeAccounts = useMemo(() => safeAccounts.filter(a => a.is_active === 1), [safeAccounts]);
  const modelByOwnerAndId = useMemo(() => {
    const map = new Map<string, typeof safeModels[number]>();
    for (const model of safeModels) map.set(`${model.owned_by}:${model.id}`, model);
    return map;
  }, [safeModels]);
  const modelOwnersById = useMemo(() => {
    const map = new Map<string, Set<string>>();
    for (const model of safeModels) {
      let owners = map.get(model.id);
      if (!owners) {
        owners = new Set();
        map.set(model.id, owners);
      }
      owners.add(model.owned_by);
    }
    return map;
  }, [safeModels]);
  const modelsByOwner = useMemo(() => {
    const map = new Map<string, typeof safeModels>();
    for (const model of safeModels) {
      const list = map.get(model.owned_by);
      if (list) list.push(model);
      else map.set(model.owned_by, [model]);
    }
    return map;
  }, [safeModels]);
  const aliasByName = useMemo(() => {
    const map = new Map<string, typeof aliases[number]>();
    for (const alias of aliases) map.set(alias.alias, alias);
    return map;
  }, [aliases]);
  const aliasNames = useMemo(() => new Set(aliases.map(a => a.alias)), [aliases]);
  const aggregateByName = useMemo(() => {
    const map = new Map<string, typeof aggregateAliases[number]>();
    for (const agg of aggregateAliases) map.set(agg.alias, agg);
    return map;
  }, [aggregateAliases]);
  const aggregateNames = useMemo(() => new Set(aggregateAliases.map(a => a.alias)), [aggregateAliases]);

  const [search, setSearch] = useState('');
  const [activeProvider, setActiveProvider] = useState<string>('');
  const [editor, setEditor] = useState<RouteEditorSeed | null>(null);
  const isModalOpen = editor !== null;
  const isAggregateModalOpen = editor?.kind === 'aggregate';
  const editingAliasId = editor?.kind === 'ordinary' ? (editor.editingId ?? null) : null;
  const editingAggregateId = editor?.kind === 'aggregate' ? (editor.editingId ?? null) : null;
  // 测速/健康按账户隔离：key = accountId:modelId（避免同名模型互串）
  const healthKey = (accountId: number | null | undefined, modelId: string) => `${accountId ?? 'na'}:${modelId}`;
  const modelAccountId = (owned_by: string, modelId: string): number | null => {
    if (!modelByOwnerAndId.has(`${owned_by}:${modelId}`)) return null;
    const acc = accountByAlias.get(owned_by);
    return acc ? Number(acc.id) : null;
  };
  const aliasAccountIdFor = (a: typeof aliases[number]): number | null => {
    let accountId: number | null = null;
    if (a.account_ids) {
      try {
        const ids: number[] = JSON.parse(a.account_ids);
        if (ids.length) accountId = Number(ids[0]);
      } catch {}
    }
    if (accountId == null && a.preferred_account_id != null) accountId = Number(a.preferred_account_id);
    if (accountId == null && a.provider_id) {
      const acc = accountByAlias.get(a.provider_id);
      if (acc) accountId = Number(acc.id);
    }
    return accountId;
  };

  const [testResults, setTestResults] = useState<Record<string, ModelHealthResult>>({});
  const [gridQueue, setGridQueue] = useState<QueueStatus>(IDLE_QUEUE);
  const [aliasQueue, setAliasQueue] = useState<QueueStatus>(IDLE_QUEUE);
  const [aggregateQueue, setAggregateQueue] = useState<QueueStatus>(IDLE_QUEUE);
  // 三个拨测入口共用后端同一个队列，但显示状态必须各自独立 —— 点「拨测别名」
  // 不该让另外两个按钮也变成「测试中」。runningScope 记住是谁起的队列，只有它
  // 显示进度；三个按钮在队列忙时都禁用（后端确实只有一个队列，同时跑会串）。
  const [runningScope, setRunningScope] = useState<TestScope | null>(null);
  const { startTestQueue, fetchTestQueueStatus } = useModelsStore();
  const [testAllConfirm, setTestAllConfirm] = useState(false);
  const [testAllScope, setTestAllScope] = useState<TestScope>('aliases');
  const [queueNotice, setQueueNotice] = useState<{ scope: TestScope; label: string; count: number } | null>(null);
  // 别名/聚合保存后的后台验证提示（服务端已改为后台探测）
  const [bgVerifyHint, setBgVerifyHint] = useState<string | null>(null);
  const bgVerifyTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const showBgVerifyHint = () => {
    setBgVerifyHint(t('models.verifyBackground', '已保存，正在后台检测账户连通性，结果稍后显示在卡片状态里。'));
    clearTimeout(bgVerifyTimer.current ?? undefined);
    // 探测全部收尾后刷新 health，卡片状态即可见，无需手动刷新
    bgVerifyTimer.current = setTimeout(() => { setBgVerifyHint(null); fetchHealth(); }, 30_000);
  };
  const [aliasToDelete, setAliasToDelete] = useState<{id: number, name: string} | null>(null);
  const [aggregateToDelete, setAggregateToDelete] = useState<{id: number, name: string} | null>(null);
  function referenceNotice(kind: 'ordinary' | 'aggregate', id: number | null) {
    if (id == null) return '';
    const name = (kind === 'ordinary' ? aliases : aggregateAliases).find(r => r.id === id)?.alias;
    if (!name) return '';
    const refs = routeReferences(aliases, aggregateAliases, kind, name);
    return refs.length ? t('models.referencedBy', { names: refs.join(', ') }) : '';
  }

  const [aggregateSaveNotes, setAggregateSaveNotes] = useState<string[]>([]);

  const handleTest = async (modelId: string, providerId: string, accountId?: number) => {
    let resolvedAccountId = accountId ?? null;
    if (resolvedAccountId == null) {
      resolvedAccountId = modelAccountId(providerId, modelId);
    }
    const key = healthKey(resolvedAccountId, modelId);
    setTestResults(prev => ({ ...prev, [key]: { success: false, loading: true } }));
    const result = await testModel(modelId, providerId, resolvedAccountId ?? undefined);
    // @ts-ignore
    setTestResults(prev => ({ ...prev, [key]: { ...result, loading: false, suspension: null } }));
    // 显式拨测成功 → 后端已解除暂停，把卡片从灰色恢复成正常色。
    // 失败则不动：暂停状态等下一条 health 回来时由后端裁定。
  };

  const fetchHealth = async () => {
    setHealthLoading(true);
    try {
      const res = await apiFetch('/api/models/health');
      if (!res.ok) {
        setHealthError(`HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ''}`);
        return;
      }
      const data: any[] = await res.json();
      setHealthError(null);
      setTestResults(prev => {
        const next = { ...prev };
        // 按 (account_id, model) 隔离写入，不再按裸 model 合并
        data.forEach((row: any) => {
          const key = healthKey(row.account_id, row.model);
          if (next[key]?.loading) return;
          next[key] = {
            success: Boolean(row.success),
            latency: row.latency,
            error: row.error,
            lastChecked: row.last_checked,
            limitsCache: row.limits_cache,
            limitsUpdatedAt: row.limits_cache_updated_at,
            via: (row.supported?.[0] ?? row.via) ?? null,
            supported: Array.isArray(row.supported) ? row.supported : undefined,
            suspension: row.suspension ?? null,
          };
        });
        return next;
      });
    } catch (e) {
      console.error("Failed to fetch models health", e);
      setHealthError(e instanceof Error ? e.message : String(e));
    } finally {
      setHealthLoading(false);
    }
  };

  // 模型清单走 SSE，只在打开目录页或需要清单的编辑器时启动；默认路由页只拿 summary。
  const modelsRequestedRef = useRef(false);
  const ensureModelsLoaded = () => {
    if (modelsRequestedRef.current) return;
    modelsRequestedRef.current = true;
    void streamModels(false);
  };
  const handleRefresh = () => {
    const needsModels = activeTab === 'catalog' || isModalOpen || isAggregateModalOpen;
    if (needsModels) {
      modelsRequestedRef.current = true;
      void streamModels(true);
    } else if (activeTab !== 'health') {
      void fetchSummary().then(summary => { if (!summary) void fetchHealth(); });
      return;
    }
    void fetchHealth();
  };

  // 1. 初始加载：只取 summary（别名/聚合/账户/健康/队列快照），不请求完整模型清单。
  useEffect(() => {
    const ac = new AbortController();
    void fetchSummary(ac.signal).then(async summary => {
      if (ac.signal.aborted) return;
      const status = summary?.queue ?? await fetchTestQueueStatus();
      if (ac.signal.aborted || !status.isRunning) return;
      const scope = TEST_SCOPES.find(s => s === status.scope) ?? 'models';
      setRunningScope(scope);
      setQueueForScope(scope, status);
    });
    return () => ac.abort();
  }, []);

  useEffect(() => {
    if (activeTab === 'catalog' || isModalOpen || isAggregateModalOpen) ensureModelsLoaded();
  }, [activeTab, isModalOpen, isAggregateModalOpen]);

  // summary 到位后把 health/queue 同步到本地 state（首屏不再等最慢一路）
  useEffect(() => {
    if (!healthCache?.length) return;
    setTestResults(prev => {
      const next = { ...prev };
      for (const row of healthCache as any[]) {
        const key = healthKey(row.account_id as number, row.model as string);
        if (next[key]?.loading) continue;
        next[key] = {
          success: Boolean((row as any).success),
          latency: (row as any).latency,
          error: (row as any).error,
          lastChecked: (row as any).last_checked,
          limitsCache: (row as any).limits_cache,
          limitsUpdatedAt: (row as any).limits_cache_updated_at,
          via: ((row as any).supported?.[0] ?? (row as any).via) ?? null,
          supported: Array.isArray((row as any).supported) ? (row as any).supported : undefined,
          // 连续失败暂停（方案 A）。suspended 为 false 时也带着 failures，
          // 卡片可显示「已连续失败 N 次」而还没到暂停阈值。
          suspension: (row as any).suspension ?? null,
        };
      }
      return next;
    });
  }, [healthCache]);

  const setQueueForScope = (scope: TestScope, status: QueueStatus) => {
    ({ aliases: setAliasQueue, aggregates: setAggregateQueue, models: setGridQueue }[scope])(status);
  };
  // 每个入口只认自己那份状态；队列不属于它时一律显示空闲。
  const queueFor = (scope: TestScope): QueueStatus =>
    runningScope === scope
      ? { aliases: aliasQueue, aggregates: aggregateQueue, models: gridQueue }[scope]
      : IDLE_QUEUE;
  // 后端只有一条队列：谁在跑，三个按钮都禁用，避免互相踩。
  const queueBusy = aliasQueue.isRunning || aggregateQueue.isRunning || gridQueue.isRunning;

  // 冷却倒计时已拆到每张卡片/健康行自己的组件里，页面不再每秒整体重渲染。

  // 2. 轮询：只要后端说队列在跑就跟着刷新 —— 不再要求 runningScope 是本标签页
  // 设的。此前依赖 runningScope，导致刷新页面/另一个标签页起的队列永远不轮询，
  // 界面就卡在一个 0/N 的旧快照上（服务端其实早跑完了）。
  useEffect(() => {
    if (!queueBusy) return;

    const timer = setInterval(async () => {
      const status = await fetchTestQueueStatus();
      // runningScope 未知时（队列是别处起的）只更新本地那份，不强行归属某个入口。
      if (runningScope) setQueueForScope(runningScope, status);
      if (!status.isRunning) {
        setRunningScope(null);
        // 队列结束：各入口一律回到空闲，避免残留进度
        TEST_SCOPES.forEach(s => setQueueForScope(s, IDLE_QUEUE));
      }
      fetchHealth();
    }, 2000);

    return () => clearInterval(timer);
  }, [queueBusy, runningScope]);

  const providers = useMemo(() => {
    const p = Array.from(new Set((safeModels).map(m => m.owned_by)));
    return p;
  }, [safeModels]);

  // An empty provider is the cross-account view. Keep bulk probes account-scoped.
  useEffect(() => {
    if (activeProvider && !providers.includes(activeProvider)) setActiveProvider('');
  }, [providers, activeProvider]);
  const filteredModels = useMemo(() => {
    const query = search.trim().toLowerCase();
    const source = activeProvider ? modelsByOwner.get(activeProvider) ?? [] : safeModels;
    return source.filter(model => {
      if (!query) return true;
      const id = typeof model.id === 'string' ? model.id.toLowerCase() : '';
      const name = typeof model.name === 'string' ? model.name.toLowerCase() : '';
      const owner = typeof model.owned_by === 'string' ? model.owned_by.toLowerCase() : '';
      return id.includes(query) || name.includes(query) || owner.includes(query);
    }).sort((a, b) => Number(Boolean(a.disabled)) - Number(Boolean(b.disabled)));
  }, [safeModels, search, modelsByOwner, activeProvider]);

  const aliasMeta = paginationMeta(aliases.length, aliasPage, ALIAS_PAGE_SIZE);
  const pagedAliases = useMemo(
    () => paginate(aliases, aliasPage, ALIAS_PAGE_SIZE),
    [aliases, aliasPage],
  );
  const aggregateMeta = paginationMeta(aggregateAliases.length, aggregatePage, AGGREGATE_PAGE_SIZE);
  const modelMeta = paginationMeta(filteredModels.length, modelPage, MODEL_PAGE_SIZE);
  const pagedModels = useMemo(
    () => paginate(filteredModels, modelPage, MODEL_PAGE_SIZE),
    [filteredModels, modelPage],
  );
  const pagedAggregates = useMemo(
    () => paginate(aggregateAliases, aggregatePage, AGGREGATE_PAGE_SIZE),
    [aggregateAliases, aggregatePage],
  );
  const handleAssignModel = (model: typeof safeModels[number]) => {
    setEditor(seedFromModelAssignment(model, activeAccounts, safeModels));
  };

  const handleTestAll = (scope: TestScope) => {
    if (queueBusy) return;
    setTestAllScope(scope);
    setTestAllConfirm(true);
  };

  // 三个入口共用同一队列，只是待测集合不同：
  //   aliases      → 普通别名
  //   aggregates   → 聚合别名的每个候选（逐个测，候选可各走各的协议）
  //   models       → 模型卡片（无筛选时 = 当前账户全部模型；有筛选时 = 筛选后可见）
  const runTestQueue = async (
    scope: TestScope,
    label: string,
    items: { model: string; providerId: string; accountId?: number }[],
  ) => {
    if (items.length === 0) {
      setTestAllConfirm(false);
      return;
    }
    setRunningScope(scope);
    setQueueError(null);
    setQueueNotice(null);
    setQueueForScope(scope, IDLE_QUEUE);
    try {
      const started = await startTestQueue(items, scope);
      // 后端冲突/校验失败会回 { error }（没有 success 字段）；只有明确的 success: true 才算启动。
      if (!started || started.success !== true) {
        const message = started?.error || t('models.queueStartFailedDetail', '启动拨测队列失败');
        setQueueError({ scope, label, message });
        setRunningScope(null);
        setQueueForScope(scope, IDLE_QUEUE);
        setTestAllConfirm(false);
        return;
      }
      const status = await fetchTestQueueStatus();
      setQueueForScope(scope, status);
      setTestAllConfirm(false);
      setQueueNotice({ scope, label, count: items.length });
    } catch (err: any) {
      const message = err?.message || t('models.queueStartFailedDetail', '启动拨测队列失败');
      setQueueError({ scope, label, message });
      setRunningScope(null);
      setQueueForScope(scope, IDLE_QUEUE);
      setTestAllConfirm(false);
    }
  };

  const executeTestAll = async () => {
    // 仅测试已配置别名的模型，并携带 accountId 以隔离同名模型
    const modelsToTest = aliases.map(a => {
      const accountId = aliasAccountIdFor(a);
      return { model: a.target_model, providerId: a.provider_id || '', ...(accountId != null ? { accountId } : {}) };
    }).filter(m => m.model);

    await runTestQueue('aliases', t('models.testAliases', '普通别名'), modelsToTest);
  };

  // 聚合别名：展开每个候选。候选自带 account_id，直接定向。
  const executeTestAggregates = async () => {
    const items = (aggregateAliases || []).flatMap(agg =>
      (agg.candidates || []).map(c => ({
        model: c.model,
        providerId: '',
        accountId: Number(c.account_id),
      }))
    ).filter(m => m.model);
    await runTestQueue('aggregates', t('models.testAggregates', '聚合别名候选'), items);
  };

  // 模型卡片入口：无筛选 → 当前账户全部模型；有筛选 → 筛选后可见的模型。
  // 禁用模型不参与批量拨测（但仍在卡片上灰显，可解除禁用）。
  const hasFilter = search.trim() !== '';
  const executeTestModels = async () => {
    if (!activeProvider) return;
    const source = hasFilter
      ? filteredModels
      : (modelsByOwner.get(activeProvider) ?? []);
    const items = source.filter(m => !m.disabled).map(m => {
      const aid = modelAccountId(m.owned_by, m.id);
      return { model: m.id, providerId: m.owned_by, ...(aid != null ? { accountId: aid } : {}) };
    }).filter(m => m.model);
    await runTestQueue(
      'models',
      hasFilter ? t('models.testFiltered', '筛选后的模型') : t('models.testAllModels', '当前账户全部模型'),
      items,
    );
  };

  const closeEditor = () => setEditor(null);

  const handleRouteSaved = (result: { kind: 'ordinary' | 'aggregate'; notes?: string[] }) => {
    if (result.kind === 'aggregate') setAggregateSaveNotes(result.notes ?? []);
    showBgVerifyHint();
    setEditor(null);
  };

  return (
    <div className="space-y-8 animate-fadeIn">
      {/* Header */}
      <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div className="flex items-start gap-3">
          <div className="p-2 bg-primary/10 text-primary rounded-lg mt-1.5">
            <Box size={24} />
          </div>
          <div>
            <h1 className="text-2xl font-semibold tracking-tight">{t('common.models')}</h1>
            <p className="text-sm text-muted-foreground">{t('models.subtitle')}</p>
          </div>
        </div>
        <div className="flex items-center gap-2">
          <AddMenu
            onCreate={(draft) => setEditor(seedFromDraft(draft))}
          />
          <Button
            variant="outline"
            size="sm"
            onClick={handleRefresh}
            title={t('models.actions.refresh')}
          >
            <RefreshCcw size={16} className={cn((isLoading || streaming) && "animate-spin")} />
            {t('models.actions.refresh')}
          </Button>
        </div>
      </div>

      {modelsError && (
        <div role="alert" className="text-sm text-destructive bg-destructive/10 border border-destructive/20 rounded-lg px-3 py-2">
          {t('models.refreshError', '刷新失败：{{error}}', { error: modelsError })}
        </div>
      )}
      {healthError && (
        <div role="alert" className="text-sm text-destructive bg-destructive/10 border border-destructive/20 rounded-lg px-3 py-2">
          {t('models.health.refreshError', '健康状态刷新失败：{{error}}', { error: healthError })}
        </div>
      )}
      {queueError && (
        <div role="alert" className="flex items-center justify-between gap-3 text-sm text-destructive bg-destructive/10 border border-destructive/20 rounded-lg px-3 py-2">
          <span>
            {t('models.queueStartFailed', '{{label}}启动失败：{{error}}', {
              label: queueError.label,
              error: queueError.message,
            })}
          </span>
          <button
            type="button"
            className="text-xs text-muted-foreground hover:text-foreground shrink-0"
            onClick={() => setQueueError(null)}
          >
            {t('common.done', '知道了')}
          </button>
        </div>
      )}

      {bgVerifyHint && (
        <div className="flex items-center gap-2 text-sm text-muted-foreground bg-primary/10 border border-primary/20 rounded-lg px-3 py-2">
          <Zap size={14} className="animate-pulse text-primary" />
          {bgVerifyHint}
        </div>
      )}

      <Tabs
        value={activeTab}
        onValueChange={value => setActiveTab(value as 'routing' | 'catalog' | 'health')}
        className="space-y-5"
      >
        <TabsList>
          <TabsTrigger value="routing">{t('models.tabs.routing', '路由管理')}</TabsTrigger>
          <TabsTrigger value="catalog">{t('models.tabs.catalog', '模型目录')}</TabsTrigger>
          <TabsTrigger value="health">{t('models.tabs.health', '健康')}</TabsTrigger>
        </TabsList>

        {activeTab === 'routing' && (
        <div className="space-y-8">
          <RouteDecisions decisions={routeDecisions} />
      {/* Aliases Section (Condensed) */}
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-2 px-1">
          <h2 className="text-xs font-semibold text-muted-foreground uppercase tracking-[0.2em] flex items-center gap-2">
            <Zap size={14} className="text-primary" />
            {'别名'}
          </h2>
          <div className="flex items-center gap-2">
            <ScopeTestButton
              label={t('models.testAliases', '拨测别名')}
              hint={t('models.testAliasesDesc', '测试已配置的普通别名')}
              queue={queueFor('aliases')}
              disabled={queueBusy}
              done={queueNotice?.scope === 'aliases' ? queueNotice : null}
              onClick={() => handleTestAll('aliases')}
            />
          </div>
        </div>
        {aliases.length > 0 && (
        <>
        <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-3">
              {pagedAliases.map(a => {
                const aliasAccountId = aliasAccountIdFor(a);
                const result = testResults[aliasAccountId != null ? healthKey(aliasAccountId, a.target_model) : a.target_model] ?? testResults[a.target_model];
                const targetAggregate = isRedirect(a) ? aggregateByName.get(a.target_model) : undefined;
                return (
                  <div
                    key={a.id}
                    onClick={() => setEditor({ kind: 'ordinary', editingId: a.id, route: a })}
                    className="p-2.5 bg-card border border-border rounded-xl flex items-center justify-between group hover:border-primary/30 transition-all cursor-pointer"
                  >
                    <div className="flex items-center gap-2 min-w-0">
                        <div className="flex items-center gap-1 group/alias">
                           <span className="px-2 py-0.5 bg-primary/10 text-primary rounded text-xs font-bold uppercase truncate shadow-sm border border-primary/5">
                             {a.alias}
                           </span>
                           <CopyButton value={a.alias} size={10} className="p-1 opacity-0 group-hover/alias:opacity-100 transition-opacity" />
                        </div>
                        <ArrowRight size={10} className="text-muted-foreground opacity-30 shrink-0" />
                        <div className="flex items-center gap-2 min-w-0">
                          <div className="text-xs font-bold truncate text-muted-foreground">{a.target_model}</div>
                          {/* 目标是聚合别名：列表里必须一眼能看出来，否则「a → G」
                              看起来和「a → 某个模型」一模一样，排查路由时会先怀疑后端。 */}
                          {targetAggregate && !aliasNames.has(a.target_model) && (
                            <span
                              className="shrink-0 text-[10px] px-1.5 py-0.5 rounded border text-violet-600 border-violet-500/40 bg-violet-500/10"
                              title={`目标是一条聚合别名（${targetAggregate.candidates.length} 个候选）：请求按聚合路由`}
                            >〔聚合〕</span>
                          )}
                          {/* 超时值一直显示：空值不是「没有限制」，而是走后端默认 30s
                              （crates/llmux-core/src/adapters/mod.rs FIRST_BYTE_TIMEOUT_SECS）。
                              只显示非空值会让默认值看起来像没设置、也看不出生效值是多少。 */}
                          <span
                            className={cn(
                              "text-[10px] font-bold shrink-0",
                              a.first_byte_timeout_secs == null ? "text-muted-foreground/30" : "text-muted-foreground/60"
                            )}
                            title={t('models.firstByteTimeout')}
                          >
                            {a.first_byte_timeout_secs == null
                              ? t('models.firstByteTimeoutDefaultValue', { secs: DEFAULT_FIRST_BYTE_TIMEOUT_SECS })
                              : `${a.first_byte_timeout_secs}s`}
                          </span>
                          {result && (
                            <div className="flex items-center gap-1.5 shrink-0">
                              <div className={cn(
                                "w-1.5 h-1.5 rounded-full",
                                result.success ? "bg-success" : "bg-destructive"
                              )} />
                              {result.latency != null && (
                                <span className="text-xs font-bold text-muted-foreground/50">{fmtSec(result.latency)}</span>
                              )}
                            </div>
                          )}
                        </div>
                    </div>
                    <Button
                      variant="ghost"
                      size="icon"
                      onClick={(e) => { e.stopPropagation(); setAliasToDelete({ id: a.id, name: a.alias }); }}
                      className="h-6 w-6 text-muted-foreground hover:text-destructive transition-all"
                    >
                      <Trash2 size={12} />
                    </Button>
                  </div>
                );
              })}
        </div>
        <Pagination
          page={aliasMeta.page}
          pageSize={ALIAS_PAGE_SIZE}
          totalItems={aliases.length}
          onPageChange={setAliasPage}
        />
        </>
        )}
      </div>

      {/* Aggregate Aliases Section */}
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-2 px-1">
          <h2 className="text-xs font-semibold text-muted-foreground uppercase tracking-[0.2em] flex items-center gap-2">
            <Layers size={14} className="text-primary" />
            {t('models.aggregateAlias')}
          </h2>
          <div className="flex items-center gap-2">
            <ScopeTestButton
              label={t('models.testAggregates', '拨测聚合')}
              hint={t('models.testAggregatesDesc', '测试每个聚合别名的全部候选')}
              queue={queueFor('aggregates')}
              disabled={queueBusy}
              done={queueNotice?.scope === 'aggregates' ? queueNotice : null}
              onClick={() => handleTestAll('aggregates')}
            />
          </div>
        </div>
        {aggregateSaveNotes.length > 0 && (
          <div className="rounded-lg border border-primary/20 bg-primary/5 p-2 space-y-1">
            <div className="flex items-center justify-between gap-2">
              <span className="text-xs font-bold text-muted-foreground uppercase">这次保存时后端说的话</span>
              <Button type="button" variant="ghost" size="sm" className="h-6 px-2 text-xs" onClick={() => setAggregateSaveNotes([])}>知道了</Button>
            </div>
            {aggregateSaveNotes.map((n, i) => <p key={i} className="text-xs text-muted-foreground">{n}</p>)}
          </div>
        )}
        {aggregateAliases.length > 0 && (
        <>
        <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-3">
              {pagedAggregates.map(agg => {
                const isActive = (idx: number) => agg.active === idx;
                const isLocked = !!(agg as any).locked;
                const statusDot = (idx: number) => {
                  const s = agg.last_status?.[idx];
                  if (s === true) return "bg-success";
                  if (s === false) return "bg-destructive";
                  return "bg-muted-foreground/30";
                };
                const pendingNote = isLocked ? " 已锁定（探测与升降级暂停）" : (agg.pending_target != null ? ` ⏳待切换到 #${agg.pending_target + 1} (${agg.confirm_count}/3)` : "");
                return (
                  <div
                    key={agg.id}
                    onClick={() => setEditor({ kind: 'aggregate', editingId: agg.id, route: agg })}
                    className="p-2.5 bg-card border border-border rounded-xl flex flex-col gap-2 group hover:border-primary/30 transition-all cursor-pointer min-w-0"
                  >
                    <div className="flex items-center justify-between gap-2 min-w-0">
                      <div className="flex items-center gap-1.5 min-w-0">
                        <span className="px-2 py-0.5 bg-primary/10 text-primary rounded text-xs font-bold uppercase truncate shadow-sm border border-primary/5 shrink-0">{agg.alias}</span>
                        <CopyButton value={agg.alias} size={10} className="p-1 opacity-0 group-hover:opacity-100 transition-opacity shrink-0" />
                        {/* 聚合别名的首字节超时此前完全没露出（只存在编辑弹窗里），
                            和普通别名一样把生效值显示出来。 */}
                        <span
                          className={cn(
                            "text-[10px] font-bold shrink-0",
                            agg.first_byte_timeout_secs == null ? "text-muted-foreground/30" : "text-muted-foreground/60"
                          )}
                          title={t('models.firstByteTimeout')}
                        >
                          {agg.first_byte_timeout_secs == null
                            ? t('models.firstByteTimeoutDefaultValue', { secs: DEFAULT_FIRST_BYTE_TIMEOUT_SECS })
                            : `${agg.first_byte_timeout_secs}s`}
                        </span>
                        {agg.adaptive_split && (() => {
                          const circuitState = (agg as any).circuit_state ?? ((agg as any).degraded ? 'open' : 'closed');
                          const remaining = Number((agg as any).circuit_open_remaining_secs ?? 0);
                          const label = circuitState === 'open'
                            ? `避让冷却 ${remaining}s`
                            : circuitState === 'half_open'
                              ? '单并发试水中'
                              : '正常';
                          return (
                            <span
                              className={cn(
                                "text-[10px] px-1.5 py-0.5 rounded border font-bold shrink-0",
                                circuitState === 'closed'
                                  ? "border-border text-muted-foreground"
                                  : "border-warning/30 bg-warning/10 text-warning"
                              )}
                              title={`circuit_state=${circuitState}`}
                            >
                              {label}
                            </span>
                          );
                        })()}
                        {pendingNote && <span className="text-xs text-warning font-bold truncate">{pendingNote}</span>}
                      </div>
                      <Button variant="ghost" size="icon" onClick={(e) => { e.stopPropagation(); setAggregateToDelete({ id: agg.id, name: agg.alias }); }} className="h-6 w-6 shrink-0 text-muted-foreground hover:text-destructive transition-all"><Trash2 size={12} /></Button>
                    </div>
                    <div className="space-y-1">
                      {agg.candidates.map((c: any, idx: number) => {
                        const acc = accountById.get(Number(c.account_id));
                        const lockedHere = !!(agg as any).locked && agg.active === idx;
                        // 引用来源已被删除：运行时这一候选会被跳过、且不记失败。
                        // 卡片上不标出来的话，「这个聚合为什么 502」就只能去翻日志。
                        const staleVia = !!c.via_alias && (agg.missing_alias_sources || []).includes(c.via_alias);
                        const staleViaAgg = !!c.via_aggregate && (agg.missing_aggregate_sources || []).includes(c.via_aggregate);
                        return (
                          <div key={idx} className={cn("flex flex-col gap-1 text-xs px-2 py-1.5 rounded", isActive(idx) ? "bg-primary/10 border border-primary/20" : "bg-muted/30")}>
                            <div className="flex items-center gap-2 min-w-0">
                              <span className="font-bold text-muted-foreground w-4 shrink-0">#{idx+1}</span>
                              <div className={cn("w-2 h-2 rounded-full shrink-0", statusDot(idx))} title={String(agg.last_status?.[idx] ?? "unknown")} />
                              <span className="font-bold truncate">{acc ? acc.alias : `account#${c.account_id}`}</span>
                              {isActive(idx) ? <span className="ml-auto shrink-0 text-primary font-bold text-[10px] px-1.5 py-0.5 rounded bg-primary/10 border border-primary/20">活跃</span> : <button disabled={isLocked} onClick={(e) => { e.stopPropagation(); setAggregateActive(agg.id, idx).catch(()=>{}); }} className={cn("ml-auto shrink-0 text-[10px] px-1.5 py-0.5 rounded border border-border transition-colors", isLocked ? "bg-muted/30 text-muted-foreground/40 cursor-not-allowed" : "bg-muted/50 hover:bg-primary/10 hover:text-primary")}>设为活跃</button>}
                              {/* per-model 互斥锁：锁定时仅被锁模型显示「解锁」，其余禁用 */}
                              <button
                                disabled={isLocked && !lockedHere}
                                onClick={(e) => { e.stopPropagation(); if (lockedHere) { setAggregateLock(agg.id, false).catch(()=>{}); } else { setAggregateActive(agg.id, idx).then(()=>setAggregateLock(agg.id, true)).catch(()=>{}); } }}
                                title={lockedHere ? "解锁" : "锁定到此模型"}
                                className={cn("ml-1 shrink-0 text-[10px] px-1.5 py-0.5 rounded border transition-colors", lockedHere ? "bg-primary/10 text-primary border-primary/20" : isLocked ? "bg-muted/30 text-muted-foreground/40 cursor-not-allowed border-border" : "bg-muted/50 border-border hover:bg-primary/10 hover:text-primary")}
                              >{lockedHere ? "解锁" : "锁定"}</button>
                            </div>
                            <div className="pl-6 flex items-center gap-1.5 min-w-0">
                              <span className="truncate text-muted-foreground">{c.model}</span>
                              {c.via_alias && (
                                <span
                                  title={staleVia ? `来源别名 ${c.via_alias} 已删除 —— 这个候选会在运行时被跳过，不计入失败` : `由普通别名 ${c.via_alias} 展开而来`}
                                  className={cn("shrink-0 text-[10px] px-1.5 py-0.5 rounded border", staleVia ? "text-destructive font-bold border-destructive/30 bg-destructive/10" : "text-muted-foreground border-border bg-muted/40")}
                                >{staleVia ? `来源 ${c.via_alias} 已删` : `← ${c.via_alias}`}</span>
                              )}
                              {/* 来自聚合别名的来源标记：用紫色与普通别名区分，一眼看出这一格是
                                  「另一条聚合拍平进来的」，而不是手工挑的账户+模型。 */}
                              {c.via_aggregate && (
                                <span
                                  title={staleViaAgg ? `来源聚合别名 ${c.via_aggregate} 已删除 —— 这个候选会在运行时被跳过，不计入失败` : `由聚合别名 ${c.via_aggregate} 的候选拍平而来`}
                                  className={cn("shrink-0 text-[10px] px-1.5 py-0.5 rounded border", staleViaAgg ? "text-destructive font-bold border-destructive/30 bg-destructive/10" : "text-violet-600 border-violet-500/40 bg-violet-500/10")}
                                >{staleViaAgg ? `来源聚合 ${c.via_aggregate} 已删` : `〔聚合〕${c.via_aggregate}`}</span>
                              )}
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  </div>
                );
              })}
        </div>
        <Pagination
          page={aggregateMeta.page}
          pageSize={AGGREGATE_PAGE_SIZE}
          totalItems={aggregateAliases.length}
          onPageChange={setAggregatePage}
        />
        </>
        )}
      </div>
        </div>
        )}

        {activeTab === 'catalog' && (
        <div className="space-y-6">
      {/* Filters & Tabs */}
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-4 flex-wrap">
           <Tabs value={activeProvider} onValueChange={(provider) => { setActiveProvider(provider); setModelPage(1); }} className="overflow-x-auto">
              <TabsList className="bg-muted/50 border border-border/50">
                <TabsTrigger value="" className="text-xs font-bold">{t('models.allAccounts')}</TabsTrigger>
                {providers.map(p => (
                  <TabsTrigger key={p} value={p} className="text-xs font-bold capitalize">
                    {p}
                  </TabsTrigger>
                ))}
                {providers.length === 0 && <span className="px-4 py-1.5 text-xs text-muted-foreground italic">No providers</span>}
                {providers.length > 0 && <span className="shrink-0 w-1.5" aria-hidden />}
              </TabsList>
           </Tabs>

           {/* 按钮和搜索框必须裹在同一组里：外层是 justify-between，
               作为直接子元素会被均匀撑开，两者之间留出一大段空白；
               裹起来之后 justify-between 只把「这一组」推到右边，组内保持紧贴
               —— 与别名/聚合那两行同一个写法。 */}
           <div className="flex items-center gap-2">
             <ScopeTestButton
               label={t('models.testModels', '拨测模型')}
               hint={t(activeProvider ? 'models.testModelsDesc' : 'models.selectProbeAccount')}
               queue={queueFor('models')}
               disabled={queueBusy || !activeProvider}
               done={queueNotice?.scope === 'models' ? queueNotice : null}
               onClick={() => handleTestAll('models')}
             />

             <div className="relative w-[170px] min-w-[110px]">
                {search === '' && (
                  <Search className="absolute left-3 top-1/2 -translate-y-1/2 text-muted-foreground z-10" size={14} />
                )}
                <Input
                  type="text"
                  placeholder={t('models.filter.searchPlaceholder')}
                  value={search}
                  onChange={e => { setSearch(e.target.value); setModelPage(1); }}
                  className={search ? 'pl-3' : 'pl-9'}
                />
             </div>
           </div>
        </div>
      </div>

      <div className="space-y-4">
        <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 2xl:grid-cols-5 gap-4">
          {pagedModels.map((model) => {
            const isPlaceholder = model.id?.endsWith('-models-unavailable');
            const cardAccountId = modelAccountId(model.owned_by, model.id);
            const cardResult = !isPlaceholder
              ? testResults[healthKey(cardAccountId, model.id)] ?? testResults[model.id]
              : undefined;
            return (
              <ModelGridCard
                key={`${model.owned_by}:${model.id}`}
                model={model}
                cardAccountId={cardAccountId}
                cardResult={cardResult}
                queueBusy={queueBusy}
                onTest={handleTest}
                onSetDisabled={(disabled) => {
                  if (cardAccountId != null) void setModelDisabled(cardAccountId, model.id, disabled).catch(() => {
                    // The store reports the error via modelsError.
                  });
                }}
                onAssign={() => handleAssignModel(model)}
              />
            );
          })}
        </div>
        <Pagination
          page={modelMeta.page}
          pageSize={MODEL_PAGE_SIZE}
          totalItems={filteredModels.length}
          onPageChange={setModelPage}
        />
        {filteredModels.length === 0 && !isLoading && (
          <div className="py-20 text-center border-2 border-dashed border-border rounded-3xl">
            <p className="text-sm text-muted-foreground font-medium italic">
              {providers.length === 0 ? t('models.noAccountsConnected') : t('models.noModelsFound')}
            </p>
          </div>
        )}
      </div>
        </div>
        )}

        {activeTab === 'health' && (
          <ModelsHealthTab
            testResults={testResults}
            accounts={safeAccounts}
            isRefreshing={healthLoading}
            onRefresh={fetchHealth}
          />
        )}
      </Tabs>

      {editor && (
        <RouteEditor
          key={`${editor.kind}-${editor.editingId ?? editor.route?.id ?? 'new'}-${editor.strategy ?? ''}`}
          seed={editor}
          aliases={aliases || []}
          aggregateAliases={aggregateAliases || []}
          accounts={safeAccounts}
          models={safeModels}
          editingAliasId={editingAliasId ?? undefined}
          editingAggregateId={editingAggregateId ?? undefined}
          onClose={closeEditor}
          onSaved={handleRouteSaved}
          addAlias={addAlias}
          saveAggregateAlias={saveAggregateAlias}
        />
      )}

      <ConfirmDialog
        isOpen={testAllConfirm}
        onClose={() => setTestAllConfirm(false)}
        onConfirm={
          testAllScope === 'aggregates'
            ? executeTestAggregates
            : testAllScope === 'models'
              ? executeTestModels
              : executeTestAll
        }
        title={t('models.testAllTitle')}
        description={t('models.testAllConfirm', '即将对所选范围进行后台顺序拨测。\n\n⚠️注意：测试将真实调用模型接口发出一句简单的问候，每次将消耗约 1 Token 左右的资源。\n如果在执行期间离开此页面，后台测试依然会继续直至完成。是否继续？')}
        confirmText={t('models.testAllStart')}
        variant="warning"
      />

      <ConfirmDialog
        isOpen={!!aliasToDelete}
        onClose={() => setAliasToDelete(null)}
        onConfirm={async () => {
          if (aliasToDelete) {
            await deleteAlias(aliasToDelete.id);
            setAliasToDelete(null);
          }
        }}
        title={t('common.delete')}
        description={[t('models.deleteConfirm', { name: aliasToDelete?.name }), referenceNotice('ordinary', aliasToDelete?.id ?? null)].filter(Boolean).join(' ')}
        confirmText={t('common.delete')}
        variant="danger"
      />

      <ConfirmDialog
        isOpen={!!aggregateToDelete}
        onClose={() => setAggregateToDelete(null)}
        onConfirm={async () => {
          if (aggregateToDelete) {
            await deleteAggregateAlias(aggregateToDelete.id);
            setAggregateToDelete(null);
          }
        }}
        title={t('common.delete')}
        description={[t('models.deleteConfirm', { name: aggregateToDelete?.name }), referenceNotice('aggregate', aggregateToDelete?.id ?? null)].filter(Boolean).join(' ')}
        confirmText={t('common.delete')}
        variant="danger"
      />
    </div>
  );
}
