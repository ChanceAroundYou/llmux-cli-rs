import React, { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ChevronDown, ChevronUp, Save, Trash2 } from 'lucide-react';
import { ConfirmDialog, Dialog } from '@/components/Modal';
import { cn } from '@/lib/utils';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import type {
  Account,
  AggregateAlias,
  AggregateCandidateInput,
  AvailableModel,
  ModelAlias,
} from '@/stores/models';
import {
  DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
  DOWNSTREAM_MODES,
  downstreamHintKey,
  downstreamLabelKey,
  fixedProtocolFor,
  normalizeMode,
  routeDraft,
  routeKindForStrategy,
  strategies,
  strategyForRoute,
  supports,
  type AggregateCandidateDraft,
  type AggregateDraft,
  type DownstreamMode,
  type OrdinaryDraft,
  type RouteDraft,
  type Strategy,
} from './routeStrategy';
import { RoutePreview, buildRoutePreview } from './RoutePreview';
import { resolveRouteLanguage, routeText, type RouteTextKey } from './routeEditorText';

export type OrdinaryRouteSeed = {
  kind: 'ordinary';
  editingId?: number | null;
  strategy?: Strategy;
  route?: ModelAlias;
  draft?: Partial<OrdinaryDraft>;
};

export type AggregateRouteSeed = {
  kind: 'aggregate';
  editingId?: number | null;
  strategy?: Strategy;
  route?: AggregateAlias;
  draft?: Partial<AggregateDraft>;
};

export type RouteEditorSeed = OrdinaryRouteSeed | AggregateRouteSeed;

export type RouteEditorProps = {
  seed: RouteEditorSeed;
  aliases: ModelAlias[];
  aggregateAliases: AggregateAlias[];
  accounts: Account[];
  models: AvailableModel[];
  editingAliasId?: number;
  editingAggregateId?: number;
  onClose: () => void;
  onSaved: (result: { kind: 'ordinary' | 'aggregate'; notes?: string[] }) => void;
  addAlias: (
    alias: string,
    targetModel: string,
    providerId?: string,
    accountIds?: number[],
    preferredAccountId?: number,
    confirm?: boolean,
    upstreamApi?: string,
    firstByteTimeoutSecs?: number | null,
    id?: number,
  ) => Promise<void>;
  saveAggregateAlias: (
    alias: string,
    candidates: AggregateCandidateInput[],
    intervalSecs?: number,
    confirm?: boolean,
    upstreamApi?: string,
    firstByteTimeoutSecs?: number | null,
    adaptive?: { split: boolean; maxSpillPct: number },
    id?: number,
  ) => Promise<string[]>;
};

export type OverwriteConfirm =
  | {
    kind: 'ordinary';
    alias: string;
    pending: {
      candidates: AggregateCandidateInput[];
      intervalSecs?: number;
      upstreamApi: string;
      firstByteTimeoutSecs: number | null;
      adaptive: { split: boolean; maxSpillPct: number };
      id?: number;
    };
  }
  | {
    kind: 'aggregate';
    alias: string;
    pending: {
      target: string;
      provider: string;
      selectedAccountIds: number[];
      preferredAccountId: number | null;
      downstreamMode: string;
      firstByteTimeoutSecs: number | null;
      id?: number;
    };
  };

export const isAliasRefRow = (c: AggregateCandidateDraft) => c.alias_ref != null || c.aggregate_ref != null;
export const isAggregateRefRow = (c: AggregateCandidateDraft) => c.aggregate_ref != null;

export function parseAccountIds(raw: string | null | undefined): number[] {
  if (!raw) return [];
  try {
    const ids = JSON.parse(raw);
    return Array.isArray(ids) ? ids.map(Number).filter(Number.isFinite) : [];
  } catch {
    return [];
  }
}

export function emptyOrdinaryDraft(alias = ''): OrdinaryDraft {
  return {
    id: null,
    alias,
    target: '',
    provider: '',
    selectedAccountIds: [],
    preferredAccountId: null,
    downstreamMode: 'default',
    firstByteTimeoutSecs: null,
  };
}

export function emptyAggregateDraft(alias = '', adaptiveSplit = false): AggregateDraft {
  return {
    id: null,
    alias,
    downstreamMode: 'default',
    candidates: [{ account_id: '', model: '' }],
    firstByteTimeoutSecs: '',
    adaptiveSplit,
    adaptiveMaxSpillPct: 50,
  };
}

export function ordinaryDraftFromRoute(route: ModelAlias): OrdinaryDraft {
  return {
    id: route.id ?? null,
    alias: route.alias,
    target: route.target_model,
    provider: route.provider_id || '',
    selectedAccountIds: parseAccountIds(route.account_ids),
    preferredAccountId: route.preferred_account_id ?? null,
    downstreamMode: normalizeMode((route as any).upstream_api),
    firstByteTimeoutSecs: route.first_byte_timeout_secs ?? null,
  };
}

export function aggregateDraftFromRoute(agg: AggregateAlias): AggregateDraft {
  const candidates = (agg.candidates || []).map((c: any) => ({
    account_id: c.account_id ?? '',
    model: c.model ?? '',
    ...(c.alias_ref != null ? { alias_ref: c.alias_ref } : {}),
    ...(c.aggregate_ref != null ? { aggregate_ref: c.aggregate_ref } : {}),
    ...(c.via_alias ? { via_alias: c.via_alias } : {}),
    ...(c.via_aggregate ? { via_aggregate: c.via_aggregate } : {}),
    ...(c.upstream_api ? { upstream_api: c.upstream_api } : {}),
    ...(c.first_byte_timeout_secs != null ? { first_byte_timeout_secs: c.first_byte_timeout_secs } : {}),
  }));
  return {
    id: agg.id ?? null,
    alias: agg.alias,
    downstreamMode: normalizeMode((agg as any).upstream_api),
    candidates: candidates.length ? candidates : [{ account_id: '', model: '' }],
    intervalSecs: (agg as any).interval_secs ?? undefined,
    firstByteTimeoutSecs: (agg as any).first_byte_timeout_secs ?? '',
    adaptiveSplit: !!(agg as any).adaptive_split,
    adaptiveMaxSpillPct: (agg as any).adaptive_max_spill_pct ?? 50,
  };
}

export function editorInitialStrategy(seed: RouteEditorSeed): Strategy {
  if (seed.strategy) return seed.strategy;
  if (seed.kind === 'ordinary') return 'direct';
  if (seed.route) return strategyForRoute('aggregate', !!seed.route.adaptive_split);
  return seed.draft?.adaptiveSplit ? 'adaptive' : 'fallback';
}

/// Serialize editor rows to the backend payload, preserving provenance markers and timeout.
export function buildAggregateCandidates(rows: AggregateCandidateDraft[]): AggregateCandidateInput[] {
  const candidates: AggregateCandidateInput[] = [];
  for (const c of rows) {
    if (isAliasRefRow(c)) {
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
  return candidates;
}

export function RouteEditor(props: RouteEditorProps) {
  const {
    seed, aliases = [], aggregateAliases = [], accounts = [], models = [],
    editingAliasId, editingAggregateId, onClose, onSaved, addAlias, saveAggregateAlias,
  } = props;
  const { t, i18n } = useTranslation();
  const lang = resolveRouteLanguage(i18n?.language);
  const tr = (key: RouteTextKey, vars?: Record<string, unknown>) => routeText(lang, key, vars);

  const [strategy, setStrategy] = useState<Strategy>(() => editorInitialStrategy(seed));
  const initialAlias = seed.route?.alias ?? seed.draft?.alias ?? '';
  const [alias, setAliasState] = useState(initialAlias);
  const [ordinary, setOrdinary] = useState<OrdinaryDraft>(() => {
    if (seed.kind === 'ordinary') {
      if (seed.route) return ordinaryDraftFromRoute(seed.route);
      return { ...emptyOrdinaryDraft(), ...(seed.draft || {}) };
    }
    return emptyOrdinaryDraft(initialAlias);
  });
  const [aggregate, setAggregate] = useState<AggregateDraft>(() => {
    const base = seed.kind === 'aggregate'
      ? (seed.route ? aggregateDraftFromRoute(seed.route) : { ...emptyAggregateDraft(), ...(seed.draft || {}) })
      : emptyAggregateDraft();
    return { ...base, adaptiveSplit: strategy === 'adaptive' };
  });
  const ordinaryId = editingAliasId ?? (seed.kind === 'ordinary' ? seed.editingId ?? seed.route?.id ?? null : null);
  const aggregateId = editingAggregateId ?? (seed.kind === 'aggregate' ? seed.editingId ?? seed.route?.id ?? null : null);

  const [modeNotice, setModeNotice] = useState<string | null>(null);
  const [saveNotice, setSaveNotice] = useState<string | null>(null);
  const [overwriteConfirm, setOverwriteConfirm] = useState<OverwriteConfirm | null>(null);
  const [targetFilter, setTargetFilter] = useState('');
  const [targetOpen, setTargetOpen] = useState(false);

  const accountById = useMemo(() => new Map(accounts.map(a => [Number(a.id), a])), [accounts]);
  const aliasByName = useMemo(() => new Map(aliases.map(a => [a.alias, a])), [aliases]);
  const aggregateByName = useMemo(() => new Map(aggregateAliases.map(g => [g.alias, g])), [aggregateAliases]);
  const activeAccounts = useMemo(() => accounts.filter(a => Number(a.is_active) === 1), [accounts]);
  const modelsByOwner = useMemo(() => {
    const map = new Map<string, AvailableModel[]>();
    for (const m of models) {
      const list = map.get(m.owned_by) ?? [];
      list.push(m);
      map.set(m.owned_by, list);
    }
    return map;
  }, [models]);
  const modelOwnersById = useMemo(() => {
    const map = new Map<string, Set<string>>();
    for (const m of models) {
      const owners = map.get(m.id) ?? new Set<string>();
      owners.add(m.owned_by);
      map.set(m.id, owners);
    }
    return map;
  }, [models]);

  const kind = routeKindForStrategy(strategy);
  const effectiveOrdinary = { ...ordinary, alias };
  const effectiveAggregate = { ...aggregate, alias };
  const selectedFixedProtocols = ordinary.selectedAccountIds.map(id => fixedProtocolFor(accountById.get(Number(id))));
  const aliasFixedProtocol = selectedFixedProtocols.length > 0 && selectedFixedProtocols.every(p => p === selectedFixedProtocols[0])
    ? selectedFixedProtocols[0] : null;
  const aliasDownstreamMode = aliasFixedProtocol ?? (ordinary.downstreamMode || 'default');

  const preview = useMemo(() => buildRoutePreview({
    strategy,
    alias,
    ordinary: effectiveOrdinary,
    aggregate: effectiveAggregate,
    aliases,
    aggregateAliases,
    accounts,
    models,
    editingOrdinaryId: ordinaryId,
    editingAggregateId: aggregateId,
    storedRoute: seed.kind === 'ordinary' && seed.route && ordinaryId != null
      ? { kind: 'ordinary', id: ordinaryId, alias: seed.route.alias }
      : seed.kind === 'aggregate' && seed.route && aggregateId != null
        ? { kind: 'aggregate', id: aggregateId, alias: seed.route.alias }
        : null,
  }), [strategy, alias, ordinary, aggregate, aliases, aggregateAliases, accounts, models, ordinaryId, aggregateId, seed]);

  const chooseStrategy = (next: Strategy) => {
    setStrategy(next);
    if (next !== 'direct') {
      setAggregate(prev => ({ ...prev, adaptiveSplit: next === 'adaptive' }));
    }
  };

  const setAlias = (value: string) => {
    setAliasState(value);
    setOrdinary(prev => ({ ...prev, alias: value }));
    setAggregate(prev => ({ ...prev, alias: value }));
  };

  const selectableAggregateRefs = useMemo(
    () => aggregateAliases.filter(a => a.alias !== alias.trim()),
    [aggregateAliases, alias],
  );
  const selectableAliasRefs = useMemo(
    () => aliases.filter(a => a.alias !== alias.trim()),
    [aliases, alias],
  );

  const aliasModeConflict = (aliasMode?: string | null) => {
    const aggMode = aggregate.downstreamMode;
    if (aggMode === 'default' || !aliasMode || aliasMode === 'default') return null;
    return aliasMode === aggMode ? null : tr('modeConflict', { candidate: aliasMode, aggregate: aggMode });
  };

  const handleAddAlias = async (e: React.FormEvent) => {
    e.preventDefault();
    try {
      if (aliasDownstreamMode !== 'default') {
        const unsupported = ordinary.selectedAccountIds.filter(id => {
          const acc = accountById.get(Number(id));
          return acc ? !supports(acc, aliasDownstreamMode) : true;
        });
        if (unsupported.length > 0) {
          setModeNotice(tr('unsupportedSelectedNotice', {
            count: unsupported.length,
            mode: t(downstreamLabelKey(aliasDownstreamMode)),
          }));
          return;
        }
      }
      await addAlias(
        alias,
        ordinary.target,
        ordinary.provider || undefined,
        ordinary.selectedAccountIds.length > 0 ? ordinary.selectedAccountIds : undefined,
        ordinary.preferredAccountId ?? undefined,
        undefined,
        aliasDownstreamMode,
        ordinary.firstByteTimeoutSecs,
        ordinaryId ?? undefined,
      );
      onSaved({ kind: 'ordinary' });
    } catch (err: any) {
      if (err?.status === 409 && err?.conflict === 'aggregate') {
        setOverwriteConfirm({
          kind: 'aggregate',
          alias,
          pending: {
            target: ordinary.target,
            provider: ordinary.provider,
            selectedAccountIds: [...ordinary.selectedAccountIds],
            preferredAccountId: ordinary.preferredAccountId,
            downstreamMode: aliasDownstreamMode,
            firstByteTimeoutSecs: ordinary.firstByteTimeoutSecs,
            id: ordinaryId ?? undefined,
          },
        });
        return;
      }
      if (err?.status === 409 && err?.code === 'alias_name_taken') {
        setModeNotice(tr('nameTakenNotice', {
          name: alias,
          existing: err.existingId != null ? tr('existingIdSuffix', { id: err.existingId }) : '',
        }));
        return;
      }
      if (err?.status === 409) {
        setModeNotice(err?.message || tr('unsupportedModeDefault', { mode: ordinary.downstreamMode }));
        return;
      }
      console.error(err);
    }
  };

  const handleSaveAggregate = async (e: React.FormEvent) => {
    e.preventDefault();
    const rows = aggregate.candidates;
    const candidates = buildAggregateCandidates(rows);
    if (!alias.trim() || candidates.length === 0) return;
    const broken = rows.filter(c => !isAliasRefRow(c) && (
      (c.via_alias && !aliasByName.has(c.via_alias))
      || (c.via_aggregate && !aggregateByName.has(c.via_aggregate))
    ));
    if (broken.length > 0) {
      setSaveNotice(tr('brokenSourcesNotice', {
        list: broken.map(c => tr('brokenSourceItem', {
          id: c.account_id,
          kind: c.via_aggregate ? tr('brokenSourceAggregate') : tr('brokenSourceAlias'),
          name: c.via_aggregate || c.via_alias,
        })).join(tr('listSeparator')),
      }));
      return;
    }
    const refMode = (c: AggregateCandidateDraft) => isAggregateRefRow(c)
      ? aggregateByName.get(c.aggregate_ref!)?.upstream_api
      : aliasByName.get(c.alias_ref!)?.upstream_api;
    const refLabel = (c: AggregateCandidateDraft) => isAggregateRefRow(c)
      ? tr('protocolClashRefAggregate', { name: c.aggregate_ref })
      : tr('protocolClashRefAlias', { name: c.alias_ref });
    const clash = rows.filter(c => aliasModeConflict(isAliasRefRow(c) ? refMode(c) : c.upstream_api));
    if (clash.length > 0) {
      setSaveNotice(tr('protocolClashNotice', {
        list: clash.map(c => isAliasRefRow(c)
          ? refLabel(c)
          : tr('protocolClashItem', { id: c.account_id, model: c.model })).join(tr('listSeparator')),
      }));
      return;
    }
    try {
      const timeout = aggregate.firstByteTimeoutSecs === '' ? null : Number(aggregate.firstByteTimeoutSecs);
      const notes = await saveAggregateAlias(
        alias.trim(),
        candidates,
        aggregate.intervalSecs,
        undefined,
        aggregate.downstreamMode || 'default',
        timeout,
        { split: aggregate.adaptiveSplit, maxSpillPct: aggregate.adaptiveMaxSpillPct },
        aggregateId ?? undefined,
      );
      onSaved({ kind: 'aggregate', notes });
    } catch (err: any) {
      if (err?.status === 409 && err?.conflict === 'ordinary') {
        setOverwriteConfirm({
          kind: 'ordinary',
          alias: alias.trim(),
          pending: {
            candidates,
            intervalSecs: aggregate.intervalSecs,
            upstreamApi: aggregate.downstreamMode || 'default',
            firstByteTimeoutSecs: aggregate.firstByteTimeoutSecs === '' ? null : Number(aggregate.firstByteTimeoutSecs),
            adaptive: { split: aggregate.adaptiveSplit, maxSpillPct: aggregate.adaptiveMaxSpillPct },
            id: aggregateId ?? undefined,
          },
        });
        return;
      }
      setSaveNotice(err?.message || tr('saveFailed'));
      console.error(err);
    }
  };

  const executeOverwrite = async () => {
    if (!overwriteConfirm) return;
    try {
      if (overwriteConfirm.kind === 'ordinary') {
        const pd = overwriteConfirm.pending;
        const notes = await saveAggregateAlias(
          overwriteConfirm.alias,
          pd.candidates,
          pd.intervalSecs,
          true,
          pd.upstreamApi,
          pd.firstByteTimeoutSecs,
          pd.adaptive,
          pd.id,
        );
        onSaved({ kind: 'aggregate', notes });
      } else {
        const pd = overwriteConfirm.pending;
        await addAlias(
          overwriteConfirm.alias,
          pd.target,
          pd.provider || undefined,
          pd.selectedAccountIds.length ? pd.selectedAccountIds : undefined,
          pd.preferredAccountId ?? undefined,
          true,
          pd.downstreamMode || 'default',
          pd.firstByteTimeoutSecs,
          pd.id,
        );
        onSaved({ kind: 'ordinary' });
      }
    } catch (err) {
      console.error('Failed to overwrite conflicting alias', err);
    } finally {
      setOverwriteConfirm(null);
    }
  };

  const targetQuery = targetFilter.toLowerCase();
  const targetOwners = ordinary.target ? modelOwnersById.get(ordinary.target) : undefined;
  const matchingAccounts = activeAccounts.filter(a => !targetOwners || targetOwners.has(a.alias));
  const otherAccounts = activeAccounts.filter(a => !matchingAccounts.some(m => Number(m.id) === Number(a.id)));
  const filteredBindings = matchingAccounts;

  const ordinaryPreviewDraft = { ...ordinary, alias };
  const aggregatePreviewDraft = { ...aggregate, alias };

  return (
    <>
      <Dialog
        isOpen
        onClose={onClose}
        title={ordinaryId != null || aggregateId != null
          ? t('models.editAlias')
          : kind === 'ordinary' ? t('models.createAlias') : t('models.aggregateAlias')}
        size="lg"
      >
        <div className="grid gap-4 lg:grid-cols-[minmax(0,1fr)_minmax(0,18rem)] lg:items-start">
          <form onSubmit={kind === 'ordinary' ? handleAddAlias : handleSaveAggregate} className="space-y-4 min-w-0">
            <div className="space-y-1.5">
              <label className="text-xs font-bold text-muted-foreground uppercase">{tr('strategyColumn')}</label>
              <div className="grid grid-cols-3 gap-1.5" role="radiogroup" aria-label={tr('strategyColumn')}>
                {strategies.map(s => (
                  <button
                    key={s}
                    type="button"
                    role="radio"
                    aria-checked={strategy === s}
                    title={t(`models.addMenu.${s}Hint`)}
                    onClick={() => chooseStrategy(s)}
                    className={`rounded-md border px-2 py-1.5 text-xs font-semibold transition-colors ${strategy === s ? 'border-primary bg-primary/10 text-primary' : 'border-input bg-background text-muted-foreground hover:bg-muted'}`}
                  >
                    {t(`models.addMenu.${s}`)}
                  </button>
                ))}
              </div>
            </div>

            <div className="space-y-1.5">
              <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.aliasName')}</label>
              <Input
                type="text"
                required
                value={alias}
                onChange={e => setAlias(e.target.value)}
                placeholder={t('models.aliasPlaceholder')}
              />
            </div>

            {kind === 'ordinary' ? (
              <div className="space-y-4">
                <div className="space-y-1.5">
                  <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.targetModel')}</label>
                  <div className="relative">
                    <Input
                      type="text"
                      value={ordinary.target
                        ? (ordinary.provider
                          ? `[${ordinary.provider}] ${ordinary.target}`
                          : (aggregateByName.has(ordinary.target) && !aliasByName.has(ordinary.target)
                            ? tr('targetAggregateLabel', { alias: ordinary.target })
                            : aliasByName.has(ordinary.target)
                              ? tr('targetAliasLabel', { alias: ordinary.target })
                              : ordinary.target))
                        : targetFilter}
                      onChange={e => {
                        setOrdinary({ ...ordinary, target: '', provider: '' });
                        setTargetFilter(e.target.value);
                        setTargetOpen(true);
                      }}
                      onFocus={e => { e.currentTarget.select(); setTargetFilter(''); setTargetOpen(true); }}
                      onBlur={() => setTimeout(() => setTargetOpen(false), 150)}
                      placeholder={ordinaryId != null && !ordinary.target ? '' : t('models.targetSearchPlaceholder')}
                      className="w-full h-10 cursor-pointer"
                    />
                    {targetOpen && (
                      <div className="absolute z-50 mt-1 max-h-64 w-full overflow-auto rounded-md border border-input bg-background shadow-lg">
                        {(() => {
                          const q = targetQuery;
                          const aliasItems = aliases
                            .filter(a => a.alias !== alias)
                            .filter(a => !q || a.alias.toLowerCase().includes(q));
                          const modelItems = models
                            .filter(m => !m.disabled)
                            .filter(m => !q || (m.owned_by + ' ' + m.id).toLowerCase().includes(q));
                          const pickedAliasNames = new Set(aliasItems.map(a => a.alias));
                          const aggregateItems = aggregateAliases
                            .filter(g => g.alias !== alias)
                            .filter(g => !pickedAliasNames.has(g.alias))
                            .filter(g => !q || g.alias.toLowerCase().includes(q));
                          const pickAlias = (name: string) => {
                            setModeNotice(null);
                            setOrdinary({ ...ordinary, target: name, provider: '', selectedAccountIds: [], preferredAccountId: null, downstreamMode: 'default' });
                            setTargetFilter('');
                            setTargetOpen(false);
                          };
                          const pickModel = (owner: string, id: string) => {
                            const owners = modelOwnersById.get(id);
                            const matchingAccounts = owners
                              ? activeAccounts.filter(a => owners.has(a.alias))
                              : [];
                            setModeNotice(null);
                            setOrdinary({
                              ...ordinary,
                              target: id,
                              provider: owner,
                              selectedAccountIds: matchingAccounts.map(a => a.id),
                              preferredAccountId: null,
                            });
                            setTargetFilter('');
                            setTargetOpen(false);
                          };
                          if (aliasItems.length === 0 && modelItems.length === 0 && aggregateItems.length === 0) {
                            return <div className="px-3 py-2 text-xs text-muted-foreground">{t('models.noModelsFound')}</div>;
                          }
                          return (
                            <>
                              {aliasItems.map(a => (
                                <button
                                  key={`alias-${a.id}`}
                                  type="button"
                                  onMouseDown={e => e.preventDefault()}
                                  onClick={() => pickAlias(a.alias)}
                                  className="block w-full px-3 py-1.5 text-left text-sm hover:bg-muted truncate"
                                >
                                  〔别名〕{a.alias} → {a.target_model}
                                </button>
                              ))}
                              {aggregateItems.map(g => (
                                <button
                                  key={`agg-${g.id}`}
                                  type="button"
                                  onMouseDown={e => e.preventDefault()}
                                  onClick={() => pickAlias(g.alias)}
                                  className="block w-full px-3 py-1.5 text-left text-sm hover:bg-muted truncate text-violet-600"
                                >
                                  〔聚合〕{g.alias} → {g.candidates.length} 个候选
                                </button>
                              ))}
                              {modelItems.map(mod => (
                                <button
                                  key={`model-${mod.owned_by}-${mod.id}`}
                                  type="button"
                                  onMouseDown={e => e.preventDefault()}
                                  onClick={() => pickModel(mod.owned_by, mod.id)}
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

                {ordinary.target && !ordinary.provider ? (
                  aggregateByName.has(ordinary.target) && !aliasByName.has(ordinary.target) ? (
                    <p className="rounded border border-violet-500/30 bg-violet-500/10 px-2 py-1.5 text-xs text-violet-600">
                      {tr('targetAggregateHint', {
                        alias: ordinary.target,
                        count: aggregateByName.get(ordinary.target)?.candidates.length ?? 0,
                        active: Number(aggregateByName.get(ordinary.target)?.active ?? 0) + 1,
                      })}
                    </p>
                  ) : (
                    <p className="rounded border border-primary/20 bg-primary/5 px-2 py-1.5 text-xs text-primary">
                      {t('models.aliasRedirectHint')}
                    </p>
                  )
                ) : ordinary.provider && ordinary.target ? (
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between">
                      <label className="text-xs font-bold text-muted-foreground uppercase">
                        {t('models.bindAccounts')}
                        {filteredBindings.length > 0 && (
                          <span className="ml-1 text-primary font-normal">({filteredBindings.length})</span>
                        )}
                      </label>
                      <div className="flex gap-1.5">
                        <Button
                          type="button" variant="outline" size="sm"
                          onClick={() => setOrdinary({ ...ordinary, selectedAccountIds: filteredBindings.map(a => a.id) })}
                        >
                          {t('models.selectAll')}
                        </Button>
                        <Button
                          type="button" variant="outline" size="sm"
                          onClick={() => setOrdinary({ ...ordinary, selectedAccountIds: [] })}
                        >
                          {t('models.deselectAll')}
                        </Button>
                      </div>
                    </div>
                    <p className="text-xs text-muted-foreground">{t('models.bindAccountsHint')}</p>
                    {filteredBindings.length === 0 && (
                      <p className="text-xs text-warning">{t('models.noAccountsForModel')}</p>
                    )}
                    {otherAccounts.length > 0 && (
                      <p className="text-xs text-muted-foreground/60">{t('models.otherAccountsHidden', { count: otherAccounts.length })}</p>
                    )}
                    <div className="max-h-36 space-y-1 overflow-y-auto rounded-lg border border-border bg-muted/30 p-2">
                      {filteredBindings.map(acc => {
                        const checked = ordinary.selectedAccountIds.includes(acc.id);
                        const unsupported = aliasDownstreamMode !== 'default' && !supports(acc, aliasDownstreamMode);
                        return (
                          <label key={acc.id} className={cn('flex items-center gap-2 rounded px-2 py-1 cursor-pointer text-sm', unsupported ? 'bg-destructive/5 ring-1 ring-destructive/30' : 'hover:bg-muted/50')}>
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={e => {
                                const nextSelected = e.target.checked
                                  ? [...ordinary.selectedAccountIds, acc.id]
                                  : ordinary.selectedAccountIds.filter(id => id !== acc.id);
                                const nextPreferred = ordinary.preferredAccountId != null && nextSelected.includes(ordinary.preferredAccountId)
                                  ? ordinary.preferredAccountId : null;
                                setOrdinary({ ...ordinary, selectedAccountIds: nextSelected, preferredAccountId: nextPreferred });
                              }}
                            />
                            <span className="truncate">[{acc.provider_id}] {acc.alias}</span>
                            {unsupported && (
                              <span className="ml-auto shrink-0 text-[10px] font-bold text-destructive">
                                {t('models.downstreamUnsupportedBadge', { mode: t(downstreamLabelKey(aliasDownstreamMode)) })}
                              </span>
                            )}
                          </label>
                        );
                      })}
                      {filteredBindings.length === 0 && (
                        <p className="p-2 text-xs text-muted-foreground">{t('accounts.noAccounts')}</p>
                      )}
                    </div>
                    {ordinary.selectedAccountIds.length > 0 && (
                      <div className="space-y-1.5 pt-1">
                        <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.preferredAccount')}</label>
                        <p className="text-xs text-muted-foreground">{t('models.preferredAccountHint')}</p>
                        <select
                          value={ordinary.preferredAccountId ?? ''}
                          onChange={e => setOrdinary({ ...ordinary, preferredAccountId: e.target.value ? Number(e.target.value) : null })}
                          className="w-full h-9 px-2 rounded-md border border-input bg-background text-sm"
                        >
                          <option value="">{t('models.preferredAccountAuto')}</option>
                          {filteredBindings
                            .filter(a => ordinary.selectedAccountIds.includes(a.id))
                            .map(a => (
                              <option key={a.id} value={a.id}>[{a.provider_id}] {a.alias}</option>
                            ))}
                        </select>
                      </div>
                    )}
                  </div>
                ) : null}

                <div className="space-y-1.5">
                  <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.firstByteTimeout')}</label>
                  <p className="text-xs text-muted-foreground">{t('models.firstByteTimeoutHint')}</p>
                  <Input
                    type="number" min={1} max={600}
                    value={ordinary.firstByteTimeoutSecs ?? ''}
                    onChange={e => setOrdinary({ ...ordinary, firstByteTimeoutSecs: e.target.value ? Number(e.target.value) : null })}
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
                      <p className="text-xs text-muted-foreground">{t(downstreamHintKey(aliasFixedProtocol))}</p>
                    </>
                  ) : (
                    <>
                      <select
                        value={ordinary.downstreamMode}
                        onChange={e => {
                          const nextMode = e.target.value;
                          const nextSelected = nextMode === 'default'
                            ? ordinary.selectedAccountIds
                            : ordinary.selectedAccountIds.filter(id => {
                              const acc = accountById.get(Number(id));
                              return acc ? supports(acc, nextMode) : false;
                            });
                          setModeNotice(null);
                          setOrdinary({ ...ordinary, downstreamMode: nextMode, selectedAccountIds: nextSelected });
                        }}
                        className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm"
                      >
                        {DOWNSTREAM_MODES.map(m => (
                          <option key={m} value={m}>{t(downstreamLabelKey(m))}</option>
                        ))}
                      </select>
                      <p className="text-xs text-muted-foreground">
                        {t(downstreamHintKey(ordinary.downstreamMode))}
                        {ordinary.downstreamMode !== 'default' && t('models.downstreamHintValidate')}
                      </p>
                    </>
                  )}
                </div>
                {modeNotice && (
                  <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1.5">{modeNotice}</p>
                )}
              </div>
            ) : (
              <div className="space-y-4">
                <p className="text-xs text-muted-foreground">{tr('aggregateRouteHint')}</p>
                <div className="space-y-1.5">
                  <div className="flex flex-wrap items-center justify-between gap-1.5">
                    <label className="text-xs font-bold text-muted-foreground uppercase">{tr('candidateList')}</label>
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Button
                        type="button" variant="outline" size="sm"
                        onClick={() => setAggregate({ ...aggregate, candidates: [...aggregate.candidates, { account_id: '', model: '' }] })}
                      >{tr('addCandidate')}</Button>
                      <Button
                        type="button" variant="outline" size="sm"
                        title={tr('addAliasRefTitle')}
                        onClick={() => setAggregate({ ...aggregate, candidates: [...aggregate.candidates, { account_id: '', model: '', alias_ref: '' }] })}
                      >{tr('addAliasRef')}</Button>
                      <Button
                        type="button" variant="outline" size="sm"
                        className="border-violet-500/50 text-violet-600 hover:bg-violet-500/10 hover:text-violet-600"
                        title={tr('addAggregateRefTitle')}
                        onClick={() => setAggregate({ ...aggregate, candidates: [...aggregate.candidates, { account_id: '', model: '', aggregate_ref: '' }] })}
                      >{tr('addAggregateRef')}</Button>
                    </div>
                  </div>
                  <p className="text-xs text-muted-foreground">{tr('candidatesHint')}</p>
                  <div className="space-y-2">
                    {aggregate.candidates.map((c, idx) => {
                      const aggregateRef = isAggregateRefRow(c);
                      const aliasRef = isAliasRefRow(c);
                      const ref = aliasRef
                        ? (aggregateRef ? aggregateByName.get(c.aggregate_ref!) : aliasByName.get(c.alias_ref!))
                        : undefined;
                      const boundCount = ref ? parseAccountIds((ref as any).account_ids).length : 0;
                      const staleViaAlias = !!c.via_alias && !aliasByName.has(c.via_alias);
                      const staleViaAgg = !!c.via_aggregate && !aggregateByName.has(c.via_aggregate);
                      return (
                        <div key={`candidate-row-${idx}`} className="space-y-1.5 rounded-md border border-border p-2">
                          <div className="flex flex-col gap-2 sm:flex-row sm:items-start">
                            <div className="flex-1 min-w-0 space-y-1.5">
                              {aliasRef ? (
                                <>
                                  {aggregateRef ? (
                                    <select
                                      value={c.aggregate_ref ?? ''}
                                      onChange={e => {
                                        const next = [...aggregate.candidates];
                                        next[idx] = { account_id: '', model: '', aggregate_ref: e.target.value };
                                        setAggregate({ ...aggregate, candidates: next });
                                      }}
                                      className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm"
                                    >
                                      <option value="">{tr('selectAggregateRef')}</option>
                                      {selectableAggregateRefs.map(a => (
                                        <option key={a.id} value={a.alias}>
                                          {tr('aggregateOption', { alias: a.alias, count: a.candidates.length, active: Number(a.active || 0) + 1 })}
                                        </option>
                                      ))}
                                      {c.aggregate_ref && !aggregateByName.has(c.aggregate_ref) && (
                                        <option value={c.aggregate_ref}>{tr('refAggregateOptionMissing', { alias: c.aggregate_ref })}</option>
                                      )}
                                    </select>
                                  ) : (
                                    <select
                                      value={c.alias_ref ?? ''}
                                      onChange={e => {
                                        const next = [...aggregate.candidates];
                                        next[idx] = { account_id: '', model: '', alias_ref: e.target.value };
                                        setAggregate({ ...aggregate, candidates: next });
                                      }}
                                      className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm"
                                    >
                                      <option value="">{tr('selectAliasRef')}</option>
                                      {selectableAliasRefs.map(a => (
                                        <option key={a.id} value={a.alias}>
                                          {tr('aliasOption', { alias: a.alias, target: a.target_model })}
                                        </option>
                                      ))}
                                      {c.alias_ref && !aliasByName.has(c.alias_ref) && (
                                        <option value={c.alias_ref}>{tr('refAliasOptionMissing', { alias: c.alias_ref })}</option>
                                      )}
                                    </select>
                                  )}
                                  {!ref && (c.aggregate_ref || c.alias_ref) && (
                                    <p className="text-xs text-destructive">
                                      {aggregateRef
                                        ? tr('aggregateRefMissing', { alias: c.aggregate_ref })
                                        : tr('aliasRefMissing', { alias: c.alias_ref })}
                                    </p>
                                  )}
                                  {ref && (
                                    <p className="text-xs text-muted-foreground">
                                      {aggregateRef
                                        ? tr('refFlatHint', { count: (ref as AggregateAlias).candidates.length, active: Number((ref as AggregateAlias).active || 0) + 1, alias: ref.alias })
                                        : tr('refExpandHint', { count: boundCount, secs: (ref as any).first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS })}
                                      <span className="pl-1">
                                        {aggregateRef ? tr('refFlatHintSuffix') : tr('refExpandHintSuffix')}
                                      </span>
                                    </p>
                                  )}
                                  {aliasRef && aliasModeConflict(ref?.upstream_api) && (
                                    <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">
                                      {aliasModeConflict(ref?.upstream_api)}
                                    </p>
                                  )}
                                  {aggregateRef && ref && ((ref as AggregateAlias).missing_alias_sources?.length || (ref as AggregateAlias).missing_aggregate_sources?.length) && (
                                    <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">
                                      {tr('aggregateRefStale', { alias: c.aggregate_ref })}
                                    </p>
                                  )}
                                </>
                              ) : (
                                <>
                                  <div className="flex flex-col gap-1.5 sm:flex-row sm:flex-wrap sm:items-center">
                                    <select
                                      value={c.account_id === '' ? '' : String(c.account_id)}
                                      onChange={e => {
                                        const next = [...aggregate.candidates];
                                        next[idx] = {
                                          ...next[idx],
                                          account_id: e.target.value ? Number(e.target.value) : '',
                                          via_alias: undefined,
                                          via_aggregate: undefined,
                                          upstream_api: undefined,
                                          first_byte_timeout_secs: undefined,
                                        };
                                        setAggregate({ ...aggregate, candidates: next });
                                      }}
                                      className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm sm:w-auto sm:flex-1"
                                    >
                                      <option value="">{tr('selectAccount')}</option>
                                      {activeAccounts.map(a => (
                                        <option key={a.id} value={a.id}>[{a.provider_id}] {a.alias}</option>
                                      ))}
                                    </select>
                                    <select
                                      value={c.model}
                                      disabled={c.account_id === ''}
                                      onChange={e => {
                                        const next = [...aggregate.candidates];
                                        next[idx] = {
                                          ...next[idx],
                                          model: e.target.value,
                                          via_alias: undefined,
                                          via_aggregate: undefined,
                                          upstream_api: undefined,
                                          first_byte_timeout_secs: undefined,
                                        };
                                        setAggregate({ ...aggregate, candidates: next });
                                      }}
                                      className="w-full min-w-0 h-8 px-2 rounded-md border border-input bg-background text-sm disabled:opacity-50 sm:w-auto sm:flex-1"
                                    >
                                      <option value="">{c.account_id === '' ? tr('selectAccountFirst') : tr('selectModel')}</option>
                                      {(() => {
                                        const accAlias = accountById.get(Number(c.account_id))?.alias;
                                        const ownerModels = accAlias ? (modelsByOwner.get(accAlias) ?? []) : [];
                                        const modelsForAccount = c.account_id ? ownerModels.filter(m => !m.disabled) : [];
                                        const inList = ownerModels.some(m => m.id === c.model);
                                        return (
                                          <>
                                            {modelsForAccount.map(m => (
                                              <option key={m.id} value={m.id}>{m.id}</option>
                                            ))}
                                            {c.model && !inList && (
                                              <option value={c.model}>{c.model}{tr('notInList')}</option>
                                            )}
                                            {c.account_id && modelsForAccount.length === 0 && !c.model && (
                                              <option value="">{tr('noModelsForAccount')}</option>
                                            )}
                                          </>
                                        );
                                      })()}
                                    </select>
                                  </div>
                                  {(staleViaAlias || staleViaAgg) && (
                                    <span className="inline-block shrink-0 text-[10px] px-1.5 py-0.5 rounded border text-destructive font-bold border-destructive/30 bg-destructive/10">
                                      {staleViaAgg
                                        ? tr('missingAggregateHint', { via: c.via_aggregate })
                                        : tr('missingAliasHint', { via: c.via_alias })}
                                    </span>
                                  )}
                                  {!staleViaAlias && !staleViaAgg && (c.via_alias || c.via_aggregate) && (
                                    <div className="flex flex-wrap items-center gap-1">
                                      {c.via_aggregate && (
                                        <span
                                          title={tr('fromAggregateHint', { via: c.via_aggregate })}
                                          className="shrink-0 text-[10px] px-1.5 py-0.5 rounded border text-violet-600 border-violet-500/40 bg-violet-500/10"
                                        >〔聚合〕{c.via_aggregate}</span>
                                      )}
                                      {c.via_alias && (
                                        <span
                                          title={tr('fromAliasHint', { via: c.via_alias })}
                                          className="shrink-0 text-[10px] px-1.5 py-0.5 rounded border text-primary border-primary/30 bg-primary/10"
                                        >〔别名〕{c.via_alias}</span>
                                      )}
                                      {c.first_byte_timeout_secs != null && (
                                        <span className="shrink-0 text-[10px] px-1.5 py-0.5 rounded border border-border bg-muted text-muted-foreground">
                                          {tr('timeoutFromSource', { secs: c.first_byte_timeout_secs })}
                                        </span>
                                      )}
                                    </div>
                                  )}
                                  {aliasModeConflict(c.upstream_api) && (
                                    <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">
                                      {aliasModeConflict(c.upstream_api)}
                                    </p>
                                  )}
                                  {aggregate.downstreamMode !== 'default' && c.account_id !== '' && (() => {
                                    const acc = accountById.get(Number(c.account_id));
                                    return acc && !supports(acc, aggregate.downstreamMode) ? (
                                      <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1">
                                        {t('models.accountUnsupportedMode', { mode: t(downstreamLabelKey(aggregate.downstreamMode)) })}
                                      </p>
                                    ) : null;
                                  })()}
                                </>
                              )}
                            </div>
                            <div className="flex shrink-0 flex-row flex-wrap justify-end gap-1 sm:flex-col">
                              <Button
                                type="button" variant="ghost" size="icon" className="h-7 w-7" disabled={idx === 0}
                                onClick={() => {
                                  const next = [...aggregate.candidates];
                                  const tmp = next[idx - 1]; next[idx - 1] = next[idx]; next[idx] = tmp;
                                  setAggregate({ ...aggregate, candidates: next });
                                }}
                              ><ChevronUp size={12} /></Button>
                              <Button
                                type="button" variant="ghost" size="icon" className="h-7 w-7" disabled={idx === aggregate.candidates.length - 1}
                                onClick={() => {
                                  const next = [...aggregate.candidates];
                                  const tmp = next[idx + 1]; next[idx + 1] = next[idx]; next[idx] = tmp;
                                  setAggregate({ ...aggregate, candidates: next });
                                }}
                              ><ChevronDown size={12} /></Button>
                              <Button
                                type="button" variant="ghost" size="icon" className="h-7 w-7 text-destructive"
                                disabled={aggregate.candidates.length <= 1}
                                onClick={() => {
                                  setAggregate({ ...aggregate, candidates: aggregate.candidates.filter((_, i) => i !== idx) });
                                }}
                              ><Trash2 size={12} /></Button>
                            </div>
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </div>

                {strategy === 'adaptive' && (
                  <div className="space-y-1.5 rounded-md border border-border p-2.5">
                    <label className="text-xs font-bold text-muted-foreground uppercase">{tr('adaptiveSplitLabel')}</label>
                    <p className="text-xs text-muted-foreground">{tr('adaptiveHint')}</p>
                    <div className="flex items-center gap-2">
                      <input
                        type="range" min={10} max={90} step={5}
                        value={aggregate.adaptiveMaxSpillPct}
                        onChange={e => setAggregate({ ...aggregate, adaptiveMaxSpillPct: Number(e.target.value) })}
                        className="flex-1 accent-primary"
                      />
                      <span className="text-xs font-mono w-10 text-right">{aggregate.adaptiveMaxSpillPct}%</span>
                    </div>
                  </div>
                )}

                <div className="space-y-1.5">
                  <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.firstByteTimeout')}</label>
                  <p className="text-xs text-muted-foreground">{t('models.firstByteTimeoutHint')}</p>
                  <Input
                    type="number" min={1} max={600}
                    value={aggregate.firstByteTimeoutSecs}
                    onChange={e => setAggregate({
                      ...aggregate,
                      firstByteTimeoutSecs: e.target.value === '' ? '' : Number(e.target.value),
                    })}
                    placeholder={t('models.firstByteTimeoutPlaceholder')}
                  />
                </div>

                <div className="space-y-1.5">
                  <label className="text-xs font-bold text-muted-foreground uppercase">{t('models.downstreamMode')}</label>
                  <select
                    value={aggregate.downstreamMode}
                    onChange={e => setAggregate({ ...aggregate, downstreamMode: e.target.value })}
                    className="w-full h-10 px-3 py-2 rounded-md border border-input bg-background text-sm"
                  >
                    {DOWNSTREAM_MODES.map(m => (
                      <option key={m} value={m}>{t(downstreamLabelKey(m))}</option>
                    ))}
                  </select>
                  <p className="text-xs text-muted-foreground">
                    {t(downstreamHintKey(aggregate.downstreamMode))}
                    {aggregate.downstreamMode !== 'default' && t('models.downstreamHintValidate')}
                  </p>
                </div>
                {saveNotice && (
                  <p className="text-xs text-destructive font-medium bg-destructive/10 border border-destructive/30 rounded px-2 py-1.5">{saveNotice}</p>
                )}
              </div>
            )}

            <div className="pt-4 flex gap-3">
              <Button type="button" variant="outline" onClick={onClose} className="flex-1">{t('common.cancel')}</Button>
              <Button type="submit" className="flex-1">
                <Save size={16} /> {ordinaryId != null || aggregateId != null ? t('common.update') : t('common.save')}
              </Button>
            </div>
          </form>

          <RoutePreview data={preview} language={i18n?.language} />
        </div>
      </Dialog>

      <ConfirmDialog
        isOpen={!!overwriteConfirm}
        onClose={() => setOverwriteConfirm(null)}
        onConfirm={executeOverwrite}
        title={overwriteConfirm?.kind === 'ordinary' ? tr('overwriteOrdinaryTitle') : tr('overwriteAggregateTitle')}
        description={overwriteConfirm?.kind === 'ordinary'
          ? tr('overwriteOrdinaryDesc', { alias: overwriteConfirm.alias })
          : overwriteConfirm?.kind === 'aggregate'
            ? tr('overwriteAggregateDesc', { alias: overwriteConfirm.alias })
            : ''}
        confirmText={tr('overwriteConfirmText')}
        variant="danger"
      />
    </>
  );
}

/// Seed helper used by AddMenu and AddMenu-style create flows.
export function seedFromDraft(draft: RouteDraft): RouteEditorSeed {
  return draft.kind === 'ordinary'
    ? { kind: 'ordinary', editingId: null, strategy: 'direct', draft: emptyOrdinaryDraft(draft.alias) }
    : {
      kind: 'aggregate',
      editingId: null,
      strategy: draft.adaptiveSplit ? 'adaptive' : 'fallback',
      draft: emptyAggregateDraft(draft.alias, draft.adaptiveSplit),
    };
}

export function seedFromModelAssignment(
  model: AvailableModel,
  accounts: Account[],
  models: AvailableModel[] = [],
): RouteEditorSeed {
  const owners = new Set<string>([model.owned_by]);
  for (const m of models) if (m.id === model.id) owners.add(m.owned_by);
  const ids = accounts
    .filter(a => Number(a.is_active) === 1 && owners.has(a.alias))
    .map(a => Number(a.id));
  return {
    kind: 'ordinary',
    editingId: null,
    strategy: 'direct',
    draft: {
      ...emptyOrdinaryDraft(''),
      target: model.id,
      provider: model.owned_by,
      selectedAccountIds: ids,
    },
  };
}

export default RouteEditor;
