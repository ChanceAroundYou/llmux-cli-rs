import React from 'react';
import { useTranslation } from 'react-i18next';
import type { Account, AggregateAlias, AvailableModel, ModelAlias } from '@/stores/models';
import { isRedirect } from './routeReferences';
import {
  DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
  fixedProtocolFor,
  normalizeMode,
  supports,
  type AggregateCandidateDraft,
  type AggregateDraft,
  type OrdinaryDraft,
  type StoredRoute,
  type Strategy,
} from './routeStrategy';
import { resolveRouteLanguage, routeText, type RouteTextKey } from './routeEditorText';

export type PreviewStatus = 'ok' | 'warn' | 'error' | 'info' | 'muted';
export type PreviewRow = {
  key: string;
  label: string;
  detail?: string;
  status: PreviewStatus;
  badges?: string[];
};
export type PreviewIssue = {
  level: 'error' | 'warning' | 'info';
  code: string;
  message: string;
  target?: string;
};
export type RoutePreviewData = {
  kind: 'ordinary' | 'aggregate';
  strategy: Strategy;
  mode: 'direct' | 'redirect' | 'missing' | 'failover' | 'adaptive';
  title: string;
  summary: string;
  path: string[];
  rows: PreviewRow[];
  issues: PreviewIssue[];
  references: string[];
  breakingReferences: string[];
  locked: boolean;
  activeIndex: number | null;
  pendingTarget: number | null;
  confirmCount: number;
  incomplete: boolean;
  nameConflict: 'same' | 'other' | null;
};

export type RoutePreviewInput = {
  strategy: Strategy;
  alias: string;
  ordinary: OrdinaryDraft;
  aggregate: AggregateDraft;
  aliases: ModelAlias[];
  aggregateAliases: AggregateAlias[];
  accounts: Account[];
  models: AvailableModel[];
  editingOrdinaryId?: number | null;
  editingAggregateId?: number | null;
  storedRoute?: StoredRoute | null;
};

type RefHit = { alias: string; kind: 'ordinary' | 'aggregate'; id: number };

function collectRefs(
  aliases: ModelAlias[],
  aggregateAliases: AggregateAlias[],
  kind: 'ordinary' | 'aggregate',
  name: string,
  exclude?: { kind: 'ordinary' | 'aggregate'; id?: number | null } | null,
): string[] {
  const hits: RefHit[] = [];
  const seen = new Set<string>();
  const add = (alias: string, refKind: 'ordinary' | 'aggregate', id: number) => {
    if (!alias || seen.has(alias)) return;
    seen.add(alias);
    hits.push({ alias, kind: refKind, id });
  };
  if (kind === 'ordinary' || !aliases.some(r => r.alias === name)) {
    for (const r of aliases) {
      if (r.target_model !== name || !isRedirect(r)) continue;
      if (exclude?.kind === 'ordinary' && exclude.id != null && r.id === exclude.id) continue;
      add(r.alias, 'ordinary', r.id);
    }
  }
  const key = kind === 'ordinary' ? 'via_alias' : 'via_aggregate';
  for (const g of aggregateAliases) {
    if (!(g.candidates || []).some(c => (c as any)[key] === name)) continue;
    if (exclude?.kind === 'aggregate' && exclude.id != null && g.id === exclude.id) continue;
    add(g.alias, 'aggregate', g.id);
  }
  return hits.map(h => h.alias);
}

function parseAccountIds(raw: string | null | undefined): number[] {
  if (!raw) return [];
  try {
    const ids = JSON.parse(raw);
    return Array.isArray(ids) ? ids.map(Number).filter(Number.isFinite) : [];
  } catch {
    return [];
  }
}

export function buildRoutePreview(input: RoutePreviewInput, language?: string | null): RoutePreviewData {
  const lang = resolveRouteLanguage(language);
  const t = (key: RouteTextKey, vars?: Record<string, string | number>) => routeText(lang, key, vars);
  const {
    strategy, alias, ordinary, aggregate, aliases = [], aggregateAliases = [],
    accounts = [], models = [], storedRoute,
  } = input;
  const kind: 'ordinary' | 'aggregate' = strategy === 'direct' ? 'ordinary' : 'aggregate';
  const name = alias.trim();
  const ordinaryById = new Map(aliases.map(r => [Number(r.id), r]));
  const aggregateById = new Map(aggregateAliases.map(g => [Number(g.id), g]));
  const aliasByName = new Map(aliases.map(r => [r.alias, r]));
  const aggregateByName = new Map(aggregateAliases.map(g => [g.alias, g]));
  const accountById = new Map(accounts.map(a => [Number(a.id), a]));
  const accountByAlias = new Map(accounts.map(a => [a.alias, a]));
  const modelsByOwner = new Map<string, AvailableModel[]>();
  for (const m of models) {
    const list = modelsByOwner.get(m.owned_by) ?? [];
    list.push(m);
    modelsByOwner.set(m.owned_by, list);
  }

  const rows: PreviewRow[] = [];
  const issues: PreviewIssue[] = [];
  const path: string[] = [];
  const addIssue = (level: PreviewIssue['level'], code: string, message: string, target?: string) => {
    if (issues.some(i => i.code === code && i.message === message && i.target === target)) return;
    issues.push({ level, code, message, target });
  };

  const activeEditId = kind === 'ordinary' ? input.editingOrdinaryId : input.editingAggregateId;
  const excludeSelf = activeEditId != null ? { kind, id: activeEditId } : null;
  const references = name ? collectRefs(aliases, aggregateAliases, kind, name, excludeSelf) : [];
  let breakingReferences: string[] = [];
  if (storedRoute && storedRoute.alias) {
    const storedExclude = storedRoute.id != null ? { kind: storedRoute.kind, id: storedRoute.id } : null;
    const storedRefs = collectRefs(aliases, aggregateAliases, storedRoute.kind, storedRoute.alias, storedExclude);
    if (storedRoute.alias !== name || storedRoute.kind !== kind) {
      breakingReferences = storedRefs;
    }
  }

  // Same-type name occupancy is a hard 409; cross-type occupancy is an explicit confirm flow.
  let nameConflict: 'same' | 'other' | null = null;
  if (name) {
    if (kind === 'ordinary') {
      const same = aliases.find(r => r.alias === name && !(input.editingOrdinaryId != null && Number(r.id) === Number(input.editingOrdinaryId)));
      if (same) nameConflict = 'same';
      else if (aggregateByName.has(name)) nameConflict = 'other';
    } else {
      const same = aggregateAliases.find(g => g.alias === name && !(input.editingAggregateId != null && Number(g.id) === Number(input.editingAggregateId)));
      if (same) nameConflict = 'same';
      else if (aliasByName.has(name)) nameConflict = 'other';
    }
  }
  if (!name) addIssue('error', 'aliasRequired', t('aliasRequired'));
  if (nameConflict === 'same') {
    addIssue('error', 'nameTakenSame', t('saveNameOccupiedSame', { name, kind: kind === 'ordinary' ? t('ordinary') : t('aggregate') }), name);
  } else if (nameConflict === 'other') {
    addIssue('warning', 'nameTakenOther', t('saveNameOccupiedOther', { name, kind: kind === 'ordinary' ? t('aggregate') : t('ordinary') }), name);
  }
  if (storedRoute && storedRoute.kind !== kind) {
    addIssue(
      'warning', 'crossType',
      t('crossTypeNote', {
        next: kind === 'ordinary' ? t('ordinary') : t('aggregate'),
        previous: storedRoute.kind === 'ordinary' ? t('ordinary') : t('aggregate'),
      }),
    );
  }
  if (breakingReferences.length > 0) {
    const changedName = storedRoute && storedRoute.alias !== name;
    addIssue(
      'warning', changedName ? 'breakingReferences' : 'breakingTypeReferences',
      changedName
        ? t('breakingReferences', { name, names: breakingReferences.join(', ') })
        : t('breakingReferencesType', { names: breakingReferences.join(', ') }),
      storedRoute?.alias,
    );
  }

  let summary = '';
  let mode: RoutePreviewData['mode'] = 'missing';
  let incomplete = false;
  let locked = false;
  let activeIndex: number | null = null;
  let pendingTarget: number | null = null;
  let confirmCount = 0;

  const checkAccountRow = (
    acc: Account | undefined,
    owner: string,
    modelName: string,
    modeForSupport: string,
    keyPrefix: string,
  ): PreviewRow => {
    if (!acc) {
      const id = owner;
      const msg = t('accountMissing', { id });
      addIssue('error', 'accountMissing', msg, id);
      return { key: keyPrefix, label: msg, status: 'error' };
    }
    const badges: string[] = [];
    let status: PreviewStatus = 'ok';
    let detail = `${acc.alias}${modelName ? ` · ${modelName}` : ''}`;
    if (Number(acc.is_active) !== 1) {
      status = 'warn';
      badges.push(t('accountInactive', { name: acc.alias }));
      addIssue('warning', 'accountInactive', t('accountInactive', { name: acc.alias }), acc.alias);
    }
    if (modeForSupport !== 'default' && !supports(acc, modeForSupport)) {
      status = 'error';
      const msg = t('accountUnsupported', { name: acc.alias, mode: modeForSupport });
      badges.push(msg);
      addIssue('error', 'accountUnsupported', msg, acc.alias);
    }
    if (modelName) {
      const ownerModels = modelsByOwner.get(acc.alias) ?? [];
      const found = ownerModels.find(m => m.id === modelName);
      if (ownerModels.length > 0 && !found) {
        status = status === 'error' ? status : 'warn';
        badges.push(t('modelMissing', { model: modelName, provider: acc.alias }));
        addIssue('warning', 'modelMissing', t('modelMissing', { model: modelName, provider: acc.alias }), modelName);
      } else if (found?.disabled) {
        status = status === 'error' ? status : 'warn';
        badges.push(t('modelDisabled', { model: modelName }));
        addIssue('warning', 'modelDisabled', t('modelDisabled', { model: modelName }), modelName);
      }
    }
    void detail;
    return { key: keyPrefix, label: acc.alias, detail, status, badges };
  };

  const evaluateAggregate = (
    candidates: AggregateCandidateDraft[],
    aggModeRaw: string,
    opts: { seededActive?: number | null; lockedFlag?: boolean; pending?: number | null; confirm?: number; storedMissingAlias?: string[]; storedMissingAggregate?: string[] } = {},
  ) => {
    const aggMode = aggModeRaw || 'default';
    const lockedHere = !!opts.lockedFlag;
    if (lockedHere) locked = true;
    if (opts.seededActive != null) {
      activeIndex = Math.max(0, Math.min(opts.seededActive, Math.max(0, candidates.length - 1)));
    }
    if (opts.pending != null) pendingTarget = opts.pending;
    if (opts.confirm != null) confirmCount = opts.confirm;
    for (const via of opts.storedMissingAlias ?? []) {
      addIssue('warning', 'staleAliasSource', t('viaAliasMissing', { via }), via);
      rows.push({ key: `stale-alias-${via}`, label: t('viaAliasMissing', { via }), status: 'warn' });
    }
    for (const via of opts.storedMissingAggregate ?? []) {
      addIssue('warning', 'staleAggregateSource', t('viaAggregateMissing', { via }), via);
      rows.push({ key: `stale-aggregate-${via}`, label: t('viaAggregateMissing', { via }), status: 'warn' });
    }

    const nonBlank = candidates.filter(c => {
      if (c.alias_ref != null || c.aggregate_ref != null) {
        return !!(c.aggregate_ref != null ? c.aggregate_ref : c.alias_ref);
      }
      return c.account_id !== '' && !!c.model;
    });
    if (nonBlank.length === 0) {
      incomplete = true;
      addIssue('error', 'mustAddCandidate', t('mustAddCandidate'));
    }

    candidates.forEach((c, idx) => {
      const key = `candidate-${idx}`;
      const isRef = c.alias_ref != null || c.aggregate_ref != null;
      const badges: string[] = [];
      if (activeIndex != null) {
        if (lockedHere && idx === activeIndex) badges.push(t('lockedAt', { index: idx + 1 }));
        else if (idx === activeIndex) badges.push(t('activeCandidate', { index: idx + 1 }));
      }
      if (idx === 0 && !nonBlank.length) badges.push(t('statusMuted'));

      if (isRef) {
        const isAggregateRef = c.aggregate_ref != null;
        const refName = (isAggregateRef ? c.aggregate_ref : c.alias_ref) || '';
        if (!refName) {
          rows.push({
            key, label: isAggregateRef ? t('selectAggregateRef') : t('selectAliasRef'),
            status: 'muted', badges,
          });
          return;
        }
        if (isAggregateRef) {
          if (c.aggregate_ref === name) {
            incomplete = true;
            addIssue('error', 'selfReference', t('selfReference'), name);
            rows.push({ key, label: `〔聚合〕${refName}`, status: 'error', badges: [...badges, t('selfReference')] });
            return;
          }
          const ref = aggregateByName.get(refName);
          if (!ref) {
            incomplete = true;
            const msg = t('aggregateRefMissing', { alias: refName });
            addIssue('error', 'aggregateRefMissing', msg, refName);
            rows.push({ key, label: `〔聚合〕${refName}`, detail: msg, status: 'error', badges });
            return;
          }
          const refBadges = [...badges];
          let status: PreviewStatus = 'ok';
          const refMissingAlias = (ref.missing_alias_sources || []).length > 0
            || (ref.candidates || []).some((rc: any) => rc.via_alias && !aliasByName.has(rc.via_alias));
          const refMissingAggregate = (ref.missing_aggregate_sources || []).length > 0
            || (ref.candidates || []).some((rc: any) => rc.via_aggregate && !aggregateByName.has(rc.via_aggregate));
          if (refMissingAlias || refMissingAggregate) {
            status = 'warn';
            refBadges.push(t('aggregateRefStale', { alias: refName }));
            addIssue('warning', 'aggregateRefStale', t('aggregateRefStale', { alias: refName }), refName);
          }
          if (aggMode !== 'default' && ref.upstream_api && ref.upstream_api !== 'default' && ref.upstream_api !== aggMode) {
            status = 'error';
            const msg = t('modeConflict', { candidate: ref.upstream_api, aggregate: aggMode });
            addIssue('error', 'modeConflict', msg, refName);
            refBadges.push(msg);
          }
          const refTimeout = ref.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS;
          rows.push({
            key, label: `〔聚合〕${refName}`,
            detail: t('aggregateRefSummary', { count: ref.candidates.length, active: Number(ref.active || 0) + 1, secs: refTimeout }),
            status, badges: refBadges,
          });
          return;
        }
        if (c.alias_ref === name) {
          incomplete = true;
          addIssue('error', 'selfReference', t('selfReference'), name);
          rows.push({ key, label: `〔别名〕${refName}`, status: 'error', badges: [...badges, t('selfReference')] });
          return;
        }
        const ref = aliasByName.get(refName);
        if (!ref) {
          incomplete = true;
          const msg = t('aliasRefMissing', { alias: refName });
          addIssue('error', 'aliasRefMissing', msg, refName);
          rows.push({ key, label: `〔别名〕${refName}`, detail: msg, status: 'error', badges });
          return;
        }
        const refBadges = [...badges];
        let status: PreviewStatus = 'ok';
        if (aggMode !== 'default' && ref.upstream_api && ref.upstream_api !== 'default' && ref.upstream_api !== aggMode) {
          status = 'error';
          const msg = t('modeConflict', { candidate: ref.upstream_api, aggregate: aggMode });
          addIssue('error', 'modeConflict', msg, refName);
          refBadges.push(msg);
        }
        const boundCount = parseAccountIds(ref.account_ids).length;
        const refTimeout = ref.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS;
        rows.push({
          key, label: `〔别名〕${refName}`,
          detail: `${ref.target_model} · ${t('aliasRefSummary', { count: boundCount, secs: refTimeout })}`,
          status, badges: refBadges,
        });
        return;
      }

      if (c.account_id === '' && !c.model) {
        rows.push({ key, label: t('candidateIncomplete'), status: 'muted', badges });
        return;
      }
      if (c.account_id === '' || !c.model) {
        incomplete = true;
        addIssue('warning', 'candidateIncomplete', t('candidateIncomplete'));
        rows.push({ key, label: t('candidateIncomplete'), status: 'muted', badges });
        return;
      }
      const acc = accountById.get(Number(c.account_id));
      const badgeList = [...badges];
      let status: PreviewStatus = 'ok';
      let detail = '';
      if (!acc) {
        const msg = t('accountMissing', { id: c.account_id });
        addIssue('error', 'accountMissing', msg, String(c.account_id));
        rows.push({ key, label: msg, detail: c.model, status: 'error', badges: badgeList });
        return;
      }
      detail = `${acc.alias} · ${c.model}`;
      if (Number(acc.is_active) !== 1) {
        status = 'warn';
        badgeList.push(t('accountInactive', { name: acc.alias }));
        addIssue('warning', 'accountInactive', t('accountInactive', { name: acc.alias }), acc.alias);
      }
      if (aggMode !== 'default' && !supports(acc, aggMode)) {
        status = 'error';
        const msg = t('accountUnsupported', { name: acc.alias, mode: aggMode });
        badgeList.push(msg);
        addIssue('error', 'accountUnsupported', msg, acc.alias);
      }
      const ownerModels = modelsByOwner.get(acc.alias) ?? [];
      const found = ownerModels.find(m => m.id === c.model);
      if (ownerModels.length > 0 && !found) {
        status = status === 'error' ? status : 'warn';
        badgeList.push(t('modelMissing', { model: c.model, provider: acc.alias }));
        addIssue('warning', 'modelMissing', t('modelMissing', { model: c.model, provider: acc.alias }), c.model);
      } else if (found?.disabled) {
        status = status === 'error' ? status : 'warn';
        badgeList.push(t('modelDisabled', { model: c.model }));
        addIssue('warning', 'modelDisabled', t('modelDisabled', { model: c.model }), c.model);
      }
      if (c.upstream_api && aggMode !== 'default' && c.upstream_api !== 'default' && c.upstream_api !== aggMode) {
        status = 'error';
        const msg = t('modeConflict', { candidate: c.upstream_api, aggregate: aggMode });
        badgeList.push(msg);
        addIssue('error', 'modeConflict', msg, c.via_alias || c.via_aggregate || undefined);
      }
      if (c.via_alias) {
        if (!aliasByName.has(c.via_alias)) {
          status = 'error';
          const msg = t('viaAliasMissing', { via: c.via_alias });
          badgeList.push(msg);
          addIssue('error', 'viaAliasMissing', msg, c.via_alias);
        } else {
          badgeList.push(t('viaAliasBadge', { via: c.via_alias }));
        }
      }
      if (c.via_aggregate) {
        if (!aggregateByName.has(c.via_aggregate)) {
          status = 'error';
          const msg = t('viaAggregateMissing', { via: c.via_aggregate });
          badgeList.push(msg);
          addIssue('error', 'viaAggregateMissing', msg, c.via_aggregate);
        } else {
          badgeList.push(t('viaAggregateBadge', { via: c.via_aggregate }));
        }
      }
      const effectiveTimeout = c.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS;
      if (c.first_byte_timeout_secs != null) {
        badgeList.push(t('timeoutBadge', { secs: effectiveTimeout }));
      }
      rows.push({ key, label: `#${idx + 1}`, detail, status, badges: badgeList });
    });
  };

  if (kind === 'ordinary') {
    const draft = ordinary;
    const selectedIds = draft.selectedAccountIds || [];
    const selectedAccounts = selectedIds.map(id => accountById.get(Number(id)));
    const fixedProtocols = selectedIds.map(id => fixedProtocolFor(accountById.get(Number(id))));
    const fixedProtocol = fixedProtocols.length > 0 && fixedProtocols.every(p => p === fixedProtocols[0])
      ? fixedProtocols[0] : null;
    const storedOrdinary = input.editingOrdinaryId != null ? ordinaryById.get(Number(input.editingOrdinaryId)) : undefined;
    const emissionProvider = draft.provider || '';
    // Same rule as routeReferences::isRedirect: bound account_ids make this a
    // direct route even when provider_id is null/empty (legacy primary rows).
    const boundDirect = selectedIds.length > 0;
    const directRoute = !!emissionProvider || boundDirect;

    if (!draft.target.trim()) {
      mode = 'missing';
      incomplete = true;
      addIssue('error', 'incompleteTarget', t('incompleteTarget'));
      summary = `${name || '?'} → ?`;
    } else if (!directRoute) {
      // Redirect chain: follow ordinary aliases or aggregate aliases until a concrete target.
      mode = 'redirect';
      path.push(name || '?');
      const chainKey = (n: string) => n;
      const visited = new Set<string>();
      let cursor = draft.target;
      let guard = 0;
      let ended = false;
      rows.push({
        key: 'redirect-note', label: t('redirectPath'), detail: t('redirectNoBinding'), status: 'info',
      });
      while (cursor && guard++ < 32) {
        if (cursor === name || visited.has(chainKey(cursor))) {
          const chain = [...path, cursor].join(' → ');
          addIssue('error', 'redirectCycle', t('redirectCycle', { chain }), cursor);
          rows.push({ key: `cycle-${cursor}`, label: chain, status: 'error' });
          path.push(cursor);
          ended = true;
          summary = path.join(' → ');
          break;
        }
        visited.add(chainKey(cursor));
        path.push(cursor);
        const targetAlias = aliasByName.get(cursor);
        if (targetAlias) {
          if (!isRedirect(targetAlias)) {
            path.push(`[${targetAlias.provider_id || '?'}] ${targetAlias.target_model}`);
            rows.push({
              key: `target-${targetAlias.alias}`,
              label: t('redirectToAlias', { alias: targetAlias.alias }),
              detail: `[${targetAlias.provider_id || '?'}] ${targetAlias.target_model}`,
              status: 'ok',
            });
            // Bound accounts of the final ordinary alias are what the request will use.
            const ids = parseAccountIds(targetAlias.account_ids);
            const timeout = targetAlias.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS;
            rows.push({
              key: `target-timeout-${targetAlias.alias}`,
              label: `[${targetAlias.provider_id || '?'}] ${targetAlias.target_model}`,
              detail: t('timeoutEffective', { secs: timeout }),
              status: 'ok',
              badges: ids.length ? [t('boundAccounts', { count: ids.length })] : [t('unboundAccounts')],
            });
            if (ids.length > 0) {
              for (const id of ids) {
                const acc = accountById.get(Number(id));
                if (!acc) {
                  addIssue('error', 'accountMissing', t('accountMissing', { id }), String(id));
                } else if (Number(acc.is_active) !== 1) {
                  addIssue('warning', 'accountInactive', t('accountInactive', { name: acc.alias }), acc.alias);
                }
              }
            }
            summary = path.join(' → ');
            ended = true;
            break;
          }
          // Follow redirecting ordinary alias chain.
          const nextTarget = targetAlias.target_model;
          rows.push({
            key: `alias-${targetAlias.alias}`,
            label: t('redirectToAlias', { alias: targetAlias.alias }),
            detail: `${targetAlias.alias} → ${nextTarget}`,
            status: 'ok',
          });
          cursor = nextTarget;
          if (targetAlias.target_model === targetAlias.alias) {
            addIssue('error', 'redirectCycle', t('redirectCycle', { chain: [...path, nextTarget].join(' → ') }), targetAlias.alias);
            ended = true;
            summary = path.join(' → ');
            break;
          }
          continue;
        }
        const targetAgg = aggregateByName.get(cursor);
        if (targetAgg) {
          const active = Number(targetAgg.active || 0);
          const isLocked = !!targetAgg.locked;
          const pending = targetAgg.pending_target;
          rows.push({
            key: `agg-${targetAgg.alias}`,
            label: t('redirectToAggregate', { alias: targetAgg.alias, count: targetAgg.candidates.length, active: active + 1 }),
            detail: isLocked ? t('lockLabel') : (pending != null ? t('pendingSwitch', { index: pending + 1, count: targetAgg.confirm_count || 0 }) : undefined),
            status: 'ok',
            badges: [
              ...(isLocked ? [t('lockLabel')] : []),
              t('candidateCount', { count: targetAgg.candidates.length }),
              t('timeoutEffective', { secs: targetAgg.first_byte_timeout_secs ?? DEFAULT_FIRST_BYTE_TIMEOUT_SECS }),
            ],
          });
          // Show the target aggregate's candidate validity without letting it overwrite our route lock/active state.
          const savedLocked = locked; const savedActive = activeIndex; const savedPending = pendingTarget; const savedConfirm = confirmCount;
          const beforeRows = rows.length;
          const tempRows: PreviewRow[] = [];
          // Evaluate into local rows by temporarily swapping? Simpler: run evaluator with a fresh capture is complex;
          // reuse evaluateAggregate, then move newly added rows under key prefix and restore route-level state.
          evaluateAggregate(targetAgg.candidates as any[], targetAgg.upstream_api || 'default', {
            seededActive: active, lockedFlag: isLocked, pending: pending ?? null, confirm: targetAgg.confirm_count || 0,
          });
          for (let i = beforeRows; i < rows.length; i++) rows[i] = { ...rows[i], key: `agg-${targetAgg.alias}-${rows[i].key}` };
          locked = savedLocked; activeIndex = savedActive; pendingTarget = savedPending; confirmCount = savedConfirm;
          void tempRows;
          summary = path.join(' → ');
          ended = true;
          break;
        }
        const modelHit = models.find(m => m.id === cursor);
        if (modelHit) {
          addIssue('warning', 'redirectNoProvider', t('redirectNoProvider', { target: cursor }), cursor);
          rows.push({
            key: `model-no-provider-${cursor}`,
            label: `[${modelHit.owned_by}] ${cursor}`,
            status: 'warn',
          });
          summary = path.join(' → ');
          ended = true;
          break;
        }
        addIssue('error', 'redirectTargetMissing', t('redirectTargetMissing', { target: cursor }), cursor);
        rows.push({ key: `missing-${cursor}`, label: t('redirectTargetMissing', { target: cursor }), status: 'error' });
        summary = path.join(' → ');
        ended = true;
        break;
      }
      if (!ended) {
        addIssue('error', 'redirectTargetMissing', t('redirectTargetMissing', { target: draft.target }), draft.target);
        summary = path.join(' → ');
      }
      if (path.length <= 1) path.push(draft.target);
      mode = mode === 'redirect' ? 'redirect' : mode;
      void storedOrdinary;
    } else {
      mode = 'direct';
      path.push(name || '?', emissionProvider ? `[${emissionProvider}] ${draft.target}` : draft.target);
      summary = path.join(' → ');
      const effectiveMode = fixedProtocol ?? normalizeMode(draft.downstreamMode || 'default');
      if (fixedProtocol) {
        rows.push({
          key: 'fixed-protocol', label: t('fixedProtocol', { mode: fixedProtocol }),
          status: 'info', badges: [t('effectiveMode', { mode: effectiveMode })],
        });
      } else {
        rows.push({ key: 'downstream', label: t('effectiveMode', { mode: effectiveMode }), status: 'ok' });
      }
      if (fixedProtocol) rows.push({ key: 'effective-mode', label: t('effectiveMode', { mode: effectiveMode }), status: 'ok' });
      // The provider's model catalogue is only authoritative when models are loaded.
      if (models.length > 0) {
        if (emissionProvider) {
          const providerModels = modelsByOwner.get(emissionProvider) ?? [];
          const modelHit = models.find(m => m.id === draft.target && m.owned_by === emissionProvider);
          if (providerModels.length > 0 && !modelHit) {
            addIssue('warning', 'modelMissing', t('modelMissing', { model: draft.target, provider: emissionProvider }), draft.target);
            rows.push({ key: 'model-check', label: `[${emissionProvider}] ${draft.target}`, detail: t('modelMissing', { model: draft.target, provider: emissionProvider }), status: 'warn' });
          } else if (modelHit?.disabled) {
            addIssue('warning', 'modelDisabled', t('modelDisabled', { model: draft.target }), draft.target);
            rows.push({ key: 'model-check', label: `[${emissionProvider}] ${draft.target}`, detail: t('modelDisabled', { model: draft.target }), status: 'warn' });
          } else if (modelHit) {
            rows.push({ key: 'model-check', label: `[${emissionProvider}] ${draft.target}`, status: 'ok' });
          }
        } else {
          // provider_id is absent: the model can belong to any bound account.
          const modelHit = models.find(m => m.id === draft.target);
          if (!modelHit) {
            const firstAccount = selectedAccounts.find(Boolean);
            const providerLabel = firstAccount?.alias || String(selectedIds[0]);
            addIssue('warning', 'modelMissing', t('modelMissing', { model: draft.target, provider: providerLabel }), draft.target);
            rows.push({ key: 'model-check', label: draft.target, detail: t('modelMissing', { model: draft.target, provider: providerLabel }), status: 'warn' });
          } else if (modelHit.disabled) {
            addIssue('warning', 'modelDisabled', t('modelDisabled', { model: draft.target }), draft.target);
            rows.push({ key: 'model-check', label: draft.target, detail: t('modelDisabled', { model: draft.target }), status: 'warn' });
          } else {
            rows.push({ key: 'model-check', label: draft.target, status: 'ok' });
          }
        }
      }
      if (selectedIds.length === 0) {
        rows.push({ key: 'accounts-none', label: t('unboundAccounts'), status: 'info' });
      } else {
        rows.push({ key: 'accounts-count', label: t('boundAccounts', { count: selectedIds.length }), status: 'ok' });
        selectedIds.forEach((id, i) => {
          const acc = selectedAccounts[i];
          const row = checkAccountRow(acc, String(id), '', effectiveMode, `acct-${id}`);
          rows.push(row);
        });
      }
      if (draft.preferredAccountId != null) {
        if (!selectedIds.some(id => Number(id) === Number(draft.preferredAccountId))) {
          const msg = t('preferredInvalid', { id: draft.preferredAccountId });
          addIssue('warning', 'preferredInvalid', msg, String(draft.preferredAccountId));
          rows.push({ key: 'preferred', label: msg, status: 'warn' });
        } else if (!accountById.has(Number(draft.preferredAccountId))) {
          const msg = t('accountMissing', { id: draft.preferredAccountId });
          addIssue('error', 'accountMissing', msg, String(draft.preferredAccountId));
          rows.push({ key: 'preferred', label: msg, status: 'error' });
        } else {
          rows.push({
            key: 'preferred', label: `${t('activeCandidate', { index: Number(draft.preferredAccountId) })}`,
            detail: accountById.get(Number(draft.preferredAccountId))?.alias, status: 'ok',
          });
        }
      }
      if (draft.firstByteTimeoutSecs == null) {
        rows.push({ key: 'timeout', label: t('timeoutDefault', { secs: DEFAULT_FIRST_BYTE_TIMEOUT_SECS }), status: 'ok' });
      } else {
        rows.push({ key: 'timeout', label: t('timeoutEffective', { secs: draft.firstByteTimeoutSecs }), status: 'ok' });
      }
    }
  } else {
    const draft = aggregate;
    const stored = input.editingAggregateId != null ? aggregateById.get(Number(input.editingAggregateId)) : undefined;
    mode = strategy === 'adaptive' || draft.adaptiveSplit ? 'adaptive' : 'failover';
    path.push(name || '?');
    const nonBlankForPath = draft.candidates.filter(c => {
      if (c.alias_ref != null || c.aggregate_ref != null) return !!(c.aggregate_ref != null ? c.aggregate_ref : c.alias_ref);
      return c.account_id !== '' && !!c.model;
    });
    const seededActive = stored ? Number(stored.active || 0) : null;
    const startIndex = seededActive != null && nonBlankForPath.length > 0
      ? Math.max(0, Math.min(seededActive, nonBlankForPath.length - 1))
      : 0;
    // Dispatch only tries active..last, never earlier degraded candidates.
    const orderedForPath = nonBlankForPath.slice(startIndex, stored?.locked ? startIndex + 1 : undefined);
    for (const c of orderedForPath) {
      if (c.aggregate_ref != null) path.push(`〔聚合〕${c.aggregate_ref}`);
      else if (c.alias_ref != null) path.push(`〔别名〕${c.alias_ref}`);
      else path.push(`${accountById.get(Number(c.account_id))?.alias ?? `#${c.account_id}`}:${c.model}`);
    }
    summary = path.join(' → ');
    evaluateAggregate(draft.candidates, draft.downstreamMode, {
      seededActive,
      lockedFlag: !!stored?.locked,
      pending: stored?.pending_target ?? null,
      confirm: stored?.confirm_count ?? 0,
      storedMissingAlias: stored?.missing_alias_sources,
      storedMissingAggregate: stored?.missing_aggregate_sources,
    });
    if (!locked && pendingTarget != null) {
      addIssue('info', 'pendingSwitch', t('pendingSwitch', { index: pendingTarget + 1, count: confirmCount }), String(pendingTarget));
    }
    if (locked) addIssue('warning', 'locked', t('lockLabel'));
    const pct = Math.max(0, Math.min(90, Number(draft.adaptiveMaxSpillPct) || 0));
    rows.push({
      key: 'strategy-note',
      label: mode === 'adaptive' ? t('adaptiveSummary', { pct }) : t('failoverSummary'),
      status: 'info',
    });
    rows.push({
      key: 'agg-timeout',
      label: draft.firstByteTimeoutSecs === '' || draft.firstByteTimeoutSecs == null
        ? t('timeoutDefault', { secs: DEFAULT_FIRST_BYTE_TIMEOUT_SECS })
        : t('timeoutEffective', { secs: draft.firstByteTimeoutSecs }),
      status: 'ok',
    });
    rows.push({
      key: 'agg-mode',
      label: t('effectiveMode', { mode: draft.downstreamMode || 'default' }),
      status: 'ok',
    });
  }

  const title = name || t(kind === 'ordinary' ? 'ordinary' : 'aggregate');
  return {
    kind, strategy, mode, title, summary, path, rows, issues,
    references, breakingReferences, locked, activeIndex, pendingTarget, confirmCount, incomplete, nameConflict,
  };
}

const statusClass: Record<PreviewStatus, string> = {
  ok: 'border-emerald-500/30 bg-emerald-500/5 text-emerald-700 dark:text-emerald-400',
  warn: 'border-amber-500/30 bg-amber-500/5 text-amber-700 dark:text-amber-400',
  error: 'border-destructive/40 bg-destructive/5 text-destructive',
  info: 'border-primary/30 bg-primary/5 text-primary',
  muted: 'border-border bg-muted/30 text-muted-foreground',
};

export function RoutePreview({
  data,
  language,
}: {
  data: RoutePreviewData;
  language?: string | null;
}) {
  const { i18n } = useTranslation();
  const lang = resolveRouteLanguage(language ?? i18n?.language);
  const t = (key: RouteTextKey, vars?: Record<string, string | number>) => routeText(lang, key, vars);
  const pathText = data.path.length ? data.path.join(' → ') : '';
  return (
    <div className="min-w-0 space-y-3 rounded-lg border border-border bg-muted/20 p-3" data-testid="route-preview">
      <div className="flex items-start justify-between gap-2">
        <div className="min-w-0">
          <div className="text-xs font-bold uppercase tracking-wider text-muted-foreground">{t('previewTitle')}</div>
          <div className="text-sm font-semibold break-all">{data.title}</div>
        </div>
        <span className="shrink-0 rounded border border-border bg-background px-1.5 py-0.5 text-[10px] font-bold">
          {t(data.mode === 'direct' ? 'directPath'
            : data.mode === 'redirect' ? 'redirectPath'
            : data.mode === 'adaptive' ? 'adaptivePath'
            : data.mode === 'failover' ? 'failoverPath'
            : 'incompleteRoute')}
        </span>
      </div>
      {pathText ? (
        <div className="space-y-1">
          <div className="text-[10px] font-bold uppercase tracking-wider text-muted-foreground">{t('targetPathLabel')}</div>
          <div className="break-all rounded bg-background/70 px-2 py-1.5 font-mono text-[11px] leading-relaxed">{pathText}</div>
        </div>
      ) : (
        <p className="text-xs text-muted-foreground">{t('previewEmpty')}</p>
      )}

      {data.locked && (
        <div className="rounded border border-amber-500/40 bg-amber-500/10 px-2 py-1 text-xs font-medium text-amber-700 dark:text-amber-400">
          {t('lockLabel')}
        </div>
      )}

      {data.rows.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {data.rows.map(row => (
            <span
              key={row.key}
              title={[row.detail, ...(row.badges ?? [])].filter(Boolean).join(' · ')}
              className={`max-w-full break-words rounded border px-1.5 py-0.5 text-[10px] sm:truncate ${statusClass[row.status]}`}
            >
              {row.label}{row.detail ? ` · ${row.detail}` : ''}
            </span>
          ))}
        </div>
      )}

      {data.issues.length > 0 && (
        <div className="space-y-1">
          {data.issues.map((issue, idx) => (
            <div
              key={`${issue.code}-${idx}`}
              className={`break-words rounded border px-2 py-1 text-[11px] ${issue.level === 'error' ? statusClass.error : issue.level === 'warning' ? statusClass.warn : statusClass.info}`}
            >
              <span className="mr-1 font-bold">
                {t(issue.level === 'error' ? 'issueError' : issue.level === 'warning' ? 'issueWarning' : 'issueInfo')}
              </span>
              {issue.message}
            </div>
          ))}
        </div>
      )}

      <div className="space-y-1 border-t border-border pt-2">
        <div className="text-[10px] font-bold uppercase tracking-wider text-muted-foreground">{t('referenceTitle')}</div>
        {data.references.length > 0 ? (
          <div className="break-words text-[11px] text-muted-foreground">
            {t('referencedBy', { names: data.references.join(', ') })}
          </div>
        ) : (
          <div className="text-[11px] text-muted-foreground">{t('noReferences')}</div>
        )}
        {data.breakingReferences.length > 0 && (
          <div className="break-words text-[11px] text-destructive">
            {t('breakingReferences', { name: data.title, names: data.breakingReferences.join(', ') })}
          </div>
        )}
      </div>
    </div>
  );
}

export default RoutePreview;
