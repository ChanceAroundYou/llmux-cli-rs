import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createServer } from 'vite';

const server = await createServer({
  root: process.cwd(),
  server: { middlewareMode: true },
  appType: 'custom',
  logLevel: 'silent',
});
after(() => server.close());

const { default: i18n } = await server.ssrLoadModule('/src/i18n/config.ts');
if (i18n?.changeLanguage) await i18n.changeLanguage('en-US');

const strategyMod = await server.ssrLoadModule('/src/components/Models/routeStrategy.ts');
const editorMod = await server.ssrLoadModule('/src/components/Models/RouteEditor.tsx');
const previewMod = await server.ssrLoadModule('/src/components/Models/RoutePreview.tsx');
const refsMod = await server.ssrLoadModule('/src/components/Models/routeReferences.ts');
const textMod = await server.ssrLoadModule('/src/components/Models/routeEditorText.ts');

const {
  routeDraft, strategyForRoute, routeKindForStrategy,
  sameRouteStrategy, DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
} = strategyMod;
const {
  emptyOrdinaryDraft, emptyAggregateDraft, ordinaryDraftFromRoute, aggregateDraftFromRoute,
  buildAggregateCandidates, seedFromDraft, seedFromModelAssignment, editorInitialStrategy,
} = editorMod;
const { buildRoutePreview, RoutePreview } = previewMod;
const { routeText } = textMod;

const accounts = [
  { id: 1, alias: 'openai', provider_id: 'copilot', base_url: 'https://example.invalid', is_active: 1, chat_endpoint: '/chat', responses_endpoint: '/resp', messages_endpoint: null, category: 'copilot' },
  { id: 2, alias: 'deepseek', provider_id: 'deepseek', base_url: 'https://example.invalid', is_active: 1, chat_endpoint: '/chat', responses_endpoint: null, messages_endpoint: null, category: 'custom' },
  { id: 3, alias: 'offline', provider_id: 'deepseek', base_url: 'https://example.invalid', is_active: 0, chat_endpoint: '/chat', responses_endpoint: null, messages_endpoint: null, category: 'custom' },
  { id: 4, alias: 'codexacc', provider_id: 'codex', base_url: null, is_active: 1, chat_endpoint: null, responses_endpoint: '/codex/responses', messages_endpoint: null, category: 'codex' },
  { id: 5, alias: 'gemacc', provider_id: 'gemini', base_url: null, is_active: 1, chat_endpoint: '/gem/chat', responses_endpoint: null, messages_endpoint: null, category: 'gemini-pro' },
];

const models = [
  { id: 'model-1', object: 'model', created: 0, owned_by: 'openai', disabled: false },
  { id: 'model-2', object: 'model', created: 0, owned_by: 'deepseek', disabled: false },
  { id: 'model-off', object: 'model', created: 0, owned_by: 'openai', disabled: true },
  { id: 'codex-model', object: 'model', created: 0, owned_by: 'codexacc', disabled: false },
];

const aliases = [
  // Legacy bound primary: provider_id is null but account_ids binds an account.
  { id: 10, alias: 'primary', target_model: 'model-1', provider_id: null, account_ids: '[1]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 11, alias: 'bound', target_model: 'model-1', provider_id: 'openai', account_ids: '[1]', upstream_api: 'chat', first_byte_timeout_secs: 45 },
  { id: 12, alias: 'chain-a', target_model: 'chain-b', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 13, alias: 'chain-b', target_model: 'bound', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 14, alias: 'loop-a', target_model: 'loop-b', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 15, alias: 'loop-b', target_model: 'loop-a', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 16, alias: 'to-agg', target_model: 'agg-one', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
  { id: 17, alias: 'dangling', target_model: 'nowhere', provider_id: null, account_ids: '[]', upstream_api: null, first_byte_timeout_secs: null },
];

const aggregateAliases = [
  {
    id: 20, alias: 'agg-one', upstream_api: 'responses', first_byte_timeout_secs: 60,
    active: 1, locked: false, pending_target: 0, confirm_count: 1,
    adaptive_split: true, adaptive_max_spill_pct: 40, interval_secs: 180,
    candidates: [
      { account_id: 1, model: 'model-1', upstream_api: 'chat', first_byte_timeout_secs: 25, via_alias: 'bound' },
      { account_id: 2, model: 'model-2', via_aggregate: 'old-agg' },
    ],
  },
  {
    id: 21, alias: 'agg-stale', upstream_api: 'default', active: 0, locked: true, pending_target: null,
    confirm_count: 0, adaptive_split: false, adaptive_max_spill_pct: 50, interval_secs: 300,
    missing_alias_sources: ['gone-alias'], missing_aggregate_sources: ['gone-agg'],
    candidates: [
      { account_id: 1, model: 'model-1', via_alias: 'gone-alias' },
      { account_id: 3, model: 'model-2' },
      { account_id: 2, model: 'missing-model' },
    ],
  },
];

const ord = (over = {}) => ({ ...emptyOrdinaryDraft(''), ...over });
const agg = (over = {}) => ({ ...emptyAggregateDraft(''), ...over });

test('strategy helpers preserve legacy routeDraft behavior and classify routes', () => {
  assert.deepEqual(routeDraft('  x  ', 'direct'), { alias: 'x', kind: 'ordinary' });
  assert.deepEqual(routeDraft('agg', 'fallback'), { alias: 'agg', kind: 'aggregate', adaptiveSplit: false });
  assert.deepEqual(routeDraft('agg', 'adaptive'), { alias: 'agg', kind: 'aggregate', adaptiveSplit: true });
  assert.equal(routeDraft('   ', 'adaptive'), null);

  assert.equal(DEFAULT_FIRST_BYTE_TIMEOUT_SECS, 30);

  assert.equal(strategyForRoute('ordinary'), 'direct');
  assert.equal(strategyForRoute('aggregate', false), 'fallback');
  assert.equal(strategyForRoute('aggregate', true), 'adaptive');
  assert.equal(routeKindForStrategy('direct'), 'ordinary');
  assert.equal(routeKindForStrategy('fallback'), 'aggregate');
  assert.equal(routeKindForStrategy('adaptive'), 'aggregate');

  assert.equal(sameRouteStrategy({ kind: 'ordinary' }, 'direct'), true);
  assert.equal(sameRouteStrategy({ kind: 'aggregate', adaptiveSplit: false }, 'fallback'), true);
  assert.equal(sameRouteStrategy({ kind: 'aggregate', adaptiveSplit: true }, 'fallback'), false);
  assert.equal(sameRouteStrategy({ kind: 'aggregate', adaptiveSplit: true }, 'adaptive'), true);
  assert.equal(sameRouteStrategy({ kind: 'aggregate', adaptiveSplit: false }, 'adaptive'), false);
  assert.equal(sameRouteStrategy({ kind: 'aggregate', adaptiveSplit: true }, 'direct'), false);
});

test('editor draft builders preserve every stored field and existing id', () => {
  const ordinary = ordinaryDraftFromRoute(aliases[1]);
  assert.deepEqual(ordinary, {
    id: 11, alias: 'bound', target: 'model-1', provider: 'openai',
    selectedAccountIds: [1], preferredAccountId: null,
    firstByteTimeoutSecs: 45,
  });

  const aggregate = aggregateDraftFromRoute(aggregateAliases[0]);
  assert.equal(aggregate.id, 20);
  assert.equal(aggregate.alias, 'agg-one');
  assert.ok(!('downstreamMode' in aggregate));
  assert.equal(aggregate.intervalSecs, 180);
  assert.equal(aggregate.firstByteTimeoutSecs, 60);
  assert.equal(aggregate.adaptiveSplit, true);
  assert.equal(aggregate.adaptiveMaxSpillPct, 40);
  assert.deepEqual(aggregate.candidates[0], {
    account_id: 1, model: 'model-1',
    first_byte_timeout_secs: 25, via_alias: 'bound',
  });
  assert.deepEqual(aggregate.candidates[1], {
    account_id: 2, model: 'model-2', via_aggregate: 'old-agg',
  });

  const empty = aggregateDraftFromRoute({ id: 30, alias: 'empty', candidates: [], upstream_api: 'default', first_byte_timeout_secs: null, adaptive_split: false, adaptive_max_spill_pct: 50 });
  assert.deepEqual(empty.candidates, [{ account_id: '', model: '' }]);
  assert.equal(empty.intervalSecs, undefined);
  assert.equal(empty.firstByteTimeoutSecs, '');
});

test('aggregate payload builder keeps refs, provenance markers, timeouts and skips blank rows', () => {
  const payload = buildAggregateCandidates([
    { account_id: 1, model: ' model-1 ', via_alias: 'd4', upstream_api: 'chat', first_byte_timeout_secs: 25 },
    { account_id: '', model: '', via_alias: 'd4' }, // blank account is still skipped
    { account_id: '', model: '', alias_ref: 'bound' },
    { account_id: '', model: '', aggregate_ref: 'agg-one', via_aggregate: 'agg-one' },
    { account_id: 2, model: '   ' },
    { account_id: '', model: '', alias_ref: '' },
  ]);
  assert.deepEqual(payload, [
    { account_id: 1, model: 'model-1', via_alias: 'd4', first_byte_timeout_secs: 25 },
    { alias: 'bound' },
    { aggregate: 'agg-one' },
  ]);
});

test('seeds for AddMenu/model assignment keep strategy, initial kind and exact editing ids', () => {
  assert.deepEqual(seedFromDraft(routeDraft('direct-one', 'direct')), {
    kind: 'ordinary', editingId: null, strategy: 'direct', draft: emptyOrdinaryDraft('direct-one'),
  });
  assert.equal(seedFromDraft(routeDraft('fa', 'fallback')).strategy, 'fallback');
  const adaptiveSeed = seedFromDraft(routeDraft('ad', 'adaptive'));
  assert.equal(adaptiveSeed.strategy, 'adaptive');
  assert.equal(adaptiveSeed.draft.adaptiveSplit, true);

  const fromModel = seedFromModelAssignment(models[0], accounts, models);
  assert.equal(fromModel.kind, 'ordinary');
  assert.equal(fromModel.draft.target, 'model-1');
  assert.equal(fromModel.draft.provider, 'openai');
  assert.deepEqual(fromModel.draft.selectedAccountIds, [1]); // existing active account aliased "openai" matches

  const multiOwnerModels = [
    { id: 'shared', owned_by: 'openai' },
    { id: 'shared', owned_by: 'deepseek' },
  ];
  const shared = seedFromModelAssignment({ id: 'shared', owned_by: 'openai' }, accounts, multiOwnerModels);
  assert.deepEqual(shared.draft.selectedAccountIds, [1, 2]);

  const editingOrdinary = { kind: 'ordinary', editingId: 11, route: aliases[1] };
  assert.equal(editorInitialStrategy(editingOrdinary), 'direct');
  assert.equal(editorInitialStrategy({ kind: 'aggregate', route: aggregateAliases[0] }), 'adaptive');
  assert.equal(editorInitialStrategy({ kind: 'aggregate', route: aggregateAliases[1] }), 'fallback');
  assert.equal(editorInitialStrategy({ kind: 'aggregate', strategy: 'fallback', route: aggregateAliases[0] }), 'fallback');
});

test('legacy provider_id:null + account_ids:[1] primary is previewed as a direct bound route, not redirect', () => {
  assert.equal(refsMod.isRedirect(aliases[0]), false);
  const data = buildRoutePreview({
    strategy: 'direct',
    alias: 'primary',
    ordinary: ord({ target: 'model-1', provider: '', selectedAccountIds: [1] }),
    aggregate: agg(),
    aliases, aggregateAliases, accounts, models,
    editingOrdinaryId: 10,
    storedRoute: { kind: 'ordinary', id: 10, alias: 'primary' },
  }, 'en');
  assert.equal(data.mode, 'direct');
  assert.equal(data.summary, 'primary → model-1');
  assert.deepEqual(data.path, ['primary', 'model-1']);
  assert.ok(!data.issues.some(i => i.code === 'redirectTargetMissing' || i.code === 'redirectNoProvider'));
  assert.ok(!data.rows.some(r => /provider/i.test(r.label || '')));
  assert.ok(data.rows.some(r => r.key === 'accounts-count' && /Bound accounts: 1/.test(r.label || '')));
  assert.ok(data.rows.some(r => r.key === 'model-check' && r.status === 'ok'));
});

test('ordinary redirect chains follow aliases and aggregates, and cycles/missing targets surface errors', () => {
  const chain = buildRoutePreview({
    strategy: 'direct',
    alias: 'chain-a',
    ordinary: ord({ target: 'chain-b', selectedAccountIds: [] }),
    aggregate: agg(),
    aliases, aggregateAliases, accounts, models,
    editingOrdinaryId: 12,
    storedRoute: { kind: 'ordinary', id: 12, alias: 'chain-a' },
  }, 'en');
  assert.equal(chain.mode, 'redirect');
  assert.ok(chain.path.includes('chain-b'));
  assert.ok(chain.path.includes('bound'));
  assert.equal(chain.summary.endsWith('[openai] model-1'), true);

  const cycle = buildRoutePreview({
    strategy: 'direct', alias: 'loop-a',
    ordinary: ord({ target: 'loop-b', selectedAccountIds: [] }),
    aggregate: agg(), aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.equal(cycle.mode, 'redirect');
  assert.ok(cycle.issues.some(i => i.code === 'redirectCycle' && i.level === 'error'));

  const missing = buildRoutePreview({
    strategy: 'direct', alias: 'dangling',
    ordinary: ord({ target: 'nowhere', selectedAccountIds: [] }),
    aggregate: agg(), aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.ok(missing.issues.some(i => i.code === 'redirectTargetMissing' && i.level === 'error'));

  const toAggregate = buildRoutePreview({
    strategy: 'direct', alias: 'to-agg',
    ordinary: ord({ target: 'agg-one', selectedAccountIds: [] }),
    aggregate: agg(), aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.equal(toAggregate.mode, 'redirect');
  assert.ok(toAggregate.rows.some(r => r.key.includes('agg-agg-one')));
  assert.ok(!toAggregate.issues.some(i => i.code === 'modeConflict'));
});

test('aggregate preview starts its path at the stored active candidate and marks lock at that candidate', () => {
  const draft = aggregateDraftFromRoute(aggregateAliases[1]); // active 0, locked true
  const lockedData = buildRoutePreview({
    strategy: 'fallback', alias: 'agg-stale', ordinary: ord(), aggregate: draft,
    aliases, aggregateAliases, accounts, models,
    editingAggregateId: 21,
    storedRoute: { kind: 'aggregate', id: 21, alias: 'agg-stale' },
  }, 'en');
  assert.equal(lockedData.activeIndex, 0);
  assert.equal(lockedData.locked, true);
  assert.ok(lockedData.rows.find(r => r.key === 'candidate-0').badges.includes('Locked at candidate #1'));
  assert.ok(!lockedData.rows.find(r => r.key === 'candidate-1').badges.some(b => b.includes('Locked')));
  assert.ok(lockedData.issues.some(i => i.code === 'locked'));

  // active=1 means the second configured candidate is the start.
  const activeData = buildRoutePreview({
    strategy: 'adaptive',
    alias: 'agg-one',
    ordinary: ord(),
    aggregate: aggregateDraftFromRoute(aggregateAliases[0]),
    aliases, aggregateAliases, accounts, models,
    editingAggregateId: 20,
    storedRoute: { kind: 'aggregate', id: 20, alias: 'agg-one' },
  }, 'en');
  assert.equal(activeData.activeIndex, 1);
  assert.equal(activeData.locked, false);
  assert.equal(activeData.path[0], 'agg-one');
  assert.equal(activeData.path[1], 'deepseek:model-2');
  assert.deepEqual(activeData.path, ['agg-one', 'deepseek:model-2']);
  assert.equal(activeData.summary, 'agg-one → deepseek:model-2');
  assert.equal(lockedData.path.length, 2, 'locked route only attempts its active candidate');
  const activeRow = activeData.rows.find(r => r.key === 'candidate-1');
  assert.ok(activeRow.badges.includes('Active #2'));
  assert.ok(activeData.issues.some(i => i.code === 'pendingSwitch'));
  assert.equal(activeData.pendingTarget, 0);
  assert.ok(activeData.rows.some(r => r.key?.includes('agg-one-agg-one')) === false); // no nested self-ref issue
});

test('aggregate preview reports stale references, missing accounts/models but ignores legacy protocol conflicts', () => {
  const stale = buildRoutePreview({
    strategy: 'fallback',
    alias: 'agg-stale',
    ordinary: ord(),
    aggregate: aggregateDraftFromRoute(aggregateAliases[1]),
    aliases, aggregateAliases, accounts, models,
    editingAggregateId: 21,
    storedRoute: { kind: 'aggregate', id: 21, alias: 'agg-stale' },
  }, 'en');
  assert.ok(stale.issues.some(i => i.code === 'staleAliasSource'));
  assert.ok(stale.issues.some(i => i.code === 'staleAggregateSource'));
  assert.ok(stale.issues.some(i => i.code === 'viaAliasMissing'));
  assert.ok(stale.issues.some(i => i.code === 'accountInactive'));
  assert.ok(stale.issues.some(i => i.code === 'modelMissing'));

  const custom = buildRoutePreview({
    strategy: 'fallback',
    alias: 'mixed',
    ordinary: ord(),
    aggregate: agg({
      downstreamMode: 'responses',
      candidates: [
        { account_id: 1, model: 'model-1', upstream_api: 'chat' },
        { account_id: 5, model: 'gemacc-model', upstream_api: 'responses' },
      ],
    }),
    aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.ok(!custom.issues.some(i => i.code === 'modeConflict' && i.level === 'error'));
  assert.ok(!custom.issues.some(i => i.code === 'accountUnsupported'));

  const missingRef = buildRoutePreview({
    strategy: 'fallback', alias: 'bad-ref', ordinary: ord(),
    aggregate: agg({ candidates: [{ account_id: '', model: '', alias_ref: 'gone' }, { account_id: '', model: '', aggregate_ref: 'gone-agg' }] }),
    aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.ok(missingRef.issues.some(i => i.code === 'aliasRefMissing'));
  assert.ok(missingRef.issues.some(i => i.code === 'aggregateRefMissing'));
  assert.equal(missingRef.incomplete, true);
});

test('preview flags same-type collisions as hard errors, cross-type as warning and rename breakage', () => {
  const sameOrdinary = buildRoutePreview({
    strategy: 'direct', alias: 'bound',
    ordinary: ord({ target: 'model-1', provider: 'openai', selectedAccountIds: [1] }),
    aggregate: agg(), aliases, aggregateAliases, accounts, models,
    editingOrdinaryId: 12,
    storedRoute: { kind: 'ordinary', id: 12, alias: 'chain-a' },
  }, 'en');
  assert.equal(sameOrdinary.nameConflict, 'same');
  assert.ok(sameOrdinary.issues.some(i => i.code === 'nameTakenSame' && i.level === 'error'));

  const cross = buildRoutePreview({
    strategy: 'fallback', alias: 'bound', ordinary: ord(), aggregate: agg({ candidates: [{ account_id: 2, model: 'model-2' }] }),
    aliases, aggregateAliases, accounts, models,
  }, 'en');
  assert.equal(cross.nameConflict, 'other');
  assert.ok(cross.issues.some(i => i.code === 'nameTakenOther' && i.level === 'warning'));

  const renamed = buildRoutePreview({
    strategy: 'direct', alias: 'bound-renamed',
    ordinary: ord({ target: 'model-1', provider: 'openai', selectedAccountIds: [1] }),
    aggregate: agg(), aliases, aggregateAliases, accounts, models,
    editingOrdinaryId: 11,
    storedRoute: { kind: 'ordinary', id: 11, alias: 'bound' },
  }, 'en');
  assert.ok(renamed.breakingReferences.includes('chain-b'));
  assert.ok(renamed.issues.some(i => i.code === 'breakingReferences'));

  const switchedType = buildRoutePreview({
    strategy: 'fallback', alias: 'bound',
    ordinary: ord(), aggregate: agg({ candidates: [{ account_id: 1, model: 'model-1' }] }),
    aliases: [...aliases, { id: 99, alias: 'refers-to-bound', target_model: 'bound', provider_id: null, account_ids: '[]' }],
    aggregateAliases, accounts, models,
    editingOrdinaryId: 11,
    storedRoute: { kind: 'ordinary', id: 11, alias: 'bound' },
  }, 'en');
  assert.ok(switchedType.issues.some(i => i.code === 'crossType'));
  assert.ok(switchedType.breakingReferences.includes('refers-to-bound'));
  assert.ok(switchedType.issues.some(i => i.code === 'breakingTypeReferences'));
});

test('RoutePreview renders in both English and Chinese through the independent resources', () => {
  const makeData = lang => buildRoutePreview({
    strategy: 'fallback', alias: 'agg-one', ordinary: ord(),
    aggregate: aggregateDraftFromRoute(aggregateAliases[0]),
    aliases, aggregateAliases, accounts, models,
    editingAggregateId: 20,
    storedRoute: { kind: 'aggregate', id: 20, alias: 'agg-one' },
  }, lang);
  const en = renderToStaticMarkup(React.createElement(RoutePreview, { data: makeData('en'), language: 'en-US' }));
  const zh = renderToStaticMarkup(React.createElement(RoutePreview, { data: makeData('zh'), language: 'zh-CN' }));
  assert.match(en, /Static route preview/);
  assert.match(en, /automatic routing decisions can differ at request time/);
  assert.match(en, /Active #2/);
  assert.match(zh, /静态路由预览/);
  assert.match(zh, /请求时的自动路由决策可能不同/);
  assert.match(zh, /活跃候选 #2/);
  assert.equal(routeText('en', 'ordinary'), 'Ordinary alias');
  assert.equal(routeText('zh', 'ordinary'), '普通别名');
  assert.ok(routeText('en', 'viaAliasMissing', { via: 'x' }).includes('"x"'));
  assert.ok(routeText('zh', 'viaAliasMissing', { via: 'x' }).includes('「x」'));
});

test('RouteEditor keeps save payloads faithful: ids, interval_secs, refs, and never delete-first', async () => {
  const source = await readFile(new URL('../src/components/Models/RouteEditor.tsx', import.meta.url), 'utf8');
  assert.ok(source.includes('ordinaryId ?? undefined'), 'ordinary save must keep editing id');
  assert.ok(source.includes('aggregateId ?? undefined'), 'aggregate save must keep editing id');
  assert.ok(!source.includes('deleteAlias('), 'ordinary edit must not delete');
  assert.ok(!source.includes('deleteAggregateAlias('), 'aggregate edit must not delete');
  // interval_secs must be carried unchanged on both save paths.
  assert.ok(source.includes('aggregate.intervalSecs,'));
  assert.ok(source.includes('pd.intervalSecs,'));
  // Cross-type overwrite must call the matching saver with confirm=true,
  // and same-type 409 name_taken must be surfaced without overwriting.
  assert.ok(source.includes("err?.status === 409 && err?.conflict === 'ordinary'"));
  assert.ok(source.includes("err?.status === 409 && err?.conflict === 'aggregate'"));
  assert.ok(source.includes('code === \'alias_name_taken\''));
  assert.ok(source.includes('onSaved({ kind: \'ordinary\' })'));
  assert.ok(source.includes('onSaved({ kind: \'aggregate\', notes })'));
});

test('RouteEditor and AddMenu are wired into the models route without touching catalog', async () => {
  const page = await readFile(new URL('../src/routes/models.tsx', import.meta.url), 'utf8');
  assert.ok(page.includes('activeTab === \'catalog\' || isModalOpen || isAggregateModalOpen'));
  assert.ok(page.includes('editingAliasId={editingAliasId ?? undefined}'));
  assert.ok(page.includes('editingAggregateId={editingAggregateId ?? undefined}'));
  assert.ok(page.includes('<RouteEditor'));
  assert.ok(!page.includes('deleteAlias(editingAliasId)'));
  assert.ok(!page.includes('deleteAggregateAlias(editingAggregateId)'));
  assert.ok(!page.includes('fetchModels'));

  const addMenu = await readFile(new URL('../src/components/Models/AddMenu.tsx', import.meta.url), 'utf8');
  assert.ok(addMenu.includes('onCreate: (draft: RouteDraft) => void'));
  assert.ok(addMenu.includes('onCreate(draft)'));
});

test('RouteEditor exposes strategy switching, live preview and preserves ordinary/aggregate fields', async () => {
  const source = await readFile(new URL('../src/components/Models/RouteEditor.tsx', import.meta.url), 'utf8');
  assert.ok(source.includes('strategies.map(s =>'));
  assert.ok(source.includes("t(`models.addMenu.${s}`)"));
  assert.ok(source.includes('onClick={() => chooseStrategy(s)}'));
  assert.ok(source.includes('<RoutePreview data={preview} language={i18n?.language} />'));
  assert.ok(source.includes('adaptiveMaxSpillPct'));
  assert.ok(source.includes("adaptiveSplit: next === 'adaptive'"));
  assert.ok(source.includes('firstByteTimeoutSecs'));
  assert.ok(source.includes('preferredAccountId'));
  assert.ok(source.includes('account_ids'));
  assert.ok(source.includes('first_byte_timeout_secs'));
});

test('route editor does not expose or submit protocol forcing', async () => {
  const source = await readFile(new URL('../src/components/Models/RouteEditor.tsx', import.meta.url), 'utf8');
  assert.doesNotMatch(source, /models\.downstreamMode/);
  assert.doesNotMatch(source, /upstream_api:/);
  assert.doesNotMatch(source, /protocolClashNotice/);
});

test('account selectors do not append balance cache status', async () => {
  const source = await readFile(new URL('../src/components/Models/RouteEditor.tsx', import.meta.url), 'utf8');
  assert.doesNotMatch(source, /balanceStatusLabel|account\.balance_status/);
});
