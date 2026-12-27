import type { RouteDecision } from '@/components/Models/RouteDecisions';
import { expandCompactHealthRows } from '@/components/Models/healthRows';
import { getFreshAccounts } from './accounts';
import { create } from 'zustand';
import { apiFetch } from "@/lib/api";

export interface AvailableModel {
  id: string;
  name?: string;
  object: string;
  created: number;
  owned_by: string;
  error?: string;
  context_length?: number;
  disabled?: boolean;
}

export interface ModelAlias {
  id: number;
  alias: string;
  target_model: string;
  provider_id: string | null;
  account_ids: string | null;
  preferred_account_id?: number | null;
  /// 线上字段是 snake_case（后端 `ModelAlias` 没有 rename_all）——
  /// 此前这里写成 `firstByteTimeoutSecs`，取到的永远是 undefined，
  /// 于是列表里的超时值和编辑弹窗的回填都是空的。
  first_byte_timeout_secs: number | null;
}

export interface Account {
  balance_status?: import('@/lib/balance').BalanceStatus;
  id: number;
  alias: string;
  provider_id: string;
  base_url: string | null;
  is_active: number;
  chat_endpoint?: string | null;
  responses_endpoint?: string | null;
  messages_endpoint?: string | null;
}

export interface PerAccountMeta {
  updatedAt: number;
  error?: string | null;
  count: number;
}

export interface AggregateCandidate {
  account_id: number;
  model: string;
  /// 这一候选来自哪条**普通别名**（后端保存时展开，回编辑时原样送回即可保留来源）。
  via_alias?: string | null;
  /// 这一候选来自哪条**聚合别名**（后端把那条聚合拍平进来时打的标记）。
  /// 与 `via_alias` 互斥；来源聚合被删后这张候选会在运行时被跳过、不计失败。
  via_aggregate?: string | null;
  /// 候选来源标记保留用于级联刷新；协议路由由网关自动决定。
  first_byte_timeout_secs?: number | null;
}
/// 提交给后端的候选：要么是一对 (账户, 模型)，要么是引用 ——
/// `{"alias": "d4"}` 引用普通别名，`{"aggregate": "G"}` 引用聚合别名
/// （两者都由后端在保存时完整展开成具体绑定）。
export type AggregateCandidateInput = AggregateCandidate | { alias: string } | { aggregate: string };

export interface AggregateAlias {
  id: number;
  alias: string;
  candidates: AggregateCandidate[];
  /// 引用来源已经不存在的候选是哪几个别名（运行时会被跳过，不计失败）。
  missing_alias_sources?: string[];
  /// 同上，来源是**聚合别名**的那一批（`via_aggregate`）。
  missing_aggregate_sources?: string[];
  interval_secs: number;
  /// 首字节超时（秒）。null = 走后端默认 30s（aggregate.rs 的 payload 用同一个字段名）。
  first_byte_timeout_secs?: number | null;
  /// 性能自适应调度开关（默认关闭）。开启后主候选拥塞、流式首包超时或软断路时避让到备用候选。
  adaptive_split?: boolean;
  /// 兼容列：后端默认 100；自适应调度不再按比例分流。
  adaptive_max_spill_pct?: number;
  /// 软断路器运行时状态：closed | open | half_open。
  circuit_state?: string;
  circuit_open_remaining_secs?: number;
  /// 兼容旧契约：等价于 circuit_state != closed 且 split_acc 恒为 0。
  degraded?: boolean;
  split_acc?: number;
  active: number;
  locked?: number | boolean | null;
  last_status: (boolean | null)[];
  pending_target: number | null;
  confirm_count: number;
}

interface ModelsState {
  availableModels: AvailableModel[];
  cachedAt: number | null;
  aliases: ModelAlias[];
  aggregateAliases: AggregateAlias[];
  accounts: Account[];
  isLoading: boolean;
  streaming: boolean;
  perAccountMeta: Record<string, PerAccountMeta>;
  routeDecisions: RouteDecision[];
  healthCache: any[] | null;
  queueCache: { isRunning: boolean; current: number; total: number; progress: number; scope?: string } | null;
  error: string | null;
  fetchModels: (force?: boolean) => Promise<void>;
  streamModels: (force?: boolean) => Promise<void>;
  refreshAccountModels: (accountId: number, alias?: string) => Promise<void>;
  fetchAliases: () => Promise<void>;
  fetchAggregateAliases: () => Promise<void>;
  fetchAccounts: () => Promise<void>;
  fetchSummary: (signal?: AbortSignal) => Promise<{ queue?: ModelsState['queueCache'] } | null>;
  addAlias: (alias: string, targetModel: string, providerId?: string, accountIds?: number[], preferredAccountId?: number, confirm?: boolean, firstByteTimeoutSecs?: number | null, id?: number) => Promise<void>;
  deleteAlias: (id: number) => Promise<void>;
  saveAggregateAlias: (alias: string, candidates: AggregateCandidateInput[], intervalSecs?: number, confirm?: boolean, firstByteTimeoutSecs?: number | null, adaptive?: { split: boolean; maxSpillPct: number }, id?: number) => Promise<string[]>;
  deleteAggregateAlias: (id: number) => Promise<void>;
  setAggregateActive: (id: number, active: number) => Promise<void>;
  setAggregateLock: (id: number, locked: boolean, active?: number) => Promise<void>;
  setModelDisabled: (accountId: number, model: string, disabled: boolean) => Promise<void>;
  testModel: (modelId: string, providerId?: string, accountId?: number) => Promise<{ success: boolean; error?: string; latency?: number; status?: number; via?: string | null; supported?: string[]; mismatchedConfig?: string | null }>;
  startTestQueue: (models: { model: string, providerId: string, accountId?: number }[], scope?: string) => Promise<{ success: boolean; error?: string }>;
  fetchTestQueueStatus: () => Promise<{ isRunning: boolean; current: number; total: number; progress: number; scope?: string }>;
}

let summarySequence = 0;
let streamAbort: AbortController | null = null;
let modelRequest: Promise<void> | null = null;
const accountModelRequests = new Map<number, Promise<void>>();

// Only project the public model-routing fields, even for a full accounts response.
function modelAccount(row: Account & { category?: string; anthropic_base_url?: string | null; default_protocol?: string }) {
  const { id, alias, provider_id, category, base_url, anthropic_base_url, is_active,
    chat_endpoint, responses_endpoint, messages_endpoint, balance_status, default_protocol } = row;
  return { id, alias, provider_id, category, base_url, anthropic_base_url, is_active,
    chat_endpoint, responses_endpoint, messages_endpoint, balance_status, default_protocol };
}

async function loadCatalog(force: boolean, stream: boolean, set: import('zustand').StoreApi<ModelsState>['setState'], get: () => ModelsState, scope?: { accountId: number; owner: string }): Promise<void> {
  if (scope) {
    const existing = accountModelRequests.get(scope.accountId);
    if (existing) return existing;
  }
  // A live stream also satisfies snapshot readers, but not vice versa.
  if (!scope && modelRequest && !force && (!stream || get().streaming)) return modelRequest;
  if (!scope) streamAbort?.abort();
  const ac = new AbortController();
  if (!scope) streamAbort = ac;
  async function snapshot(force: boolean, signal: AbortSignal) {
      try {
        const url = force ? '/api/models/available?force=true' : '/api/models/available';
        const res = await apiFetch(url, { signal });
        if (!res.ok) throw new Error('Failed to fetch available models');
        const json = await res.json();
        const models = Array.isArray(json) ? json : (json.data || []);
        const cachedAt = json.cached_at ?? null;
        const perAccountMeta: Record<string, PerAccountMeta> = {};
        if (Array.isArray(json.per_account)) {
          for (const p of json.per_account) {
            perAccountMeta[p.alias] = { updatedAt: p.updated_at ?? 0, error: p.error ?? null, count: p.count ?? 0 };
          }
        }
        if (!signal?.aborted) set({ availableModels: reconcileFlags(models), cachedAt, perAccountMeta, isLoading: false });
      } catch (err: any) {
        if (!signal?.aborted) set({ error: err.message, isLoading: false });
      }
  }
  async function refresh() {
    let receivedSnapshot = false;
    try {
      const url = scope
        ? `/api/models/available/stream?accounts=${encodeURIComponent(scope.accountId)}&force=true`
        : force ? '/api/models/available/stream?force=true' : '/api/models/available/stream';
      const res = await apiFetch(url, { headers: { Accept: 'text/event-stream' }, signal: ac.signal });
      if (!res.ok || !res.body) throw new Error(`Stream failed: ${res.status}`);
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buf = '';
      while (true) {
        const { done, value } = await reader.read();
        if (ac.signal.aborted) return;
        if (done) throw new Error('Model refresh ended before done');
        buf += decoder.decode(value, { stream: true });
        buf = buf.replace(/\r\n/g, '\n');
        let sep: number;
        while ((sep = buf.indexOf('\n\n')) !== -1) {
          const frame = buf.slice(0, sep);
          buf = buf.slice(sep + 2);
          let event = 'message';
          let data = '';
          for (const line of frame.split('\n')) {
            if (line.startsWith('event:')) event = line.slice(6).trim();
            else if (line.startsWith('data:')) data += line.slice(5).trimStart();
          }
          if (!data) continue;
          const payload = JSON.parse(data);
          if (event === 'snapshot') {
            if (!Array.isArray(payload.data)) throw new Error('Invalid model snapshot');
            receivedSnapshot = true;
            const models: AvailableModel[] = payload.data;
            if (scope) continue;
            const meta: Record<string, PerAccountMeta> = {};
            if (Array.isArray(payload.per_account)) {
              for (const p of payload.per_account) meta[p.alias] = { updatedAt: p.updated_at ?? 0, error: p.error ?? null, count: p.count ?? 0 };
            }
            set({ isLoading: false, availableModels: reconcileFlags(models), cachedAt: payload.cached_at ?? null, perAccountMeta: meta });
          } else if (event === 'account') {
            const alias: string = payload.alias;
            if (scope && (alias !== scope.owner || Number(payload.account_id) !== scope.accountId)) continue;
            const incoming: AvailableModel[] = payload.models || [];
            const updatedAt: number = payload.updated_at ?? Math.floor(Date.now() / 1000);
            set(s => ({
              availableModels: mergeAccountModels(s.availableModels, alias, reconcileFlags(incoming)),
              perAccountMeta: { ...s.perAccountMeta, [alias]: { updatedAt, error: payload.error ?? null, count: incoming.length } },
              cachedAt: Math.max(s.cachedAt ?? 0, updatedAt),
            }));
          } else if (event === 'error') {
            throw new Error(payload.error || 'Model refresh failed');
          } else if (event === 'done') {
            if (!receivedSnapshot) throw new Error('Missing model snapshot');
            return;
          }
        }
      }
    } catch (err) {
      if (ac.signal.aborted) return;
      // Never force a second upstream refresh after a partial success.
      if (!scope && !receivedSnapshot) await snapshot(false, ac.signal);
      if (!ac.signal.aborted) set({ error: err instanceof Error ? err.message : String(err) });
    }
  }
  if (!scope) set({ streaming: stream, isLoading: !get().availableModels.length, error: null });
  const request = stream ? refresh() : snapshot(force, ac.signal);
  if (scope) accountModelRequests.set(scope.accountId, request);
  else modelRequest = request;
  try { await request; } finally {
    if (scope) {
      if (accountModelRequests.get(scope.accountId) === request) accountModelRequests.delete(scope.accountId);
    } else if (streamAbort === ac) {
      ac.abort();
      streamAbort = null;
      modelRequest = null;
      set({ streaming: false, isLoading: false });
    }
    if (!streamAbort && !accountModelRequests.size) pendingFlags.clear();
  }
}

// Ignore stale flags from snapshots already in flight when a toggle succeeded.
const pendingFlags = new Map<string, boolean>();
function reconcileFlags(rows: AvailableModel[]): AvailableModel[] {
  if (!pendingFlags.size) return rows;
  return rows.map(row => {
    const disabled = pendingFlags.get(JSON.stringify([row.owned_by, row.id]));
    return disabled === undefined ? row : { ...row, disabled };
  });
}

function mergeAccountModels(prev: AvailableModel[], alias: string, incoming: AvailableModel[]): AvailableModel[] {
  const filtered = prev.filter(m => m.owned_by !== alias);
  return [...filtered, ...incoming];
}

export const useModelsStore = create<ModelsState>((set, get) => ({
  availableModels: [],
  cachedAt: null,
  aliases: [],
  aggregateAliases: [],
  accounts: [],
  isLoading: false,
  streaming: false,
  perAccountMeta: {},
  routeDecisions: [],
  healthCache: null,
  queueCache: null,
  error: null,

  fetchModels: (force = false) => loadCatalog(force, false, set, get),
  streamModels: (force = false) => loadCatalog(force, true, set, get),
  refreshAccountModels: async (accountId, accountAlias) => {
    const owner = accountAlias ?? get().accounts.find(account => Number(account.id) === Number(accountId))?.alias;
    if (!owner) return;
    return loadCatalog(true, true, set, get, { accountId, owner });
  },

  fetchAliases: async () => {
    const sequence = summarySequence;
    set({ error: null });
    try {
      const res = await apiFetch('/api/models/aliases');
      if (!res.ok) throw new Error('Failed to fetch aliases');
      const data = await res.json();
      if (sequence !== summarySequence) return;
      set({ aliases: data });
    } catch (err: any) {
      if (sequence !== summarySequence) return;
      set({ error: err.message });
    }
  },

  fetchAggregateAliases: async () => {
    const sequence = summarySequence;
    try {
      const res = await apiFetch('/api/aggregate-aliases');
      if (!res.ok) throw new Error('Failed to fetch aggregate aliases');
      const data = await res.json();
      if (sequence !== summarySequence) return;
      set({ aggregateAliases: Array.isArray(data) ? data : [] });
    } catch (err: any) {
      if (sequence !== summarySequence) return;
      console.error('Failed to fetch aggregate aliases:', err.message);
    }
  },

  fetchAccounts: async () => {
    const sequence = summarySequence;
    const fresh = getFreshAccounts();
    if (fresh) {
      if (sequence === summarySequence) set({ accounts: fresh.map(modelAccount) });
      return;
    }
    try {
      const res = await apiFetch('/api/accounts');
      if (!res.ok) throw new Error('Failed to fetch accounts');
      const data = await res.json();
      if (sequence === summarySequence) set({ accounts: data.map(modelAccount) });
    } catch (err: any) {
      if (sequence === summarySequence) console.error('Failed to fetch accounts:', err.message);
    }
  },

  fetchSummary: async (signal?: AbortSignal) => {
    const current = ++summarySequence;
    const stale = () => signal?.aborted || current !== summarySequence;
    try {
      const res = await apiFetch('/api/models/summary?compact=true', { signal } as any);
      if (!res.ok) throw new Error(`summary ${res.status}`);
      const data = await res.json();
      if (stale()) return null;
      const accounts = Array.isArray(data.accounts) ? data.accounts.map((account: Account) => {
        const limits = data.accountLimits?.[String(account.id)];
        const safe = modelAccount(account);
        return limits ? { ...safe, limits_cache: limits.limits_cache, limits_cache_updated_at: limits.limits_cache_updated_at } : safe;
      }) : [];
      const health = Array.isArray(data.health) ? expandCompactHealthRows(data.health, data.accountLimits ?? {}) : [];
      set({
        routeDecisions: Array.isArray(data.route_decisions) ? data.route_decisions : [],
        aliases: Array.isArray(data.aliases) ? data.aliases : [],
        aggregateAliases: Array.isArray(data.aggregateAliases) ? data.aggregateAliases : [],
        accounts,
        healthCache: health,
        queueCache: data.queue ?? null,
      });
      return data;
    } catch (err: any) {
      if (stale() || err?.name === 'AbortError') return null;
      set({ routeDecisions: [] });
      console.error('fetchSummary failed, falling back to fan-out', err?.message);
      // fallback: old fan-out so an undeployed backend still works
      await Promise.allSettled([get().fetchAliases(), get().fetchAggregateAliases(), get().fetchAccounts()]);
      return null;
    }
  },

  addAlias: async (alias, targetModel, providerId, accountIds, preferredAccountId, confirm, firstByteTimeoutSecs, id) => {
    try {
      const body: any = { alias, target_model: targetModel, provider_id: providerId };
      // 编辑态必须带上这条别名自己的主键：后端靠「同名且不是自己」判同名占用，
      // 不带 id 就是创建语义 —— 改自己的 target/绑定 会被判成冲突。
      if (id != null) body.id = id;
      if (accountIds && accountIds.length > 0) {
        body.account_ids = accountIds;
      }
      if (preferredAccountId != null) {
        body.preferred_account_id = preferredAccountId;
      }
      if (confirm) body.confirm = true;
      body.first_byte_timeout_secs = firstByteTimeoutSecs ?? null;
      const res = await apiFetch('/api/models/aliases', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      if (!res.ok) {
        const data = await res.json();
        const err: any = new Error(data.error || 'Failed to add alias');
        err.code = data.code;
        err.conflict = data.conflict;
        err.status = res.status;
        // 同名占用：错误里要能看出被哪一条占用，否则用户只知道「名字不能用」
        err.existingId = data.existing_id;
        throw err;
      }
      // 覆盖聚合别名后聚合列表也会变化，须同步刷新
      await Promise.all([get().fetchAliases(), get().fetchAggregateAliases()]);
    } catch (err: any) {
      // 重名由编辑器就地提示，不是列表刷新失败。
      if (!(err.status === 409 && err.code === 'alias_name_taken')) {
        set({ error: err.message });
      }
      throw err;
    }
  },

  deleteAlias: async (id) => {
    try {
      const res = await apiFetch(`/api/models/aliases/${id}`, { method: 'DELETE' });
      if (!res.ok) throw new Error('Failed to delete alias');
      // 引用这条别名的聚合别名要重画：它们的候选来源没了（运行时会被跳过）
      await Promise.all([get().fetchAliases(), get().fetchAggregateAliases()]);
    } catch (err: any) {
      set({ error: err.message });
      throw err;
    }
  },

  saveAggregateAlias: async (alias, candidates, intervalSecs, confirm, firstByteTimeoutSecs, adaptive, id) => {
    try {
      const body: any = { alias, candidates, ...(id == null ? { create: true } : { id }), interval_secs: intervalSecs ?? 300, ...(confirm ? { confirm: true } : {}), ...(firstByteTimeoutSecs != null ? { first_byte_timeout_secs: firstByteTimeoutSecs } : {}), ...(adaptive ? { adaptive_split: adaptive.split, adaptive_max_spill_pct: adaptive.maxSpillPct } : {}) };
      const res = await apiFetch('/api/aggregate-aliases', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
      if (!res.ok) { const data = await res.json(); const err: any = new Error(data.error || 'Failed to save aggregate alias'); err.code = data.code; err.conflict = data.conflict; err.status = res.status; throw err; }
      // 别名候选展开成了什么、丢了哪些停用账户、协议不一致 —— 只有后端知道，
      // 不显示出来用户就只会问「为什么没走到那个候选」。
      const data = await res.json().catch(() => ({} as any));
      await Promise.all([get().fetchAggregateAliases(), get().fetchAliases()]);
      return Array.isArray(data.notes) ? data.notes : [];
    } catch (err: any) { set({ error: err.message }); throw err; }
  },

  setAggregateActive: async (id, active) => {
    try {
      const res = await apiFetch(`/api/aggregate-aliases/${id}/active`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ active }) });
      if (!res.ok) { const data = await res.json(); throw new Error(data.error || 'Failed to set active'); }
      await get().fetchAggregateAliases();
    } catch (err: any) { set({ error: err.message }); throw err; }
  },
  setAggregateLock: async (id, locked, active) => {
    try {
      const res = await apiFetch(`/api/aggregate-aliases/${id}/lock`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ locked, active }) });
      if (!res.ok) { const data = await res.json(); throw new Error(data.error || 'Failed to set lock'); }
      await get().fetchAggregateAliases();
    } catch (err: any) { set({ error: err.message }); throw err; }
  },

  setModelDisabled: async (accountId, model, disabled) => {
    try {
      const res = await apiFetch('/api/models/disabled', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ account_id: accountId, model, disabled }),
      });
      if (!res.ok) { const data = await res.json(); throw new Error(data.error || 'Failed to update model state'); }
      // A toggle is local to one owner. Never refresh every upstream for it.
      const owner = get().accounts.find(account => Number(account.id) === accountId)?.alias;
      if (!owner) return;
      if (streamAbort || accountModelRequests.size) pendingFlags.set(JSON.stringify([owner, model]), disabled);
      set(state => ({ availableModels: state.availableModels.map(row =>
        row.owned_by === owner && row.id === model ? { ...row, disabled } : row
      ) }));
    } catch (err: any) { set({ error: err.message }); throw err; }
  },

  deleteAggregateAlias: async (id) => {
    try {
      const res = await apiFetch(`/api/aggregate-aliases/${id}`, { method: 'DELETE' });
      if (!res.ok) throw new Error('Failed to delete aggregate alias');
      await get().fetchAggregateAliases();
    } catch (err: any) { set({ error: err.message }); throw err; }
  },

  testModel: async (modelId, providerId, accountId) => {
    try {
      const res = await apiFetch('/api/models/test', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ model: modelId, providerId, accountId }),
      });
      return await res.json();
    } catch (err: any) {
      return { success: false, error: err.message };
    }
  },

  startTestQueue: async (models, scope) => {
    try {
      const res = await apiFetch('/api/models/test-all', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ models, scope }),
      });
      return await res.json();
    } catch (err: any) {
      return { success: false, error: err.message };
    }
  },

  fetchTestQueueStatus: async () => {
    try {
      const res = await apiFetch('/api/models/test-queue/status');
      return await res.json();
    } catch (err: any) {
      return { isRunning: false, progress: 0, current: 0, total: 0 };
    }
  }
}));