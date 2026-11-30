import React, { useEffect, useState, useMemo, useRef } from 'react';
import { apiFetch } from "@/lib/api";
import { useModelsStore, type AggregateCandidateInput } from '../stores/models';
import {
  Box,
  Search,
  RefreshCcw,
  ChevronRight,
  Plus,
  Save,
  Trash2,
  LayoutGrid,
  Zap,
  ArrowRight,
  Copy,
  Layers,
  ChevronUp,
  ChevronDown,
  PauseCircle,
  Ban,
  RotateCcw,
  Lock,
  Unlock
} from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Dialog, ConfirmDialog } from '../components/Modal';
import { CopyButton } from '../components/CopyButton';
import { parseServerDate } from '../utils/date';
import { fmtSec } from '../utils/format';
import { cn } from '../lib/utils'
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs';

function formatContextLength(n: number): string {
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

// 下游模式（downstreamMode）→ 协议；default 表示尽可能透传（不过滤账户）
const DOWNSTREAM_MODES = ['default', 'chat', 'responses', 'messages'];
const normalizeMode = (v: any): string => (DOWNSTREAM_MODES.includes(v) ? v : 'chat');
const downstreamLabelKey = (mode: string) => `models.downstream.${mode}`;
const downstreamHintKey = (mode: string) => `models.downstreamHint.${mode}`;
// 账户是否支持某协议：default 不调用（调用方已跳过）
const supports = (acc: any, proto: string) =>
  proto === 'chat' ? !!acc.chat_endpoint
  : proto === 'responses' ? !!acc.responses_endpoint
  : !!acc.messages_endpoint;

/// 固定端点账户的下游协议不是可选项 —— `supports` 会照端点字段回答，而这些账户的
/// 端点由后端钉死（codex → responses，gemini-pro / Code Assist → chat），
/// 所以这里单独判：别让表单给出一个存不下来的选择。混合绑定时返回 null。
const fixedProtocolFor = (acc: any): 'chat' | 'responses' | null =>
  acc?.category === 'codex' ? 'responses'
  : acc?.category === 'gemini-pro' ? 'chat'
  : null;

type TestScope = 'aliases' | 'aggregates' | 'models';
type QueueStatus = { isRunning: boolean; current: number; total: number; progress: number };
const IDLE_QUEUE: QueueStatus = { isRunning: false, current: 0, total: 0, progress: 0 };
const TEST_SCOPES: TestScope[] = ['aliases', 'aggregates', 'models'];

/// 别名没配 first_byte_timeout_secs 时后端实际用的值。
/// 与 `crates/llmux-core/src/adapters/mod.rs` 的 `FIRST_BYTE_TIMEOUT_SECS` 一致；
/// 这里只用于「显示生效值」，不参与请求构造 —— 改了后端要同步改这里。
const DEFAULT_FIRST_BYTE_TIMEOUT_SECS = 30;

/// 聚合别名的候选编辑行。两种形态：
/// - `alias_ref` / `aggregate_ref` 非空 → 引用一条别名，不填账户/模型；后端在保存时把它
///   完整展开（普通别名按绑定；聚合别名按它当前的候选拍平，从它的 active 起点轮转）。
/// - 否则是手工挑的一对 (账户, 模型)；`via_alias` / `via_aggregate` 是后端已有的来源标记，
///   编辑时原样送回才不会把 provenance 洗掉（改账户或模型即解绑）。
type AggregateCandidateRow = {
  account_id: number | '';
  model: string;
  alias_ref?: string;
  aggregate_ref?: string;
  via_alias?: string;
  via_aggregate?: string;
  upstream_api?: string;
  first_byte_timeout_secs?: number;
};
const isAliasRefRow = (c: AggregateCandidateRow) => c.alias_ref != null || c.aggregate_ref != null;
const isAggregateRefRow = (c: AggregateCandidateRow) => c.aggregate_ref != null;
/// 引用来源已消失（那条普通别名被删/改名）—— 后端保存时会 400，运行时也会跳过该候选。
const missingViaAlias = (c: AggregateCandidateRow, ordinary: { alias: string }[]) =>
  !!c.via_alias && !ordinary.some(a => a.alias === c.via_alias);
/// 同上，来源是聚合别名（`missing_aggregate_sources` 的另一半）。
const missingViaAggregate = (c: AggregateCandidateRow, aggregates: { alias: string }[]) =>
  !!c.via_aggregate && !aggregates.some(a => a.alias === c.via_aggregate);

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
  const { t, i18n } = useTranslation();
  const { availableModels, aliases, aggregateAliases, accounts, isLoading, streaming, healthCache, queueCache, fetchModels, streamModels, fetchAliases, fetchAggregateAliases, fetchAccounts, fetchSummary, addAlias, deleteAlias, saveAggregateAlias, deleteAggregateAlias, setAggregateActive, setAggregateLock, setModelDisabled, testModel } = useModelsStore();
  const safeModels = availableModels || [];
  const safeAccounts = accounts || [];
  const [search, setSearch] = useState('');
  const [activeProvider, setActiveProvider] = useState<string>('');
  const [isModalOpen, setIsModalOpen] = useState(false);
  // 目标下拉可能上百项 —— 输入筛选缩小选项，不重造组件
  const [targetFilter, setTargetFilter] = useState('');
  const [targetOpen, setTargetOpen] = useState(false);
  const [aliasForm, setAliasForm] = useState({ alias: '', target: '', provider: '', selectedAccountIds: [] as number[], preferredAccountId: null as number | null, downstreamMode: 'chat' as string, firstByteTimeoutSecs: null as number | null });
  // 选中的账户都是同一种固定端点账户 → 下游协议唯一，选择器改为只读展示。
  const selectedFixedProtocols = aliasForm.selectedAccountIds.map(id => fixedProtocolFor(safeAccounts.find(a => a.id === id)));
  const aliasFixedProtocol = selectedFixedProtocols.length > 0 && selectedFixedProtocols.every(p => p === selectedFixedProtocols[0])
    ? selectedFixedProtocols[0] : null;
  const aliasDownstreamMode = aliasFixedProtocol ?? (aliasForm.downstreamMode || 'default');
  // 提交时若强制模式选中了不支持的账户，提示并高亮
  const [aliasModeNotice, setAliasModeNotice] = useState<string | null>(null);
  // 测速/健康按账户隔离：key = accountId:modelId（避免同名模型互串）
  const healthKey = (accountId: number | null | undefined, modelId: string) => `${accountId ?? 'na'}:${modelId}`;
  const modelAccountId = (owned_by: string, modelId: string): number | null => {
    const m = safeModels.find(x => x.owned_by === owned_by && x.id === modelId);
    if (!m) return null;
    const acc = safeAccounts.find(a => a.alias === owned_by);
    return acc ? Number(acc.id) : null;
  };

  const [testResults, setTestResults] = useState<Record<string, { success: boolean; latency?: number; error?: string; loading?: boolean; lastChecked?: string; limitsCache?: any; limitsUpdatedAt?: string; via?: string | null; supported?: string[]; suspension?: { suspended: boolean; failures: number; remaining_secs: number; last_error?: string | null } | null }>>({});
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
  const [overwriteConfirm, setOverwriteConfirm] = useState<{ kind: 'ordinary'|'aggregate', alias: string, pending: any } | null>(null);
  const [editingAliasId, setEditingAliasId] = useState<number | null>(null);
  const [isAggregateModalOpen, setIsAggregateModalOpen] = useState(false);
  const [editingAggregateId, setEditingAggregateId] = useState<number | null>(null);
  const [aggregateForm, setAggregateForm] = useState<{ alias: string; downstreamMode: string; candidates: AggregateCandidateRow[]; firstByteTimeoutSecs: number | ''; adaptiveSplit: boolean; adaptiveMaxSpillPct: number }>({ alias: '', downstreamMode: 'chat', candidates: [{ account_id: '', model: '' }], firstByteTimeoutSecs: '', adaptiveSplit: false, adaptiveMaxSpillPct: 50 });
  const [aggregateFormNotice, setAggregateFormNotice] = useState<string | null>(null);
  /// 保存后后端回的话：别名候选展开成了什么、丢了哪些停用账户、协议不一致。
  /// 只有后端知道，不显示出来用户只会问「为什么没走到那个候选」。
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
    try {
      const res = await apiFetch('/api/models/health');
      if (res.ok) {
        const data: any[] = await res.json();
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
      }
    } catch (e) {
      console.error("Failed to fetch models health", e);
    }
  };

  // 1. 初始加载：models snapshot + summary 聚合(5→1)，随后增量流。summary 失败自动回退到 fan-out。
  useEffect(() => {
    fetchModels().then(() => streamModels(false));
    const ac = new AbortController();
    fetchSummary(ac.signal);
    return () => ac.abort();
  }, []);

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

  useEffect(() => {
    if (queueCache && runningScope) setQueueForScope(runningScope, queueCache as QueueStatus);
  }, [queueCache, runningScope]);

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

  // 有没有卡片处于冷却中 —— 只有这时候才需要每秒滴答，其他时候不白跑定时器。
  const anySuspended = useMemo(
    () => Object.values(testResults).some(r => r?.suspension?.suspended),
    [testResults],
  );
  // 冷却倒计时的时钟：`remaining_secs` 是后端算的快照，本地按秒递减才不会跳。
  const [nowTick, setNowTick] = useState(0);
  useEffect(() => {
    if (!anySuspended) return;
    const t = setInterval(() => setNowTick(n => n + 1), 1000);
    return () => clearInterval(t);
  }, [anySuspended]);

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

  // 挂载时对一次后端状态：前一秒刷新页面/在别的标签页起的队列也能正确显示进度，
  // 而不是卡在一个 0/N 的旧快照上。scope 由后端记录，不需要前端猜。
  useEffect(() => {
    fetchTestQueueStatus().then(status => {
      if (!status.isRunning) return;
      const scope = (status.scope as TestScope) ?? 'models';
      setRunningScope(scope);
      setQueueForScope(scope, status);
    });
  }, []);

  const providers = useMemo(() => {
    const p = Array.from(new Set((safeModels).map(m => m.owned_by)));
    return p;
  }, [safeModels]);

  // 当模型列表加载完成后，如果还没选厂商，默认选第一个
  useEffect(() => {
    if (providers.length > 0 && !activeProvider) {
      setActiveProvider(providers[0]);
    }
  }, [providers, activeProvider]);

  const filteredModels = useMemo(() => {
    return (safeModels).filter(m => {
      const matchSearch = (m.id ?? '').toLowerCase().includes(search.toLowerCase()) ||
                          (m.owned_by ?? '').toLowerCase().includes(search.toLowerCase());
      const matchProvider = m.owned_by === activeProvider;
      return matchSearch && matchProvider;
    }).sort((a, b) => (a.disabled ? 1 : 0) - (b.disabled ? 1 : 0));
  }, [safeModels, search, activeProvider]);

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
    await startTestQueue(items, scope);
    const status = await fetchTestQueueStatus();
    setQueueForScope(scope, status);
    setTestAllConfirm(false);
    setQueueNotice({ scope, label, count: items.length });
  };

  const executeTestAll = async () => {
    // 仅测试已配置别名的模型，并携带 accountId 以隔离同名模型
    const modelsToTest = aliases.map(a => {
      let accountId: number | undefined = undefined;
      if (a.account_ids) {
        try { const ids: number[] = JSON.parse(a.account_ids); if (ids.length) accountId = Number(ids[0]); } catch {}
      }
      if (accountId == null && a.preferred_account_id != null) accountId = Number(a.preferred_account_id);
      if (accountId == null && a.provider_id) {
        const acc = safeAccounts.find(x => x.alias === a.provider_id);
        if (acc) accountId = Number(acc.id);
      }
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
    const source = hasFilter
      ? filteredModels
      : safeModels.filter(m => m.owned_by === activeProvider);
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

  const handleAddAlias = async (e: React.FormEvent) => {
    e.preventDefault();
    try {
      // If editing and alias name changed, delete old alias first
      if (editingAliasId !== null) {
        const originalAlias = aliases.find(a => a.id === editingAliasId);
        if (originalAlias && originalAlias.alias !== aliasForm.alias) {
          await deleteAlias(editingAliasId);
        }
      }
      // 强制模式（非 default）下，选中账户必须支持该协议，否则 409 提示
      if (aliasDownstreamMode !== 'default') {
        const unsupported = aliasForm.selectedAccountIds.filter(id => {
          const acc = safeAccounts.find(a => a.id === id);
          return acc ? !supports(acc, aliasDownstreamMode) : true;
        });
        if (unsupported.length > 0) {
          setAliasModeNotice(`有 ${unsupported.length} 个已选账户不支持「${aliasDownstreamMode}」下游模式，请取消勾选或更换模式。`);
          return;
        }
      }
      await addAlias(
        aliasForm.alias,
        aliasForm.target,
        aliasForm.provider || undefined,
        aliasForm.selectedAccountIds.length > 0 ? aliasForm.selectedAccountIds : undefined,
        aliasForm.preferredAccountId ?? undefined,
        undefined,
        aliasDownstreamMode,
        aliasForm.firstByteTimeoutSecs,
        // 编辑态带上自身主键：否则后端把「同名」一律当创建，改自己的绑定会被判成冲突
        editingAliasId ?? undefined
      );
      showBgVerifyHint();
      setIsModalOpen(false);
      setEditingAliasId(null);
      setAliasForm({ alias: '', target: '', provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default', firstByteTimeoutSecs: null });
    } catch (err: any) {
      if (err?.status === 409 && err?.conflict === 'aggregate') {
        setOverwriteConfirm({ kind: 'aggregate', alias: aliasForm.alias, pending: { target: aliasForm.target, provider: aliasForm.provider, selectedAccountIds: aliasForm.selectedAccountIds, preferredAccountId: aliasForm.preferredAccountId, downstreamMode: aliasForm.downstreamMode } });
        return;
      }
      // 名字被**另一条**普通别名占用：这不是「要覆盖吗」的确认场景，也没有 confirm 逃生口，
      // 必须直说被谁占了（此前后端会静默改掉那一条的 target/绑定）。
      if (err?.status === 409 && err?.code === 'alias_name_taken') {
        setAliasModeNotice(`名字「${aliasForm.alias}」已被另一条别名占用${err.existingId != null ? `（#${err.existingId}）` : ''}，请换一个名字，或先删掉那一条。`);
        return;
      }
      // 服务端强制模式校验返回 409（alias_protocol_unsupported）：高亮提示
      if (err?.status === 409) {
        setAliasModeNotice(err?.message || `所选账户不支持「${aliasForm.downstreamMode}」下游模式，请取消勾选或更换模式。`);
        return;
      }
      console.error(err);
    }
  };

  const closeAliasModal = () => {
    setIsModalOpen(false);
    setEditingAliasId(null);
    setAliasModeNotice(null);
    setAliasForm({ alias: '', target: '', provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default', firstByteTimeoutSecs: null });
  };

  const openAggregateModal = (agg?: any) => {
    setAggregateFormNotice(null);
    if (agg) {
      setEditingAggregateId(agg.id);
      // 来源标记（via_alias / 别名自己强制的协议 / 超时）必须带进编辑态：
      // 丢了它，重新保存等于把「这一候选来自别名 d4」洗成一对裸的 (账户, 模型)，
      // 之后改 d4 不会再带动聚合。
      const candidates = (agg.candidates || []).map((c: any) => ({
        account_id: c.account_id,
        model: c.model,
        ...(c.via_alias ? { via_alias: c.via_alias } : {}),
        ...(c.via_aggregate ? { via_aggregate: c.via_aggregate } : {}),
        ...(c.upstream_api ? { upstream_api: c.upstream_api } : {}),
        ...(c.first_byte_timeout_secs != null ? { first_byte_timeout_secs: c.first_byte_timeout_secs } : {}),
      }));
      setAggregateForm({ alias: agg.alias, downstreamMode: normalizeMode((agg as any).upstream_api), candidates: candidates.length ? candidates : [{ account_id: '', model: '' }], firstByteTimeoutSecs: (agg as any).first_byte_timeout_secs ?? '', adaptiveSplit: !!(agg as any).adaptive_split, adaptiveMaxSpillPct: (agg as any).adaptive_max_spill_pct ?? 50 });
    } else {
      setEditingAggregateId(null);
      setAggregateForm({ alias: '', downstreamMode: 'default', candidates: [{ account_id: '', model: '' }], firstByteTimeoutSecs: '', adaptiveSplit: false, adaptiveMaxSpillPct: 50 });
    }
    setIsAggregateModalOpen(true);
  };

  const closeAggregateModal = () => {
    setIsAggregateModalOpen(false);
    setEditingAggregateId(null);
    setAggregateFormNotice(null);
    setAggregateForm({ alias: '', downstreamMode: 'default', candidates: [{ account_id: '', model: '' }], firstByteTimeoutSecs: '', adaptiveSplit: false, adaptiveMaxSpillPct: 50 });
  };

  /// 候选自带的协议与聚合强制的协议不一致 —— **保存会被后端 400**（2026-11-07 改，
  /// 此前只是 notes 警告 + 运行时跳过）。在编辑器里先说出来，并把两条出路写清楚，
  /// 否则用户只会看到「怎么没走到这个候选」。
  const aliasModeConflict = (aliasMode?: string | null) => {
    const aggMode = aggregateForm.downstreamMode;
    if (aggMode === 'default' || !aliasMode || aliasMode === 'default') return null;
    return aliasMode === aggMode ? null
      : `候选强制 ${aliasMode}，本聚合强制 ${aggMode} —— 保存会被拒：换掉这条候选，或改本聚合的上游协议`;
  };

  const handleSaveAggregate = async (e: React.FormEvent) => {
    e.preventDefault();
    const rows = aggregateForm.candidates;
    const candidates: AggregateCandidateInput[] = [];
    for (const c of rows) {
      if (isAliasRefRow(c)) {
        // 引用行还没选来源
        if (isAggregateRefRow(c) ? !c.aggregate_ref : !c.alias_ref) continue;
        candidates.push(isAggregateRefRow(c) ? { aggregate: c.aggregate_ref! } : { alias: c.alias_ref! });
        continue;
      }
      if (c.account_id === '' || c.model.trim() === '') continue;
      candidates.push({
        account_id: Number(c.account_id),
        model: c.model.trim(),
        ...(c.via_alias ? { via_alias: c.via_alias } : {}),
        ...(c.via_aggregate ? { via_aggregate: c.via_aggregate } : {}),
        ...(c.upstream_api ? { upstream_api: c.upstream_api } : {}),
        ...(c.first_byte_timeout_secs != null ? { first_byte_timeout_secs: c.first_byte_timeout_secs } : {}),
      });
    }
    if (!aggregateForm.alias.trim() || candidates.length === 0) return;
    // 引用来源已被删除的候选：后端保存时会 400（不能把坏配置悄悄存成「看起来正常」）。
    // 先在这儿说清该怎么办，比让用户点保存后吃一条英文错误串有用。
    const broken = rows.filter(c => !isAliasRefRow(c) && (missingViaAlias(c, aliases) || missingViaAggregate(c, aggregateAliases)));
    if (broken.length > 0) {
      setAggregateFormNotice(`候选来源已删除：${broken.map(c => c.via_aggregate
        ? `账户 #${c.account_id} ← 聚合别名 ${c.via_aggregate}`
        : `账户 #${c.account_id} ← 别名 ${c.via_alias}`).join('、')} —— 删掉这一行，或先建回同名别名再保存。`);
      return;
    }
    // 协议冲突：后端保存时 400（2026-11-07 改）。这里先拦是因为同一句中文提示能落到
    // 具体候选行上，比吃一条英文 400 有用。判据与后端一致：只看候选自己的
    // upstream_api（引用行 = 被引用那条记录强制的 upstream_api），default 不算冲突。
    const refMode = (c: AggregateCandidateRow) => isAggregateRefRow(c)
      ? aggregateAliases.find(a => a.alias === c.aggregate_ref)?.upstream_api
      : aliases.find(a => a.alias === c.alias_ref)?.upstream_api;
    const refLabel = (c: AggregateCandidateRow) => isAggregateRefRow(c) ? `聚合别名 ${c.aggregate_ref}` : `别名 ${c.alias_ref}`;
    const clash = rows.filter(c => aliasModeConflict(isAliasRefRow(c) ? refMode(c) : c.upstream_api));
    if (clash.length > 0) {
      setAggregateFormNotice(`协议冲突：${clash.map(c => isAliasRefRow(c) ? refLabel(c) : `账户 #${c.account_id} ${c.model}`).join('、')} 与本聚合强制的上游协议不一致 —— 删掉这些候选，或把上面的「上游协议」改成 default（或与之相同的值）。`);
      return;
    }
    // If editing and alias changed, delete old first
    if (editingAggregateId !== null) {
      const orig = aggregateAliases.find(a => a.id === editingAggregateId);
      if (orig && orig.alias !== aggregateForm.alias.trim()) {
        await deleteAggregateAlias(editingAggregateId);
      }
    }
    try {
      const timeout = aggregateForm.firstByteTimeoutSecs === '' ? null : Number(aggregateForm.firstByteTimeoutSecs);
      const notes = await saveAggregateAlias(aggregateForm.alias.trim(), candidates, undefined, undefined, aggregateForm.downstreamMode || 'default', timeout, { split: aggregateForm.adaptiveSplit, maxSpillPct: aggregateForm.adaptiveMaxSpillPct });
      setAggregateSaveNotes(notes);
      showBgVerifyHint();
      closeAggregateModal();
    } catch (err: any) {
      if (err?.status === 409 && err?.conflict === 'ordinary') {
        setOverwriteConfirm({ kind: 'ordinary', alias: aggregateForm.alias.trim(), pending: candidates });
        return;
      }
      setAggregateFormNotice(err?.message || '保存失败');
      console.error(err);
    }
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
           <Button
             variant="outline"
             size="sm"
             onClick={() => { streamModels(true); fetchHealth(); }}
             title={t('models.actions.refresh')}
           >
             <RefreshCcw size={16} className={cn((isLoading || streaming) && "animate-spin")} />
             {t('models.actions.refresh')}
           </Button>
        </div>
      </div>

      {bgVerifyHint && (
        <div className="flex items-center gap-2 text-sm text-muted-foreground bg-primary/10 border border-primary/20 rounded-lg px-3 py-2">
          <Zap size={14} className="animate-pulse text-primary" />
          {bgVerifyHint}
        </div>
      )}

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
            <Button
              variant="outline"
              size="sm"
              onClick={() => { setEditingAliasId(null); setAliasForm({ alias: '', target: '', provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default', firstByteTimeoutSecs: null }); setIsModalOpen(true); }}
            >
              <Plus size={16} />
              {t('models.createAlias')}
            </Button>
          </div>
        </div>
        {aliases.length > 0 && (
        <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-3">
              {aliases.map(a => {
                let aliasAccountId: number | null = null;
                if (a.account_ids) { try { const ids: number[] = JSON.parse(a.account_ids); if (ids.length) aliasAccountId = Number(ids[0]); } catch {} }
                if (aliasAccountId == null && a.preferred_account_id != null) aliasAccountId = Number(a.preferred_account_id);
                if (aliasAccountId == null && a.provider_id) { const acc = safeAccounts.find(x => x.alias === a.provider_id); if (acc) aliasAccountId = Number(acc.id); }
                const result = testResults[aliasAccountId != null ? healthKey(aliasAccountId, a.target_model) : a.target_model] ?? testResults[a.target_model];
                return (
                  <div
                    key={a.id}
                    onClick={() => {
                      let selectedIds: number[] = [];
                      if (a.account_ids) {
                        try { selectedIds = JSON.parse(a.account_ids); } catch {}
                      }
                      setAliasForm({
                        alias: a.alias,
                        target: a.target_model,
                        provider: a.provider_id || '',
                        selectedAccountIds: selectedIds,
                        preferredAccountId: a.preferred_account_id ?? null,
                        downstreamMode: normalizeMode((a as any).upstream_api),
                        firstByteTimeoutSecs: a.first_byte_timeout_secs ?? null,
                      });
                      setEditingAliasId(a.id);
                      setIsModalOpen(true);
                    }}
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
                          {!a.provider_id && aggregateAliases.some(g => g.alias === a.target_model) && !aliases.some(x => x.alias === a.target_model) && (
                            <span
                              className="shrink-0 text-[10px] px-1.5 py-0.5 rounded border text-violet-600 border-violet-500/40 bg-violet-500/10"
                              title={`目标是一条聚合别名（${aggregateAliases.find(g => g.alias === a.target_model)?.candidates.length ?? 0} 个候选）：请求按聚合路由`}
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
            <Button
              variant="outline"
              size="sm"
              onClick={() => openAggregateModal()}
            >
              <Layers size={16} />
              {t('models.aggregateAlias')}
            </Button>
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
        <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-3">
              {aggregateAliases.map(agg => {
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
                    onClick={() => openAggregateModal(agg)}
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
                        {pendingNote && <span className="text-xs text-warning font-bold truncate">{pendingNote}</span>}
                      </div>
                      <Button variant="ghost" size="icon" onClick={(e) => { e.stopPropagation(); setAggregateToDelete({ id: agg.id, name: agg.alias }); }} className="h-6 w-6 shrink-0 text-muted-foreground hover:text-destructive transition-all"><Trash2 size={12} /></Button>
                    </div>
                    <div className="space-y-1">
                      {agg.candidates.map((c: any, idx: number) => {
                        const acc = safeAccounts.find(a => a.id === c.account_id);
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
        )}
      </div>

      {/* Filters & Tabs */}
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-4 flex-wrap">
           <Tabs value={activeProvider} onValueChange={setActiveProvider} className="overflow-x-auto">
              <TabsList className="bg-muted/50 border border-border/50">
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
               hint={t('models.testModelsDesc', '有筛选时测筛选结果，无筛选时测当前账户全部模型')}
               queue={queueFor('models')}
               disabled={queueBusy}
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
                  onChange={e => setSearch(e.target.value)}
                  className={search ? 'pl-3' : 'pl-9'}
                />
             </div>
           </div>
        </div>
      </div>

      {/* Models Grid — key by owned_by:modelId so 同名模型在不同账户各有一张卡 */}
      <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 2xl:grid-cols-5 gap-4">
        {filteredModels.map((model) => {
          const isPlaceholder = model.id?.endsWith('-models-unavailable');
          const cardAccountId = modelAccountId(model.owned_by, model.id);
          const cardKey = healthKey(cardAccountId, model.id);
          const cardResult = (!isPlaceholder ? (testResults[cardKey] ?? testResults[model.id]) : undefined);
          // 连续失败暂停中（方案 A）：整卡打灰。倒计时按本地时钟递减
          // —— remaining_secs 是后端算的快照，每秒减一才不会跳。
          const susp = cardResult?.suspension;
          const suspended = Boolean(susp?.suspended);
          const remainingSecs = suspended ? Math.max(0, (susp!.remaining_secs) - nowTick) : 0;
          const cooldownText = remainingSecs > 0
            ? `${Math.floor(remainingSecs / 60)}:${String(remainingSecs % 60).padStart(2, '0')}`
            : '';
          return (
          <div key={`${model.owned_by}:${model.id}`} className={cn("p-4 rounded-xl border bg-card hover:border-primary/40 transition-all group flex flex-col justify-between min-h-[160px]",
            isPlaceholder ? "border-dashed border-warning/30 bg-warning/5" : "border-border",
            suspended && "opacity-60 grayscale-[0.5] border-muted-foreground/20",
            model.disabled && "opacity-50 grayscale border-muted-foreground/20",
          )}>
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
                     <div className={cn(
                       "w-1.5 h-1.5 rounded-full",
                       cardResult?.success ? "bg-success shadow-[0_0_8px_rgba(34,197,94,0.6)]" : "bg-destructive shadow-[0_0_8px_rgba(239,68,68,0.6)]"
                     )} title={cardResult?.error} />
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
                  <span className="text-xs text-success font-bold">{fmtSec(cardResult!.latency!)}</span>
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
                   onClick={() => handleTest(model.id, model.owned_by, cardAccountId ?? undefined)}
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
                     onClick={() => setModelDisabled(cardAccountId, model.id, false)}
                     disabled={queueBusy}
                     className="flex items-center gap-1 text-muted-foreground hover:text-success transition-colors disabled:opacity-50"
                     title={t('models.actions.enable', '解除禁用（恢复探测与曝光）')}
                   >
                     <RotateCcw size={12} />
                     {t('models.enableBtn', '解除禁用')}
                   </button>
                 ) : (
                   <button
                     onClick={() => setModelDisabled(cardAccountId, model.id, true)}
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
                   onClick={() => {
                      setEditingAliasId(null);
                      const matchingOwners = [...new Set(safeModels.filter(x => x.id === model.id).map(x => x.owned_by))];
                      const matchingIds = safeAccounts.filter(a => matchingOwners.includes(a.alias) && a.is_active === 1).map(a => a.id);
                      setAliasForm({ alias: '', target: model.id, provider: model.owned_by, selectedAccountIds: matchingIds, preferredAccountId: null, downstreamMode: 'default', firstByteTimeoutSecs: null });
                      setIsModalOpen(true);
                   }}
                   className="flex items-center gap-1 text-primary hover:opacity-80 transition-opacity"
                 >
                   {t('models.actions.assign')}
                   <ChevronRight size={12} />
                 </button>
               )}
            </div>
          </div>
        )})}
      </div>

      {/* Empty State */}
      {filteredModels.length === 0 && !isLoading && (
        <div className="py-20 text-center border-2 border-dashed border-border rounded-3xl">
           <p className="text-sm text-muted-foreground font-medium italic">
             {providers.length === 0 ? t('models.noAccountsConnected') : t('models.noModelsFound')}
           </p>
        </div>
      )}

      {/* Add Alias Modal */}
      <Dialog isOpen={isModalOpen} onClose={closeAliasModal} title={editingAliasId !== null ? t('models.editAlias') : t('models.createAlias')} size="lg">
        <form onSubmit={handleAddAlias} className="space-y-4">
          <div className="space-y-1.5">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.aliasName')}</label>
            <Input
              type="text" required value={aliasForm.alias}
              onChange={e => setAliasForm({...aliasForm, alias: e.target.value})}
              placeholder={t('models.aliasPlaceholder')}
            />
          </div>
          <div className="space-y-1.5">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.targetModel')}</label>
            {/* 单一可输入筛选的下拉框：别名与其他模型混排在同一列表里 */}
            <div className="relative">
              <Input
                type="text"
                value={aliasForm.target
                  ? (aliasForm.provider
                      ? `[${aliasForm.provider}] ${aliasForm.target}`
                      : (aggregateAliases.some(g => g.alias === aliasForm.target) && !aliases.some(a => a.alias === aliasForm.target)
                          ? `〔聚合→${aliasForm.target}〕`
                          : `[别名→${aliasForm.target}]`))
                  : targetFilter}
                onChange={e => {
                  setAliasForm({ ...aliasForm, target: '', provider: '' });
                  setTargetFilter(e.target.value);
                }}
                onFocus={() => { setTargetFilter(''); setTargetOpen(true); }}
                onBlur={() => setTimeout(() => setTargetOpen(false), 150)}
                placeholder={editingAliasId !== null && !aliasForm.target ? '' : t('models.targetSearchPlaceholder')}
                className="w-full h-10 cursor-pointer"
              />
              {targetOpen && (
                <div className="absolute z-50 mt-1 max-h-64 w-full overflow-auto rounded-md border border-input bg-background shadow-lg">
                  {(() => {
                    const q = targetFilter.toLowerCase();
                    const aliasItems = aliases
                      .filter(a => a.alias !== aliasForm.alias)
                      .filter(a => !q || a.alias.toLowerCase().includes(q));
                    const modelItems = safeModels
                      .filter(m => !m.disabled)
                      .filter(m => !q || (m.owned_by + ' ' + m.id).toLowerCase().includes(q));
                    // 聚合别名也能当 target：请求按聚合路由（选候选 / 故障转移 / 拨测）。
                    // 同名时普通别名优先（全仓口径），所以已存在的普通别名不在这里重复列。
                    const aggregateItems = aggregateAliases
                      .filter(g => g.alias !== aliasForm.alias)
                      .filter(g => !aliasItems.some(a => a.alias === g.alias))
                      .filter(g => !q || g.alias.toLowerCase().includes(q));
                    const pickAlias = (name: string) => {
                      // 重定向别名：provider 留空、不绑账户，请求沿别名链解析
                      setAliasForm({ ...aliasForm, target: name, provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default' });
                      setTargetFilter('');
                      setTargetOpen(false);
                    };
                    const pickModel = (owner: string, id: string) => {
                      const accts = safeAccounts;
                      // 按模型 id 匹配所有拥有该模型的账户，不只所选 owner，避免同名模型在多账户间被隐藏
                      const matchingAccounts = accts.filter(a => a.is_active === 1 && safeModels.some(m => m.id === id && m.owned_by === a.alias));
                      setAliasForm({
                        ...aliasForm,
                        target: id,
                        provider: owner,
                        selectedAccountIds: matchingAccounts.map(a => a.id),
                      });
                      setTargetFilter('');
                      setTargetOpen(false);
                    };
                    if (aliasItems.length === 0 && modelItems.length === 0 && aggregateItems.length === 0) {
                      return <p className="px-3 py-2 text-xs text-muted-foreground">{t('models.noTargetMatch')}</p>;
                    }
                    return (
                      <>
                        {aliasItems.map(a => (
                          <button
                            type="button"
                            key={`alias:${a.alias}`}
                            onMouseDown={e => { e.preventDefault(); pickAlias(a.alias); }}
                            className="block w-full px-3 py-1.5 text-left text-sm hover:bg-muted"
                          >
                            <span className="text-primary">[别名] {a.alias}</span>
                            <span className="ml-2 text-muted-foreground text-xs">→ {a.target_model}</span>
                          </button>
                        ))}
                        {aggregateItems.map(g => (
                          <button
                            type="button"
                            key={`aggregate:${g.alias}`}
                            onMouseDown={e => { e.preventDefault(); pickAlias(g.alias); }}
                            className="block w-full px-3 py-1.5 text-left text-sm hover:bg-violet-500/10"
                          >
                            <span className="text-violet-600 font-bold">〔聚合〕{g.alias}</span>
                            <span className="ml-2 text-muted-foreground text-xs">→ {g.candidates.length} 个候选 · 按聚合路由</span>
                          </button>
                        ))}
                        {modelItems.map(mod => (
                          <button
                            type="button"
                            key={`${mod.owned_by}:${mod.id}`}
                            onMouseDown={e => { e.preventDefault(); pickModel(mod.owned_by, mod.id); }}
                            className="block w-full px-3 py-1.5 text-left text-sm hover:bg-muted truncate"
                          >
                            [{mod.owned_by}] {mod.id}
                          </button>
                        ))}
                      </>
                    );
                  })()}
                </div>
              )}
            </div>
          </div>
          {(() => {
            const accts = safeAccounts;
            const matchingAccounts = aliasForm.target
              ? accts.filter(a => a.is_active === 1 && safeModels.some(m => m.id === aliasForm.target && m.owned_by === a.alias))
              : [];
            const otherAccounts = accts.filter(a => !matchingAccounts.some(m => m.id === a.id) && a.is_active === 1);
            // Unsupported accounts stay visible (with a per-row warning); the
            // runtime skips them for forced modes.
            const filtered = matchingAccounts;
            if (!aliasForm.target) return null;
            // 重定向别名（provider 为空 = 目标是另一个别名）：不绑账户，沿链解析
            if (!aliasForm.provider) {
              const aggTarget = aliasForm.target ? aggregateAliases.find(g => g.alias === aliasForm.target) : undefined;
              // 目标是聚合别名：请求按聚合路由（候选轮转 / 故障转移 / 联动拨测），
              // 与「重定向到另一条普通别名」是两回事，提示不能混着说。
              if (aggTarget && !aliases.some(a => a.alias === aliasForm.target)) {
                return (
                  <div className="space-y-1.5 border-t border-border pt-3">
                    <p className="text-xs text-violet-600 bg-violet-500/10 border border-violet-500/30 rounded px-2 py-1.5">
                      〔聚合〕目标指向聚合别名 <span className="font-bold">{aggTarget.alias}</span>（当前 {aggTarget.candidates.length} 个候选，活跃 #{aggTarget.active + 1}）——
                      这次请求按聚合路由：先打活跃候选，失败时按规则切换，拨测也覆盖它的全部候选。
                      <span className="block pt-0.5 text-muted-foreground">改这条别名时不用绑账户；聚合的候选在「聚合别名」里维护。</span>
                    </p>
                  </div>
                );
              }
              return (
                <div className="space-y-1.5 border-t border-border pt-3">
                  <p className="text-xs text-primary bg-primary/5 border border-primary/20 rounded px-2 py-1.5">
                    {t('models.aliasRedirectHint')}
                  </p>
                </div>
              );
            }
            return (
              <div className="space-y-1.5 border-t border-border pt-3">
                <label className="text-xs font-bold text-muted-foreground uppercase">
                  {t('models.bindAccounts')}
                  {filtered.length > 0 && (
                    <span className="ml-1 text-primary font-normal">({filtered.length})</span>
                  )}
                </label>
                <p className="text-xs text-muted-foreground">{t('models.bindAccountsHint')}</p>
                {aliasForm.target && filtered.length === 0 && (
                  <p className="text-xs text-warning">{t('models.noAccountsForModel')}</p>
                )}
                {aliasForm.target && otherAccounts.length > 0 && (
                  <p className="text-xs text-muted-foreground/60">{t('models.otherAccountsHidden', { count: otherAccounts.length })}</p>
                )}
                {filtered.length > 0 && (
                  <div className="flex items-center gap-2">
                    <button
                      type="button"
                      onClick={() => setAliasForm({...aliasForm, selectedAccountIds: filtered.map(a => a.id)})}
                      className="text-xs font-bold text-primary hover:underline"
                    >{t('models.selectAll')}</button>
                    <button
                      type="button"
                      onClick={() => setAliasForm({...aliasForm, selectedAccountIds: []})}
                      className="text-xs font-bold text-muted-foreground hover:underline"
                    >{t('models.deselectAll')}</button>
                  </div>
                )}
                <div className="max-h-32 overflow-y-auto space-y-1 border border-border rounded-lg p-2 bg-muted/30">
                  {filtered.map(a => {
                    const unsupported = aliasForm.downstreamMode !== 'default' && !supports(a, aliasForm.downstreamMode);
                    return (
                <label key={a.id} className={cn("flex items-center gap-2 px-2 py-1 rounded cursor-pointer", unsupported ? "bg-destructive/5 ring-1 ring-destructive/30" : "hover:bg-muted/50")}>
                  <input
                    type="checkbox"
                    checked={aliasForm.selectedAccountIds.includes(a.id)}
                    onChange={e => {
                      if (e.target.checked) {
                        setAliasForm({...aliasForm, selectedAccountIds: [...aliasForm.selectedAccountIds, a.id]});
                      } else {
                        setAliasForm({...aliasForm, selectedAccountIds: aliasForm.selectedAccountIds.filter(id => id !== a.id)});
                      }
                    }}
                    className="w-3.5 h-3.5 rounded accent-primary"
                  />
                  <span className="text-xs">[{a.provider_id}] {a.alias}</span>
                  {unsupported && (
                    <span className="text-[10px] text-destructive font-medium">{t('models.downstreamUnsupportedBadge', { mode: t(downstreamLabelKey(aliasForm.downstreamMode)) })}</span>
                  )}
                </label>
              )})}
                  {filtered.length === 0 && (
                    <p className="text-xs text-muted-foreground p-2">{t('accounts.noAccounts')}</p>
                  )}
                </div>
                {aliasForm.selectedAccountIds.length > 0 && (
                  <div className="space-y-1.5 border-t border-border pt-3">
                    <label className="text-xs font-bold text-muted-foreground uppercase">
                      {t('models.preferredAccount')}
                    </label>
                    <p className="text-xs text-muted-foreground">{t('models.preferredAccountHint')}</p>
                    <select
                      value={aliasForm.preferredAccountId ?? ''}
                      onChange={e => setAliasForm({...aliasForm, preferredAccountId: e.target.value ? Number(e.target.value) : null})}
                      className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm ring-offset-background focus:outline-none focus:ring-2 focus:ring-ring focus:ring-offset-2"
                    >
                      <option value="">{t('models.preferredAccountAuto')}</option>
                      {filtered.filter(a => aliasForm.selectedAccountIds.includes(a.id)).map(a => (
                        <option key={a.id} value={a.id}>[{a.provider_id}] {a.alias}</option>
                      ))}
                    </select>
                  </div>
                )}
              </div>
            );
          })()}
          <div className="space-y-1.5 border-t border-border pt-3">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.firstByteTimeout')}</label>
            <p className="text-xs text-muted-foreground">{t('models.firstByteTimeoutHint')}</p>
            <Input
              type="number" min={1} max={600} value={aliasForm.firstByteTimeoutSecs ?? ''}
              onChange={e => setAliasForm({...aliasForm, firstByteTimeoutSecs: e.target.value ? Number(e.target.value) : null})}
              placeholder={t('models.firstByteTimeoutPlaceholder')}
            />
          </div>
          <div className="space-y-1.5 border-t border-border pt-3">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.downstreamMode')}</label>
            {aliasFixedProtocol ? (
              <>
                <p className="text-xs font-mono text-muted-foreground">{aliasFixedProtocol}</p>
                <p className="text-xs text-muted-foreground">
                  {t('models.fixedProtocolHint', {
                    category: t(`accounts.categoryOptions.${aliasFixedProtocol === 'chat' ? 'gemini-pro' : 'codex'}`),
                    protocol: aliasFixedProtocol,
                  })}
                </p>
              </>
            ) : (
              <>
                <p className="text-xs text-muted-foreground">{t(downstreamHintKey(aliasForm.downstreamMode))}</p>
                <select
                  value={aliasForm.downstreamMode}
                  onChange={e => {
                    const mode = e.target.value;
                    // 切换模式时，移除不再支持该协议的已选账户
                    const nextSelected = mode === 'default' ? aliasForm.selectedAccountIds
                      : aliasForm.selectedAccountIds.filter(id => {
                          const acc = safeAccounts.find(a => a.id === id);
                          return acc ? supports(acc, mode) : false;
                        });
                    setAliasModeNotice(null);
                    setAliasForm({ ...aliasForm, downstreamMode: mode, selectedAccountIds: nextSelected });
                  }}
                  className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm"
                >
                  {DOWNSTREAM_MODES.map(m => (
                    <option key={m} value={m}>{t(downstreamLabelKey(m))}</option>
                  ))}
                </select>
              </>
            )}
            {aliasModeNotice && (
              <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1.5">{aliasModeNotice}</p>
            )}
          </div>
          <div className="pt-4 flex gap-3">
             <Button type="button" variant="outline" onClick={closeAliasModal} className="flex-1">{t('common.cancel')}</Button>
             <Button type="submit" className="flex-1">
               <Save size={16} /> {editingAliasId !== null ? t('common.update') : t('common.save')}
             </Button>
          </div>
        </form>
      </Dialog>

      {/* Aggregate Alias Modal */}
      <Dialog isOpen={isAggregateModalOpen} onClose={closeAggregateModal} title={editingAggregateId !== null ? t('models.editAlias') : t('models.aggregateAlias')}>
        <form onSubmit={handleSaveAggregate} className="space-y-4">
          <div className="space-y-1.5">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.aliasName')}</label>
            <Input type="text" required value={aggregateForm.alias} onChange={e => setAggregateForm({ ...aggregateForm, alias: e.target.value })} placeholder={t('models.aliasPlaceholder')} />
          </div>
          <div className="space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <label className="text-xs font-bold text-muted-foreground uppercase">候选列表（顶部为默认）</label>
              <div className="flex items-center gap-1.5">
                <Button type="button" variant="outline" size="sm" onClick={() => setAggregateForm({ ...aggregateForm, candidates: [...aggregateForm.candidates, { account_id: '', model: '' }] })}>+ 添加候选</Button>
                <Button type="button" variant="outline" size="sm" title="引用一条普通别名：保存时展开成它当前绑定的账户和模型" onClick={() => setAggregateForm({ ...aggregateForm, candidates: [...aggregateForm.candidates, { account_id: '', model: '', alias_ref: '' }] })}>+ 引用别名</Button>
                {/* 引用聚合同样是「保存时拍平」，只是来源换成另一个聚合的候选列表；
                    视觉上用紫色和普通别名引用区分开，避免两行看起来一模一样。 */}
                <Button type="button" variant="outline" size="sm" className="border-violet-500/50 text-violet-600 hover:bg-violet-500/10 hover:text-violet-600" title="引用一条聚合别名：保存时把它的候选整体拍平进来（从它的活跃位置开始）" onClick={() => setAggregateForm({ ...aggregateForm, candidates: [...aggregateForm.candidates, { account_id: '', model: '', aggregate_ref: '' }] })}>+ 引用聚合别名</Button>
              </div>
            </div>
            {aggregateFormNotice && (
              <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1.5">{aggregateFormNotice}</p>
            )}
            <div className="space-y-2 max-h-72 overflow-y-auto overflow-x-hidden border border-border rounded-lg p-2 bg-muted/30">
              {aggregateForm.candidates.map((c, idx) => (
                <div key={idx} className="flex items-start gap-2 p-2 bg-card border border-border rounded-lg min-w-0">
                  <span className="text-xs font-bold w-5 shrink-0 pt-2">#{idx+1}</span>
                  <div className="flex-1 flex flex-col gap-1.5 min-w-0">
                    {isAggregateRefRow(c) ? (
                      (() => {
                        const ref = aggregateAliases.find(a => a.alias === c.aggregate_ref);
                        return (
                          <>
                            <select
                              value={c.aggregate_ref ?? ''}
                              onChange={e => {
                                const next = [...aggregateForm.candidates];
                                next[idx] = { account_id: '', model: '', aggregate_ref: e.target.value };
                                setAggregateForm({ ...aggregateForm, candidates: next });
                              }}
                              className="w-full min-w-0 h-8 px-2 rounded-md border border-violet-500/50 bg-violet-500/5 text-sm"
                            >
                              <option value="">选择聚合别名</option>
                              {/* 不含本聚合自己：自引用会被后端 400（同名冲突那一步还会把它删掉）。
                                  列的是**当前存的候选列表**，保存时看到的就是这份快照。 */}
                              {aggregateAliases.filter(a => a.alias !== aggregateForm.alias.trim()).map(a => (
                                <option key={a.id} value={a.alias}>〔聚合〕{a.alias} · {a.candidates.length} 个候选</option>
                              ))}
                            </select>
                            {ref && (
                              <p className="text-xs text-violet-600">
                                保存时拍平 {ref.candidates.length} 个候选（从它的活跃位置 #{ref.active + 1} 起轮转）· 来源记作聚合别名 {ref.alias}
                                <span className="pl-1 text-muted-foreground">（那条聚合改了候选要重新保存本聚合才会跟着变；删掉它则这些候选运行时被跳过、不计失败）</span>
                              </p>
                            )}
                            {c.aggregate_ref && aliasModeConflict(ref?.upstream_api) && (
                              <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">{aliasModeConflict(ref?.upstream_api)}</p>
                            )}
                            {!c.aggregate_ref && <p className="text-xs text-muted-foreground">引用聚合别名：不填账户/模型，由后端把它的候选整体拍平进来。</p>}
                          </>
                        );
                      })()
                    ) : isAliasRefRow(c) ? (
                      (() => {
                        const ref = aliases.find(a => a.alias === c.alias_ref);
                        let boundCount = 0;
                        if (ref?.account_ids) { try { const ids = JSON.parse(ref.account_ids); if (Array.isArray(ids)) boundCount = ids.length; } catch {} }
                        return (
                          <>
                            <select
                              value={c.alias_ref ?? ''}
                              onChange={e => {
                                const next = [...aggregateForm.candidates];
                                next[idx] = { account_id: '', model: '', alias_ref: e.target.value };
                                setAggregateForm({ ...aggregateForm, candidates: next });
                              }}
                              className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm"
                            >
                              <option value="">选择普通别名</option>
                              {/* 只列普通别名，且不含本聚合自己：引用聚合别名要走上面那个按钮
                                  （后端按 `via_aggregate` 记来源），引用自己则会被保存路由 400 ——
                                  别给出存不下来的选项。 */}
                              {aliases.filter(a => a.alias !== aggregateForm.alias.trim()).map(a => (
                                <option key={a.id} value={a.alias}>别名 {a.alias} → {a.target_model}</option>
                              ))}
                            </select>
                            {ref && (
                              <p className="text-xs text-muted-foreground">
                                保存时展开为 {boundCount} 个账户 · 超时 {ref.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS}s
                                <span className="pl-1">（这条别名改绑定后，重新保存本聚合才会跟着变）</span>
                              </p>
                            )}
                            {c.alias_ref && aliasModeConflict(ref?.upstream_api) && (
                              <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">{aliasModeConflict(ref?.upstream_api)}</p>
                            )}
                            {!c.alias_ref && <p className="text-xs text-muted-foreground">引用普通别名：不填账户/模型，由后端按那条别名当前的绑定展开。</p>}
                          </>
                        );
                      })()
                    ) : (
                      <>
                    <select
                      value={c.account_id}
                      onChange={e => {
                        const next = [...aggregateForm.candidates];
                        // 改了账户 = 这一行不再「就是那条别名的展开」，来源标记要解绑，
                        // 否则它还会被当成 d4 的候选、继续吃 d4 的协议与超时。
                        next[idx] = { ...next[idx], account_id: e.target.value ? Number(e.target.value) : '', via_alias: undefined, upstream_api: undefined, first_byte_timeout_secs: undefined };
                        setAggregateForm({ ...aggregateForm, candidates: next });
                      }}
                      className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm"
                    >
                      <option value="">选择账户</option>
                      {safeAccounts.filter(a => a.is_active === 1).map(a => (
                        <option key={a.id} value={a.id}>[{a.provider_id}] {a.alias}</option>
                      ))}
                    </select>
                    {(() => {
                      const accAlias = safeAccounts.find(a => a.id === c.account_id)?.alias;
                      const modelsForAccount = c.account_id ? safeModels.filter(m => m.owned_by === accAlias && !m.disabled) : [];
                      const hasModels = modelsForAccount.length > 0;
                      const inList = hasModels && modelsForAccount.some(m => m.id === c.model);
                      return (
                        <select
                          value={c.model}
                          disabled={!c.account_id}
                          onChange={e => {
                            const next = [...aggregateForm.candidates];
                            next[idx] = { ...next[idx], model: e.target.value, via_alias: undefined, upstream_api: undefined, first_byte_timeout_secs: undefined };
                            setAggregateForm({ ...aggregateForm, candidates: next });
                          }}
                          className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm disabled:opacity-50"
                        >
                          <option value="">{!c.account_id ? "请先选择账户" : hasModels ? "选择模型" : "暂无可用模型"}</option>
                          {modelsForAccount.map(m => (
                            <option key={`${m.owned_by}:${m.id}`} value={m.id}>{m.id}</option>
                          ))}
                          {!inList && c.model && <option value={c.model}>{c.model} (不在列表)</option>}
                        </select>
                      );
                    })()}
                        {c.via_alias && (
                          <p className={cn("text-xs font-medium", missingViaAlias(c, aliases) ? "text-destructive" : "text-muted-foreground")}>
                            {missingViaAlias(c, aliases)
                              ? `来源别名 ${c.via_alias} 已不存在 —— 删掉这一行，或先建回同名别名`
                              : `来自别名 ${c.via_alias}${c.first_byte_timeout_secs != null ? ` · 超时 ${c.first_byte_timeout_secs}s` : ''}`}
                          </p>
                        )}
                        {c.upstream_api && aliasModeConflict(c.upstream_api) && (
                          <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">{aliasModeConflict(c.upstream_api)}</p>
                        )}
                    {(() => {
                      if (aggregateForm.downstreamMode === 'default' || c.account_id === '') return null;
                      const acc = safeAccounts.find(a => a.id === c.account_id);
                      if (acc && !supports(acc, aggregateForm.downstreamMode)) {
                        return <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">{t('models.accountUnsupportedMode', { mode: t(downstreamLabelKey(aggregateForm.downstreamMode)) })}</p>;
                      }
                      return null;
                    })()}
                      </>
                    )}
                  </div>
                  <div className="flex flex-col gap-1 shrink-0">
                    <Button type="button" variant="ghost" size="icon" className="h-7 w-7" disabled={idx === 0} onClick={() => {
                      const next = [...aggregateForm.candidates];
                      const tmp = next[idx-1]; next[idx-1] = next[idx]; next[idx] = tmp;
                      setAggregateForm({ ...aggregateForm, candidates: next });
                    }}><ChevronUp size={12} /></Button>
                    <Button type="button" variant="ghost" size="icon" className="h-7 w-7" disabled={idx === aggregateForm.candidates.length - 1} onClick={() => {
                      const next = [...aggregateForm.candidates];
                      const tmp = next[idx+1]; next[idx+1] = next[idx]; next[idx] = tmp;
                      setAggregateForm({ ...aggregateForm, candidates: next });
                    }}><ChevronDown size={12} /></Button>
                    <Button type="button" variant="ghost" size="icon" className="h-7 w-7 text-destructive" disabled={aggregateForm.candidates.length <= 1} onClick={() => {
                      setAggregateForm({ ...aggregateForm, candidates: aggregateForm.candidates.filter((_, i) => i !== idx) });
                    }}><Trash2 size={12} /></Button>
                  </div>
                </div>
              ))}
            </div>

            <p className="text-xs text-muted-foreground">顶部候选为默认模型，排序即改默认/顺序。每行可以是一对独立账户+模型，也可以引用一条普通别名（保存时展开成它当前的绑定）。</p>
          </div>
          <div className="space-y-1.5 border-t border-border pt-3">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.downstreamMode')}</label>
            <p className="text-xs text-muted-foreground">{t(downstreamHintKey(aggregateForm.downstreamMode))}{aggregateForm.downstreamMode !== 'default' && t('models.downstreamHintValidate')}</p>
            <select
              value={aggregateForm.downstreamMode}
              onChange={e => setAggregateForm({...aggregateForm, downstreamMode: e.target.value})}
              className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm"
            >
              {DOWNSTREAM_MODES.map(m => (
                <option key={m} value={m}>{t(downstreamLabelKey(m))}</option>
              ))}
            </select>
          </div>
          <div className="space-y-1.5 border-t border-border pt-3">
            <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.firstByteTimeout')}</label>
            <p className="text-xs text-muted-foreground">{t('models.firstByteTimeoutHint')}</p>
            <Input
              type="number"
              min={1}
              max={600}
              value={aggregateForm.firstByteTimeoutSecs}
              onChange={e => setAggregateForm({...aggregateForm, firstByteTimeoutSecs: e.target.value === '' ? '' : Number(e.target.value)})}
              placeholder={t('models.firstByteTimeoutPlaceholder')}
              className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm"
            />
          </div>
          <div className="space-y-1.5 border-t border-border pt-3">
            <label className="flex items-center gap-2 cursor-pointer select-none">
              <input
                type="checkbox"
                checked={aggregateForm.adaptiveSplit}
                onChange={e => setAggregateForm({ ...aggregateForm, adaptiveSplit: e.target.checked })}
                className="w-4 h-4 rounded accent-primary shrink-0"
              />
              <span className="text-xs font-bold text-muted-foreground uppercase">性能自适应分流</span>
            </label>
            <p className="text-xs text-muted-foreground">
              主候选比自身历史基线明显变慢（TTFT 升高 / tokens/s 下降）时，按比例把部分请求分流到后面的候选；健康时仍全走主候选。默认关闭，只影响本聚合。
            </p>
            {aggregateForm.adaptiveSplit && (
              <div className="flex items-center gap-2 pt-1">
                <span className="text-xs text-muted-foreground shrink-0">最大分流比例</span>
                <input
                  type="range"
                  min={10}
                  max={90}
                  step={5}
                  value={aggregateForm.adaptiveMaxSpillPct}
                  onChange={e => setAggregateForm({ ...aggregateForm, adaptiveMaxSpillPct: Number(e.target.value) })}
                  className="flex-1 accent-primary"
                />
                <span className="text-xs font-mono w-10 text-right">{aggregateForm.adaptiveMaxSpillPct}%</span>
              </div>
            )}
          </div>
          <div className="pt-4 flex gap-3">
            <Button type="button" variant="outline" onClick={closeAggregateModal} className="flex-1">{t('common.cancel')}</Button>
            <Button type="submit" className="flex-1"><Save size={16} /> {t('common.save')}</Button>
          </div>
        </form>
      </Dialog>

      <ConfirmDialog
        isOpen={!!overwriteConfirm}
        onClose={() => setOverwriteConfirm(null)}
        onConfirm={async () => {
          if (!overwriteConfirm) return;
          if (overwriteConfirm.kind === 'ordinary') {
            // 覆盖重存要带**表单里选的上游协议**，不是写死的 'chat'：写死会在
            // 「聚合本来强制 responses」这种情形下当场造出一条协议冲突的候选，
            // 而现在协议冲突是保存时 400（2026-11-07），这条路径会直接失败。
            await saveAggregateAlias(overwriteConfirm.alias, overwriteConfirm.pending, undefined, true, aggregateForm.downstreamMode || 'default');
            closeAggregateModal();
          } else {
            const pd = overwriteConfirm.pending;
            await addAlias(overwriteConfirm.alias, pd.target, pd.provider || undefined, pd.selectedAccountIds?.length ? pd.selectedAccountIds : undefined, pd.preferredAccountId ?? undefined, true, pd.downstreamMode || 'chat');
            setIsModalOpen(false);
            setEditingAliasId(null);
            setAliasForm({ alias: '', target: '', provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default', firstByteTimeoutSecs: null });
          }
          setOverwriteConfirm(null);
        }}
        title={overwriteConfirm?.kind === 'ordinary' ? '覆盖普通别名？' : '覆盖聚合别名？'}
        description={overwriteConfirm?.kind === 'ordinary' ? `别名 "${overwriteConfirm?.alias}" 已是普通别名，确认用聚合别名覆盖？普通别名将被删除，密钥授权予以保留。` : `别名 "${overwriteConfirm?.alias}" 已是聚合别名，确认用普通别名覆盖？聚合别名将被删除，密钥授权予以保留。`}
        confirmText="确认覆盖"
        variant="warning"
      />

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
        description={t('models.deleteConfirm', { name: aliasToDelete?.name })}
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
        description={t('models.deleteConfirm', { name: aggregateToDelete?.name })}
        confirmText={t('common.delete')}
        variant="danger"
      />
    </div>
  );
}
