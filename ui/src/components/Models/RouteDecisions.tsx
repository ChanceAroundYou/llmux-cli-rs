import React, { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { Activity, AlertTriangle, ArrowRight, Check, ChevronRight, Eye, Inbox } from 'lucide-react';
import { apiFetch } from '@/lib/api';
import { cn } from '@/lib/utils';
import { SERIES_COLORS } from '@/utils/thresholds';

export type RouteDecisionStrategy = 'direct' | 'fallback' | 'adaptive';
export type RouteDecisionMode = 'shadow' | 'live';
export type RouteDecisionReason =
  | 'quota_preference'
  | 'primary'
  | 'spill'
  | 'sticky_backup'
  | 'circuit_open'
  | 'concurrency_overflow'
  | 'half_open_trial'
  | 'first_token_escape'
  | 'failover'
  | 'recovery'
  | 'unavailable'
  | 'no_sample';

export interface RouteDecisionMetrics {
  ttft_ms?: number | null;
  tokens_per_sec?: number | null;
  /** Fraction in 0..1. */
  success_rate?: number | null;
  samples?: number | null;
}

export interface RouteDecisionCandidate {
  index: number;
  account_id?: number | null;
  account_alias?: string;
  model: string;
  /** Considered only in shadow evaluation. */
  shadow?: boolean;
  selected?: boolean;
  quota?: keyof typeof quotaLabels;
  blocked_by?: 'stale_source' | 'account_or_protocol' | 'cooldown' | 'unavailable';
  metrics?: RouteDecisionMetrics | null;
  /** Metric keys with no fresh samples; empty means complete. */
  missing_samples?: string[];
}

export type RouteDecisionGate =
  | 'same_target'
  | 'insufficient_samples'
  | 'low_gain'
  | 'qualified';

export interface RouteDecisionShadowStats {
  spills?: number | null;
  compared?: number | null;
  different?: number | null;
  qualified?: number | null;
  estimated_saved_ms?: number | null;
}

export interface RouteDecision {
  alias: string;
  strategy: RouteDecisionStrategy;
  mode: RouteDecisionMode;
  reason: RouteDecisionReason;
  reason_text?: string;
  active_index?: number | null;
  planned_index?: number | null;
  actual_index?: number | null;
  dispatch_status?: 'pending' | 'response' | 'stream_started' | 'stream_completed' | 'stream_failed' | 'stream_truncated' | 'stream_cancelled' | 'failed' | 'not_sent';
  selected_index?: number | null;
  candidates: RouteDecisionCandidate[];
  samples?: number | null;
  missing_samples?: string[];
  /** Cumulative shadow comparison counters since server start / config change. */
  shadow_stats?: RouteDecisionShadowStats | null;
  gate?: RouteDecisionGate | string | null;
  estimated_gain_ms?: number | null;
  original_index?: number | null;
  /** Epoch milliseconds. */
  observed_at?: number | null;
}

type Copy = {
  title: string;
  subtitle: string;
  count: (n: number) => string;
  emptyTitle: string;
  emptyBody: string;
  shadow: string;
  live: string;
  shadowOnly: string;
  strategy: Record<RouteDecisionStrategy, string>;
  reasons: Record<RouteDecisionReason, { label: string; description: string }>;
  unknownReason: string;
  candidates: string;
  metricHint: string;
  active: string;
  planned: string;
  selectedLive: string;
  selectedShadow: string;
  shadowCandidate: string;
  metric: Record<string, string>;
  noSample: string;
  missingSamples: string;
  noFreshSamples: string;
  decisionSamples: string;
  observedAt: string;
  serverDetail: string;
  candidateN: (n: number) => string;
  account: (id: number) => string;
  lowerIsBetter: string;
  higherIsBetter: string;
  shadowStats: string;
  shadowStatsHint: string;
  shadowStat: Record<'spills' | 'compared' | 'different' | 'qualified' | 'estimated_saved_ms', string>;
  gate: string;
  gates: Record<RouteDecisionGate, string>;
  gateThreshold: string;
  estimatedGain: string;
  originalPlan: (n: number) => string;
};

const COPY: Record<'zh' | 'en', Copy> = {
  zh: {
    title: '路由决策',
    subtitle: '影子模式仅给出建议；实际模式显示计划派发目标，不代表上游已成功响应。',
    count: n => `${n} 条`,
    emptyTitle: '暂无路由决策',
    emptyBody: '收到流量或评估样本后，这里会显示最新决策。',
    shadow: '影子',
    live: '实际',
    shadowOnly: '仅影子评估，不改变实际路由。',
    strategy: {
      direct: '直连',
      fallback: '故障转移',
      adaptive: '自适应分流',
    },
    reasons: {
      quota_preference: { label: '额度避让', description: '优先选择未确认耗尽的候选，已耗尽的候选保留兜底。' },
      primary: { label: '主候选', description: '主候选健康，按正常顺序处理。' },
      spill: { label: '性能分流', description: '旧版按比例分流，已由自适应调度替代。' },
      sticky_backup: { label: '会话粘性', description: '沿用该会话上次成交的备用候选，保持 KV 缓存命中。' },
      circuit_open: { label: '软断路避让', description: '主候选处于软断路冷却，流量避让至备用候选。' },
      concurrency_overflow: { label: '并发溢出', description: '主候选在途请求达到上限，本次分流至候选。' },
      half_open_trial: { label: '半开试水', description: '主候选冷却结束，由单个流式请求试水验证。' },
      first_token_escape: { label: '首帧超时', description: '流式首帧超过逃生预算，已停止重放。' },
      failover: { label: '故障切换', description: '当前候选不可用，计划切换到后续候选。' },
      recovery: { label: '已恢复', description: '主候选恢复，停止分流。' },
      unavailable: { label: '不可用', description: '没有可用候选，或配置来源已失效。' },
      no_sample: { label: '缺样本', description: '缺少足够的新鲜样本，暂不判断。' },
    },
    unknownReason: '其他原因',
    candidates: '候选指标',
    metricHint: 'TTFT 越低越好；tok/s 与成功率越高越好。',
    active: '当前主候选',
    planned: '计划派发',
    selectedLive: '计划选中',
    selectedShadow: '影子建议',
    shadowCandidate: '影子候选',
    metric: {
      ttft_ms: 'TTFT',
      tokens_per_sec: 'tok/s',
      success_rate: '成功率',
      samples: '样本',
    },
    noSample: '无样本',
    missingSamples: '缺样本',
    noFreshSamples: '无新鲜样本',
    decisionSamples: '本轮样本',
    observedAt: '观察时间',
    serverDetail: '服务端说明',
    candidateN: n => `候选 ${n}`,
    account: id => `账户 #${id}`,
    lowerIsBetter: '越低越好',
    higherIsBetter: '越高越好',
    shadowStats: '影子累计对照',
    shadowStatsHint: '内存统计，重启或改配置重置；估算基于 512 tokens，非实测。',
    shadowStat: {
      spills: '累计溢出',
      compared: '可对照',
      different: '建议不同',
      qualified: '符合条件',
      estimated_saved_ms: '累计估算节省',
    },
    gate: '当前门槛结论',
    gates: {
      same_target: '建议与原计划相同',
      insufficient_samples: '双侧样本不足',
      low_gain: '收益不足',
      qualified: '符合切换条件',
    },
    gateThreshold: '双侧近 10 分钟各至少 5 个完整样本，且估算节省 ≥ 10% 且 ≥ 250 ms。',
    estimatedGain: '本次估算节省',
    originalPlan: n => `原计划 #${n}`,
  },
  en: {
    title: 'Route decisions',
    subtitle: 'Shadow mode recommends a target. Live mode shows a planned dispatch, not a successful response.',
    count: n => (n === 1 ? '1 decision' : `${n} decisions`),
    emptyTitle: 'No route decisions yet',
    emptyBody: 'The latest decisions appear here after traffic or evaluation samples arrive.',
    shadow: 'Shadow',
    live: 'Live',
    shadowOnly: 'Observation only — live routing is unchanged.',
    strategy: {
      direct: 'Direct',
      fallback: 'Failover',
      adaptive: 'Adaptive spill',
    },
    reasons: {
      quota_preference: { label: 'Quota preference', description: 'Prefer candidates without confirmed exhaustion; keep depleted candidates as fallbacks.' },
      primary: { label: 'Primary', description: 'Primary candidate is healthy and handles traffic.' },
      spill: { label: 'Spill', description: 'Legacy percentage spill, replaced by adaptive routing.' },
      sticky_backup: { label: 'Session sticky', description: 'Reuses the backup that completed this session to keep KV cache warm.' },
      circuit_open: { label: 'Circuit cooldown', description: 'Primary is in soft-breaker cooldown; traffic goes to backups.' },
      concurrency_overflow: { label: 'Concurrency overflow', description: 'Primary in-flight limit reached; this request spilled to a backup.' },
      half_open_trial: { label: 'Half-open trial', description: 'Primary cooldown elapsed; a single streaming request is probing it.' },
      first_token_escape: { label: 'First-frame timeout', description: 'Streaming first frame exceeded the escape budget; replay stopped.' },
      failover: { label: 'Failover', description: 'Active candidate was unavailable; planned a fallback.' },
      recovery: { label: 'Recovery', description: 'Primary recovered; spill stopped.' },
      unavailable: { label: 'Unavailable', description: 'No eligible candidate, or its configured source is stale.' },
      no_sample: { label: 'No sample', description: 'Not enough fresh samples to decide yet.' },
    },
    unknownReason: 'Other reason',
    candidates: 'Candidate metrics',
    metricHint: 'TTFT lower is better; tok/s and success rate higher is better.',
    active: 'Active',
    planned: 'Planned',
    selectedLive: 'Selected in plan',
    selectedShadow: 'Shadow pick',
    shadowCandidate: 'Shadow candidate',
    metric: {
      ttft_ms: 'TTFT',
      tokens_per_sec: 'tok/s',
      success_rate: 'Success rate',
      samples: 'Samples',
    },
    noSample: 'No sample',
    missingSamples: 'Missing samples',
    noFreshSamples: 'No fresh samples',
    decisionSamples: 'Samples this round',
    observedAt: 'Observed',
    serverDetail: 'Server detail',
    candidateN: n => `Candidate ${n}`,
    account: id => `Account #${id}`,
    lowerIsBetter: 'lower is better',
    higherIsBetter: 'higher is better',
    shadowStats: 'Cumulative shadow comparison',
    shadowStatsHint: 'In-memory counters, reset on restart or config change; estimate assumes 512 tokens, not measured.',
    shadowStat: {
      spills: 'Spills',
      compared: 'Comparable',
      different: 'Different',
      qualified: 'Qualified',
      estimated_saved_ms: 'Est. saved',
    },
    gate: 'Current gate',
    gates: {
      same_target: 'Same as planned target',
      insufficient_samples: 'Insufficient samples on both sides',
      low_gain: 'Gain below threshold',
      qualified: 'Meets switch criteria',
    },
    gateThreshold: 'At least 5 complete samples per side in the last 10 minutes, and estimated savings ≥10% and ≥250 ms.',
    estimatedGain: 'Estimated gain',
    originalPlan: n => `Original plan #${n}`,
  },
};

const METRIC_KEYS = ['ttft_ms', 'tokens_per_sec', 'success_rate'] as const;
type MetricKey = typeof METRIC_KEYS[number];
type CandidateMetricKey = MetricKey | 'samples';

const isFiniteNumber = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value);

const formatTtft = (ms: number): string =>
  ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;

const formatTps = (value: number): string => `${value.toFixed(1)} tok/s`;

const formatSuccessRate = (rate: number): string =>
  `${Math.round(rate * 1000) / 10}%`;

const formatCount = (value: number): string => String(Math.round(value));

const formatDuration = (ms: number): string =>
  Math.abs(ms) < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(1)} s`;

const gateLabel = (gate: string, copy: Copy): string =>
  copy.gates[gate as RouteDecisionGate] ?? gate;

const finiteOr = (value: unknown, fallback = 0): number =>
  isFiniteNumber(value) ? value : fallback;

const metricKeyLabel = (key: string, copy: Copy): string => copy.metric[key] ?? key;

const strategyLabel = (strategy: string, copy: Copy): string =>
  copy.strategy[strategy as RouteDecisionStrategy] ?? strategy;

const reasonCopy = (reason: string, copy: Copy) =>
  copy.reasons[reason as RouteDecisionReason] ?? {
    label: reason || copy.unknownReason,
    description: '',
  };

function formatObservedAt(value: number, lang: string): string {
  try {
    return new Date(value).toLocaleString(lang.startsWith('zh') ? 'zh-CN' : 'en-US', {
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
    });
  } catch {
    return new Date(value).toISOString();
  }
}

function metricMissing(
  key: MetricKey,
  metrics: RouteDecisionMetrics,
  declaredMissing: Set<string>,
): boolean {
  return declaredMissing.has(key) || !isFiniteNumber(metrics[key]);
}

function declaredMissingSet(keys: string[] | undefined): Set<string> {
  return new Set(Array.isArray(keys) ? keys.filter(key => typeof key === 'string') : []);
}

function maxMetric(
  candidates: RouteDecisionCandidate[],
  key: MetricKey,
): number {
  let max = 0;
  for (const candidate of candidates) {
    const value = candidate.metrics?.[key];
    if (isFiniteNumber(value) && value > max) max = value;
  }
  return max;
}

function ModeBadge({ mode, copy }: { mode: string; copy: Copy }) {
  const shadow = mode === 'shadow';
  const live = mode === 'live';
  const label = shadow ? copy.shadow : live ? copy.live : mode;
  return (
    <span
      className={cn(
        'inline-flex shrink-0 items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium',
        shadow
          ? 'border-dashed border-muted-foreground/60 bg-muted/40 text-foreground'
          : live
            ? 'border-primary/40 bg-primary/10 text-foreground'
            : 'border-border bg-muted/30 text-foreground',
      )}
    >
      {shadow ? (
        <Eye size={12} aria-hidden="true" />
      ) : live ? (
        <Activity size={12} aria-hidden="true" />
      ) : (
        <AlertTriangle size={12} aria-hidden="true" />
      )}
      {label}
    </span>
  );
}

function SignalBadge({
  children,
  tone = 'neutral',
  dashed = false,
}: {
  children: React.ReactNode;
  tone?: 'neutral' | 'accent';
  dashed?: boolean;
}) {
  return (
    <span
      className={cn(
        'inline-flex shrink-0 items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium text-foreground',
        tone === 'accent'
          ? 'border-primary/50 bg-primary/10'
          : 'border-border bg-muted/30',
        dashed && 'border-dashed',
      )}
    >
      {children}
    </span>
  );
}

function MetricCell({
  label,
  hint,
  direction,
  valueText,
  missing,
  noSampleText,
  fillPct,
}: {
  label: string;
  hint: string;
  direction: 'down' | 'up' | null;
  valueText: string;
  missing: boolean;
  noSampleText: string;
  fillPct: number | null;
}) {
  return (
    <div className="min-w-0 rounded-md border border-border/70 bg-card px-2 py-1.5">
      <div className="flex items-center justify-between gap-1 text-[11px] text-muted-foreground">
        <span className="truncate">{label}</span>
        {direction && (
          <span className="shrink-0" title={hint} aria-label={hint}>
            {direction === 'down' ? '↓' : '↑'}
          </span>
        )}
      </div>
      <div className="mt-0.5 flex min-w-0 items-baseline justify-between gap-1">
        <span
          className={cn(
            'truncate text-sm font-medium tabular-nums',
            missing && 'text-muted-foreground',
          )}
        >
          {valueText}
        </span>
        {missing && (
          <span className="shrink-0 text-[10px] text-muted-foreground">{noSampleText}</span>
        )}
      </div>
      <span
        aria-hidden="true"
        className="mt-1 block h-1.5 w-full overflow-hidden rounded-full bg-muted"
      >
        {fillPct !== null && (
          <span
            className="block h-full rounded-full"
            style={{
              width: `${Math.max(0, Math.min(100, fillPct))}%`,
              backgroundColor: SERIES_COLORS[0],
            }}
          />
        )}
      </span>
    </div>
  );
}

type HistoryRow = Pick<RouteDecision, 'alias' | 'observed_at' | 'mode' | 'reason' | 'planned_index' | 'actual_index' | 'dispatch_status'>;

function dispatchLabel(d: HistoryRow, zh: boolean) {
  const index = isFiniteNumber(d.actual_index) ? `#${d.actual_index + 1}` : null;
  if (d.dispatch_status === 'pending') return zh ? '等待派发结果' : 'Awaiting dispatch result';
  if (d.dispatch_status === 'not_sent') return zh ? '未发送' : 'Not sent';
  if (!index) return '';
  switch (d.dispatch_status) {
    case 'response': return zh ? `实际响应 ${index}` : `Response from ${index}`;
    case 'stream_completed': return zh ? `流已完成 ${index}` : `Stream completed ${index}`;
    case 'stream_failed': return zh ? `上游失败 ${index}` : `Upstream failed ${index}`;
    case 'stream_truncated': return zh ? `流被截断 ${index}` : `Stream truncated ${index}`;
    case 'stream_cancelled': return zh ? `客户端取消 ${index}` : `Client cancelled ${index}`;
    case 'stream_started': return zh ? `开始转发流 ${index}` : `Stream started from ${index}`;
    case 'failed': return zh ? `最后尝试 ${index}（失败）` : `Last attempt ${index} (failed)`;
    default: return '';
  }
}

const quotaLabels = {
  unknown: ['额度未知', 'Quota unknown'],
  remaining: ['额度有剩余', 'Remaining quota'],
  model_exhausted: ['模型额度耗尽', 'Model quota exhausted'],
  account_exhausted: ['账户额度耗尽', 'Account quota exhausted'],
} as const;

const blockLabels = {
  stale_source: ['引用来源已失效', 'Stale reference'],
  account_or_protocol: ['账户或协议不可用', 'Account or protocol unavailable'],
  cooldown: ['请求冷却中', 'Request cooldown'],
  unavailable: ['不可用', 'Unavailable'],
} as const;

function DecisionHistory({ lang, copy }: { lang: string; copy: Copy }) {
  const zh = lang.startsWith('zh');
  const [open, setOpen] = React.useState(false);
  const [rows, setRows] = React.useState<HistoryRow[] | 'error' | null>(null);
  React.useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    const { signal } = controller;
    apiFetch('/api/models/route-history', { signal }).then(async res => {
      if (!res.ok) throw new Error(String(res.status));
      const data = await res.json();
      if (!signal.aborted) setRows(Array.isArray(data) ? data : 'error');
    }).catch(() => { if (!signal.aborted) setRows('error'); });
    return () => controller.abort();
  }, [open]);
  return <div className="px-3 py-2 text-xs">
    <button type="button" aria-expanded={open} className="underline" onClick={() => { setRows(null); setOpen(!open); }}>
      {zh ? '决策历史（最近 128 条）' : 'Decision history (latest 128)'}
    </button>
    {open && <div className="mt-2 max-h-72 overflow-auto" aria-live="polite">
      {rows === null ? (zh ? '加载中…' : 'Loading…') : rows === 'error' ? (zh ? '加载失败，请重新展开' : 'Load failed. Reopen to retry.') :
        !rows.length ? copy.emptyTitle : rows.map((row, i) => <div key={i} className="border-b py-1 break-words">
          {isFiniteNumber(row.observed_at) && formatObservedAt(row.observed_at, lang)} · <b>{row.alias}</b> · {row.mode === 'shadow' ? copy.shadow : copy.live} · {reasonCopy(row.reason, copy).label}
          {isFiniteNumber(row.planned_index) && ` · ${copy.planned} #${row.planned_index + 1}`} · {dispatchLabel(row, zh)}
        </div>)}
    </div>}
  </div>;
}

export function RouteDecisions({ decisions }: { decisions: RouteDecision[] }) {
  const { i18n } = useTranslation();
  const lang = (i18n.resolvedLanguage || i18n.language || '').toLowerCase();
  const copy = lang.startsWith('zh') ? COPY.zh : COPY.en;
  const headingId = useId();
  const list = Array.isArray(decisions) ? decisions : [];

  return (
    <details
      aria-labelledby={headingId}
      data-testid="route-decisions"
      className="group/route-decisions min-w-0 rounded-lg border border-border bg-card/40"
    >
      <summary className="flex min-h-11 cursor-pointer list-none items-start gap-2 rounded-lg px-3 py-2.5 outline-none transition-colors hover:bg-muted/20 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 [&::-webkit-details-marker]:hidden">
        <ChevronRight
          size={16}
          aria-hidden="true"
          className="mt-0.5 shrink-0 text-muted-foreground transition-transform group-open/route-decisions:rotate-90"
        />
        <div className="flex min-w-0 flex-1 flex-wrap items-end justify-between gap-2">
          <div className="min-w-0">
            <h3 id={headingId} className="text-sm font-semibold">
              {copy.title}
            </h3>
            <p className="mt-0.5 text-xs text-muted-foreground">{copy.subtitle}</p>
          </div>
          <span className="shrink-0 text-xs tabular-nums text-muted-foreground">
            {copy.count(list.length)}
          </span>
        </div>
      </summary>
      <DecisionHistory lang={lang} copy={copy} />

      <div className="min-w-0 space-y-3 border-t border-border px-3 py-3">
      {list.length === 0 ? (
        <div
          role="status"
          className="flex flex-col items-center gap-1 rounded-lg border border-dashed border-border bg-muted/20 px-4 py-6 text-center"
        >
          <Inbox size={20} aria-hidden="true" className="text-muted-foreground" />
          <p className="text-sm font-medium">{copy.emptyTitle}</p>
          <p className="text-xs text-muted-foreground">{copy.emptyBody}</p>
        </div>
      ) : (
        <ul className="space-y-2">
          {list.map((decision, decisionIndex) => {
            const candidates = Array.isArray(decision.candidates) ? decision.candidates : [];
            const activeIndex = isFiniteNumber(decision.active_index) ? decision.active_index : null;
            const outcome = dispatchLabel(decision, lang.startsWith('zh'));
            const selectedIndex = isFiniteNumber(decision.selected_index) ? decision.selected_index : null;
            const shadow = decision.mode === 'shadow';
            const reason = reasonCopy(decision.reason, copy);
            const decisionMissing = declaredMissingSet(decision.missing_samples);
            const decisionSamples = isFiniteNumber(decision.samples) ? decision.samples : null;
            const noMetrics = candidates.length > 0 && candidates.every(candidate => {
              const metrics = candidate.metrics ?? {};
              return (
                METRIC_KEYS.every(key => !isFiniteNumber(metrics[key])) &&
                (!isFiniteNumber(metrics.samples) || metrics.samples <= 0)
              );
            });
            const noFreshSamples =
              decision.reason === 'no_sample' ||
              decisionSamples === 0 ||
              (decisionSamples === null && noMetrics);

            const shadowStats =
              decision.shadow_stats && typeof decision.shadow_stats === 'object'
                ? decision.shadow_stats
                : null;
            const hasShadowStats =
              shadowStats !== null &&
              (
                [
                  'spills',
                  'compared',
                  'different',
                  'qualified',
                  'estimated_saved_ms',
                ] as const
              ).some(key => isFiniteNumber(shadowStats[key]));
            const gateText =
              typeof decision.gate === 'string' && decision.gate.length > 0
                ? gateLabel(decision.gate, copy)
                : null;
            const estimatedGain = isFiniteNumber(decision.estimated_gain_ms)
              ? decision.estimated_gain_ms
              : null;
            const originalIndex = isFiniteNumber(decision.original_index)
              ? decision.original_index
              : null;
            const hasGate =
              gateText !== null || estimatedGain !== null || originalIndex !== null;

            const selectedCandidate = candidates.find(candidate =>
              candidate.selected === true ||
              (selectedIndex !== null && candidate.index === selectedIndex),
            );

            const scales: Record<MetricKey, number> = {
              ttft_ms: maxMetric(candidates, 'ttft_ms'),
              tokens_per_sec: maxMetric(candidates, 'tokens_per_sec'),
              success_rate: 1,
            };

            return (
              <li key={`${decision.alias}-${decisionIndex}`} className="min-w-0">
                <details
                  className="group min-w-0 rounded-lg border border-border bg-card text-card-foreground"
                  data-mode={decision.mode}
                >
                  <summary className="flex min-h-11 cursor-pointer list-none items-start gap-2 rounded-lg px-3 py-2.5 outline-none transition-colors hover:bg-muted/20 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 [&::-webkit-details-marker]:hidden">
                    <ChevronRight
                      size={16}
                      aria-hidden="true"
                      className="mt-0.5 shrink-0 text-muted-foreground transition-transform group-open:rotate-90"
                    />
                    <span className="min-w-0 flex-1 space-y-1">
                      <span className="flex flex-wrap items-center gap-1.5">
                        <span className="max-w-full break-words text-sm font-semibold">
                          {decision.alias || '—'}
                        </span>
                        <ModeBadge mode={decision.mode} copy={copy} />
                        <SignalBadge>{reason.label}</SignalBadge>
                        <span className="inline-flex shrink-0 items-center rounded-full border border-border bg-background px-2 py-0.5 text-[11px] text-muted-foreground">
                          {strategyLabel(decision.strategy, copy)}
                        </span>
                      </span>
                      <span className="block break-words text-xs text-muted-foreground">
                        {reason.description}
                        {selectedCandidate?.model ? (
                          <>
                            {' '}
                            <ArrowRight size={11} aria-hidden="true" className="inline align-middle" />{' '}
                            <span className="font-medium text-foreground">
                              {selectedCandidate.model}
                            </span>
                          </>
                        ) : null}
                        {(outcome || (shadow && isFiniteNumber(decision.planned_index))) && (
                          <span className="block font-medium text-foreground">
                            {[
                              isFiniteNumber(decision.planned_index) && `${copy.planned} #${decision.planned_index + 1}`,
                              outcome,
                              shadow && selectedIndex !== null && `${copy.selectedShadow} #${selectedIndex + 1}`,
                            ].filter(Boolean).join(' · ')}
                          </span>
                        )}
                        {shadow ? <> · {copy.shadowOnly}</> : null}
                      </span>
                    </span>
                  </summary>

                  <div className="min-w-0 space-y-3 border-t border-border px-3 py-3">
                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                      {decisionSamples !== null && (
                        <span>
                          {copy.decisionSamples}:{' '}
                          <span className="tabular-nums text-foreground">{decisionSamples}</span>
                        </span>
                      )}
                      {isFiniteNumber(decision.observed_at) && (
                        <span>
                          {copy.observedAt}:{' '}
                          <time
                            dateTime={new Date(decision.observed_at).toISOString()}
                            className="tabular-nums text-foreground"
                          >
                            {formatObservedAt(decision.observed_at, lang)}
                          </time>
                        </span>
                      )}
                      {noFreshSamples && (
                        <span className="inline-flex items-center gap-1">
                          <AlertTriangle size={12} aria-hidden="true" />
                          {copy.noFreshSamples}
                        </span>
                      )}
                      {decisionMissing.size > 0 && (
                        <span className="inline-flex flex-wrap items-center gap-1">
                          <span>{copy.missingSamples}:</span>
                          {[...decisionMissing].map(key => (
                            <span
                              key={key}
                              className="rounded border border-border bg-muted/40 px-1.5 py-0.5 text-[11px] text-foreground"
                            >
                              {metricKeyLabel(key, copy)}
                            </span>
                          ))}
                        </span>
                      )}
                    </div>

                    {(hasShadowStats || hasGate) && (
                      <div
                        data-testid="route-decision-shadow-summary"
                        className="min-w-0 space-y-1 rounded-md border border-border bg-muted/20 px-2.5 py-2 text-xs"
                      >
                        {hasGate && (
                          <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                            <span className="font-medium">{copy.gate}:</span>
                            {gateText && (
                              <span
                                className={cn(
                                  'font-medium',
                                  decision.gate === 'qualified'
                                    ? 'text-primary'
                                    : 'text-foreground',
                                )}
                              >
                                {gateText}
                              </span>
                            )}
                            {estimatedGain !== null && (
                              <span className="text-muted-foreground">
                                {copy.estimatedGain}:{' '}
                                <span className="tabular-nums text-foreground">
                                  {formatDuration(estimatedGain)}
                                </span>
                              </span>
                            )}
                            {originalIndex !== null && (
                              <span className="text-muted-foreground">
                                {copy.originalPlan(originalIndex + 1)}
                              </span>
                            )}
                          </div>
                        )}
                        {hasGate && <p className="text-[11px] text-muted-foreground">{copy.gateThreshold}</p>}
                        {hasShadowStats && shadowStats && (
                          <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                            <span className="font-medium">{copy.shadowStats}:</span>
                            <span className="text-muted-foreground">
                              {copy.shadowStat.spills}{' '}
                              <span className="tabular-nums text-foreground">
                                {formatCount(finiteOr(shadowStats.spills))}
                              </span>
                            </span>
                            <span className="text-muted-foreground">
                              {copy.shadowStat.compared}{' '}
                              <span className="tabular-nums text-foreground">
                                {formatCount(finiteOr(shadowStats.compared))}
                              </span>
                            </span>
                            <span className="text-muted-foreground">
                              {copy.shadowStat.different}{' '}
                              <span className="tabular-nums text-foreground">
                                {formatCount(finiteOr(shadowStats.different))}
                              </span>
                            </span>
                            <span className="text-muted-foreground">
                              {copy.shadowStat.qualified}{' '}
                              <span className="tabular-nums text-foreground">
                                {formatCount(finiteOr(shadowStats.qualified))}
                              </span>
                            </span>
                            <span className="text-muted-foreground">
                              {copy.shadowStat.estimated_saved_ms}{' '}
                              <span className="tabular-nums text-foreground">
                                {formatDuration(finiteOr(shadowStats.estimated_saved_ms))}
                              </span>
                            </span>
                            <span className="text-[11px] text-muted-foreground">
                              {copy.shadowStatsHint}
                            </span>
                          </div>
                        )}
                      </div>
                    )}

                    {decision.reason_text && (
                      <div className="rounded-md border border-border bg-muted/20 px-2.5 py-2 text-xs">
                        <span className="font-medium">{copy.serverDetail}: </span>
                        <span className="break-words text-muted-foreground">{decision.reason_text}</span>
                      </div>
                    )}

                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-baseline justify-between gap-x-2 gap-y-0.5">
                        <h4 className="text-xs font-semibold">{copy.candidates}</h4>
                        <span className="text-[11px] text-muted-foreground">{copy.metricHint}</span>
                      </div>
                      {candidates.length === 0 ? (
                        <p className="text-xs text-muted-foreground">{copy.noSample}</p>
                      ) : (
                        <ul className="space-y-2">
                          {candidates.map((candidate, candidateIndex) => {
                            const metrics = candidate.metrics ?? {};
                            const declaredMissing = declaredMissingSet(candidate.missing_samples);
                            const candidateSelected =
                              candidate.selected === true ||
                              (selectedIndex !== null && candidate.index === selectedIndex);
                            const candidateActive =
                              activeIndex !== null && candidate.index === activeIndex;
                            const candidateShadow = candidate.shadow === true;
                            const quota = candidate.quota && quotaLabels[candidate.quota]?.[lang.startsWith('zh') ? 0 : 1];
                            const blocked = candidate.blocked_by && blockLabels[candidate.blocked_by]?.[lang.startsWith('zh') ? 0 : 1];

                            const missingKeys = new Set<string>(declaredMissing);
                            for (const key of METRIC_KEYS) {
                              if (metricMissing(key, metrics, declaredMissing)) missingKeys.add(key);
                            }
                            if (!isFiniteNumber(metrics.samples) || metrics.samples <= 0) {
                              missingKeys.add('samples');
                            }

                            const cells: Array<{
                              key: CandidateMetricKey;
                              value: number | null;
                              valueText: string;
                              fillPct: number | null;
                              hint: string;
                              direction: 'down' | 'up' | null;
                            }> = [
                              ...METRIC_KEYS.map(key => {
                                const raw = metrics[key];
                                const value = isFiniteNumber(raw) ? raw : null;
                                const valueText = value === null
                                  ? '—'
                                  : key === 'ttft_ms'
                                    ? formatTtft(value)
                                    : key === 'tokens_per_sec'
                                      ? formatTps(value)
                                      : formatSuccessRate(value);
                                const fillPct = value === null || scales[key] <= 0
                                  ? null
                                  : (value / scales[key]) * 100;
                                return {
                                  key,
                                  value,
                                  valueText,
                                  fillPct,
                                  hint: key === 'ttft_ms' ? copy.lowerIsBetter : copy.higherIsBetter,
                                  direction: key === 'ttft_ms' ? 'down' as const : 'up' as const,
                                };
                              }),
                              {
                                key: 'samples' as const,
                                value: isFiniteNumber(metrics.samples) && metrics.samples > 0
                                  ? metrics.samples
                                  : null,
                                valueText: isFiniteNumber(metrics.samples) && metrics.samples > 0
                                  ? formatCount(metrics.samples)
                                  : '—',
                                fillPct: null,
                                hint: '',
                                direction: null,
                              },
                            ];

                            return (
                              <li
                                key={`${candidate.index}-${candidate.model}-${candidateIndex}`}
                                className={cn(
                                  'min-w-0 rounded-md border p-2.5',
                                  candidateShadow
                                    ? 'border-dashed border-muted-foreground/50 bg-muted/15'
                                    : 'border-border bg-background/40',
                                  candidateSelected && 'ring-1 ring-primary/30',
                                )}
                              >
                                <div className="flex min-w-0 flex-wrap items-start justify-between gap-1.5">
                                  <div className="min-w-0 space-y-0.5">
                                    <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5">
                                      <span className="text-[11px] text-muted-foreground">
                                        {copy.candidateN(candidate.index + 1)}
                                      </span>
                                      <span className="break-words text-sm font-medium">
                                        {candidate.model || '—'}
                                      </span>
                                    </div>
                                    {(candidate.account_alias || isFiniteNumber(candidate.account_id)) && (
                                      <div className="break-words text-[11px] text-muted-foreground">
                                        {candidate.account_alias}
                                        {candidate.account_alias && isFiniteNumber(candidate.account_id) ? ' · ' : ''}
                                        {isFiniteNumber(candidate.account_id) ? copy.account(candidate.account_id) : ''}
                                      </div>
                                    )}
                                  </div>
                                  <div className="flex flex-wrap items-center gap-1">
                                    {quota && <SignalBadge>{quota}</SignalBadge>}
                                    {blocked && <SignalBadge>{blocked}</SignalBadge>}
                                    {candidateActive && (
                                      <SignalBadge>
                                        <Activity size={11} aria-hidden="true" />
                                        {copy.active}
                                      </SignalBadge>
                                    )}
                                    {candidateSelected && (
                                      <SignalBadge tone="accent">
                                        <Check size={11} aria-hidden="true" />
                                        {shadow ? copy.selectedShadow : copy.selectedLive}
                                      </SignalBadge>
                                    )}
                                    {candidateShadow && (
                                      <SignalBadge dashed>
                                        <Eye size={11} aria-hidden="true" />
                                        {copy.shadowCandidate}
                                      </SignalBadge>
                                    )}
                                  </div>
                                </div>

                                <div className="mt-2 grid grid-cols-2 gap-2 sm:grid-cols-4">
                                  {cells.map(cell => {
                                    const missing = missingKeys.has(cell.key) || cell.value === null;
                                    const label = metricKeyLabel(cell.key, copy);
                                    return (
                                      <MetricCell
                                        key={cell.key}
                                        label={label}
                                        hint={cell.hint}
                                        direction={cell.direction}
                                        valueText={cell.valueText}
                                        missing={missing}
                                        noSampleText={copy.noSample}
                                        fillPct={cell.value === null ? null : cell.fillPct}
                                      />
                                    );
                                  })}
                                </div>

                                {missingKeys.size > 0 && (
                                  <div className="mt-2 flex flex-wrap items-center gap-1 text-[11px] text-muted-foreground">
                                    <AlertTriangle size={12} aria-hidden="true" className="shrink-0" />
                                    <span>{copy.missingSamples}:</span>
                                    {[...missingKeys].map(key => (
                                      <span
                                        key={key}
                                        className="rounded border border-border bg-muted/40 px-1.5 py-0.5 text-foreground"
                                      >
                                        {metricKeyLabel(key, copy)}
                                      </span>
                                    ))}
                                  </div>
                                )}
                              </li>
                            );
                          })}
                        </ul>
                      )}
                    </div>
                  </div>
                </details>
              </li>
            );
          })}
        </ul>
      )}
      </div>
    </details>
  );
}
