// Run with node --test tests/models-page.test.mjs from ui/.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createServer } from 'vite';

const server = await createServer({
  configFile: false,
  resolve: { alias: { '@': new URL('../src', import.meta.url).pathname } },
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
});
after(() => server.close());

const { paginationMeta, paginate } = await server.ssrLoadModule('/src/components/Models/Pagination.tsx');
const { formatCooldownSeconds, normalizeCooldownSeconds, CooldownCountdown } = await server.ssrLoadModule('/src/components/Models/CooldownCountdown.tsx');
const { formatContextLength } = await server.ssrLoadModule('/src/components/Models/ModelGridCard.tsx');
const { parseHealthKey, buildHealthRows } = await server.ssrLoadModule('/src/components/Models/ModelsHealthTab.tsx');

test('pagination clamps page and slices items', () => {
  const meta = paginationMeta(25, 3, 10);
  assert.deepEqual(meta, {
    page: 3,
    totalPages: 3,
    pageSize: 10,
    totalItems: 25,
    startIndex: 20,
    endIndex: 25,
    from: 21,
    to: 25,
    hasPrev: true,
    hasNext: false,
  });
  assert.equal(paginationMeta(25, 99, 10).page, 3);
  assert.equal(paginationMeta(25, -4, 10).page, 1);
  assert.equal(paginationMeta(0, 4, 10).totalPages, 1);
  assert.equal(paginationMeta(0, 4, 10).from, 0);

  const items = Array.from({ length: 12 }, (_, i) => i + 1);
  assert.deepEqual(paginate(items, 2, 5), [6, 7, 8, 9, 10]);
  assert.deepEqual(paginate(items, 99, 5), [11, 12]);
  assert.deepEqual(paginate(items, 0, 5), [1, 2, 3, 4, 5]);
  assert.deepEqual(paginate(items, 1, 0), [1], 'pageSize < 1 falls back to one item per page');
});

test('cooldown formatting and per-card countdown render independently', () => {
  assert.equal(normalizeCooldownSeconds(90), 90);
  assert.equal(normalizeCooldownSeconds(-5), 0);
  assert.equal(normalizeCooldownSeconds('12'), 12);
  assert.equal(normalizeCooldownSeconds('bad'), 0);
  assert.equal(formatCooldownSeconds(65), '1:05');
  assert.equal(formatCooldownSeconds(5), '0:05');
  assert.equal(formatCooldownSeconds(0), '0:00');

  const html = renderToStaticMarkup(
    React.createElement(CooldownCountdown, { remainingSecs: 65 }, (remaining, text) =>
      React.createElement('span', null, `${remaining}|${text}`),
    ),
  );
  assert.equal(html, '<span>65|1:05</span>');
});

test('health protocol evidence distinguishes unknown from historically unsupported', async () => {
  const { protocolEvidenceLabel } = await server.ssrLoadModule('/src/components/Models/ModelsHealthTab.tsx');
  assert.equal(protocolEvidenceLabel({}), 'Unknown');
  assert.equal(protocolEvidenceLabel({ supported: ['chat'], historical: true }), 'Historical: chat');
  assert.equal(protocolEvidenceLabel({ unsupported: ['responses'], historical: true }), 'Historical: responses unsupported');
  assert.equal(protocolEvidenceLabel({ unsupported: ['responses'] }), 'responses unsupported');
});

test('both health loads keep mixed evidence, historical flags and pending probes', async () => {
  const { mergeHealthRows } = await server.ssrLoadModule('/src/components/Models/healthRows.ts');
  const { protocolEvidenceLabel } = await server.ssrLoadModule('/src/components/Models/ModelsHealthTab.tsx');
  const pending = { loading: true, success: false };
  const rows = mergeHealthRows({ '3:m': pending }, [
    { account_id: 1, model: 'm', supported: ['chat'], unsupported: ['responses'], protocol_sources: { chat: 'traffic', responses: 'probe' } },
    { account_id: 2, model: 'm', supported: ['messages'], historical: true },
    { account_id: 3, model: 'm', success: 1 },
  ]);
  assert.equal(protocolEvidenceLabel(rows['1:m'], 'zh-CN'), 'chat（真实请求） · responses 不支持（拨测）');
  assert.equal(protocolEvidenceLabel(rows['2:m'], 'zh'), '历史记录：messages');
  assert.equal(rows['3:m'], pending);
});

test('compact health account quota expands once per account without changing legacy rows', async () => {
  const { mergeHealthRows, expandCompactHealthRows } = await server.ssrLoadModule('/src/components/Models/healthRows.ts');
  const limits = { limits_cache: { rpm: 60 }, limits_cache_updated_at: '2026-12-01T00:00:00Z' };
  const compact = [
    { account_id: 1, model: 'm1', success: 1 },
    { account_id: 1, model: 'm2', success: 0 },
    { account_id: 2, model: 'm3', success: 1 },
  ];
  const expanded = expandCompactHealthRows(compact, { '1': limits });
  assert.deepEqual(expanded[0].limits_cache, { rpm: 60 });
  assert.deepEqual(expanded[1].limits_cache, { rpm: 60 });
  assert.equal(expanded[2].limits_cache, undefined);
  const merged = mergeHealthRows({}, compact, { '1': limits });
  assert.deepEqual(merged['1:m1'].limitsCache, { rpm: 60 });
  assert.equal(merged['1:m2'].limitsUpdatedAt, '2026-12-01T00:00:00Z');
});

test('health rows parse account keys and use the account index', () => {
  assert.deepEqual(parseHealthKey('12:org:model'), { accountId: 12, model: 'org:model' });
  assert.deepEqual(parseHealthKey('na:gpt-x'), { accountId: null, model: 'gpt-x' });
  assert.deepEqual(parseHealthKey('legacy-model'), { accountId: null, model: 'legacy-model' });

  const rows = buildHealthRows(
    {
      '12:gpt-ok': { success: true, latency: 120 },
      '13:gpt-bad': { success: false, error: 'boom' },
      'na:orphan': { success: false },
      'legacy-model': { success: true },
      '14:gpt-cooling': {
        success: false,
        suspension: { suspended: true, failures: 3, remaining_secs: 90 },
      },
    },
    [
      { id: 12, alias: 'primary', provider_id: 'openai' },
      { id: 13, alias: 'backup', provider_id: 'anthropic' },
      { id: 14, alias: 'cool', provider_id: 'openai' },
    ],
  );

  assert.equal(rows.length, 5);
  assert.equal(rows[0].key, '14:gpt-cooling', 'suspended rows sort first');
  assert.equal(rows[0].accountAlias, 'cool');
  assert.equal(rows[0].providerId, 'openai');

  const byKey = new Map(rows.map(row => [row.key, row]));
  assert.equal(byKey.get('12:gpt-ok').accountAlias, 'primary');
  assert.equal(byKey.get('na:orphan').accountId, null);
  assert.equal(byKey.get('na:orphan').model, 'orphan');
  assert.equal(byKey.get('legacy-model').accountAlias, null);
  assert.equal(byKey.get('13:gpt-bad').result.error, 'boom');
});

test('context length formatting keeps existing display semantics', () => {
  assert.equal(formatContextLength(500), '500');
  assert.equal(formatContextLength(128000), '128K');
  assert.equal(formatContextLength(1500), '1.5K');
  assert.equal(formatContextLength(1000000), '1M');
});

test('models route lazily streams models and never deletes before rename', async () => {
  const source = await readFile(new URL('../src/routes/models.tsx', import.meta.url), 'utf8');
  assert.ok(!source.includes('fetchModels'), 'initial load must not duplicate streamModels with fetchModels');
  assert.ok(!source.includes('deleteAlias(editingAliasId)'), 'ordinary rename must not delete-first');
  assert.ok(!source.includes('deleteAggregateAlias(editingAggregateId)'), 'aggregate rename must not delete-first');
  assert.ok(source.includes('editingAliasId ?? undefined'), 'ordinary rename must pass trailing id');
  assert.ok(source.includes('editingAggregateId ?? undefined'), 'aggregate rename must pass trailing id');
  assert.ok(source.includes("activeTab === 'catalog' || isModalOpen || isAggregateModalOpen"), 'SSE starts only for catalog or model-using editors');
});

test('visible polling stops while hidden and performs one refresh on restore', async () => {
  const { subscribeVisibleInterval } = await server.ssrLoadModule('/src/components/Models/healthRows.ts');
  const listeners = new Map();
  const visibility = {
    hidden: true,
    addEventListener: (name, callback) => listeners.set(name, callback),
    removeEventListener: name => listeners.delete(name),
  };
  let calls = 0;
  const stop = subscribeVisibleInterval(() => calls++, 1000, visibility);
  assert.equal(calls, 0);
  visibility.hidden = false;
  listeners.get('visibilitychange')();
  assert.equal(calls, 1);
  visibility.hidden = true;
  listeners.get('visibilitychange')();
  visibility.hidden = false;
  listeners.get('visibilitychange')();
  assert.equal(calls, 2);
  stop();
  assert.equal(listeners.size, 0);
});

test('queue polling skips unchanged progress but refreshes on completion', async () => {
  const { healthPollChanged } = await server.ssrLoadModule('/src/components/Models/healthRows.ts');
  const status = current => ({ isRunning: true, current, total: 10 });
  let previous;
  const sequence = [0,0,0,1,1,2].map(status).concat({...status(2), isRunning:false});
  assert.deepEqual(sequence.map(next => {
    const changed = healthPollChanged(previous, next);
    previous = next;
    return changed;
  }), [true,false,false,true,false,true,true]);
});

test('model cards ignore invalid and mixed units in historical quota headers', async () => {
  const { tokenLimit } = await server.ssrLoadModule('/src/lib/balance.ts');
  assert.equal(tokenLimit({'x-quota-remaining':'bad','x-quota-total':'12'}), null);
  assert.equal(tokenLimit({'x-ratelimit-remaining-tokens':'2','x-quota-total':'12'}), null);
  assert.deepEqual(tokenLimit({'x-quota-remaining':'0','x-quota-total':'12'}), {remaining:0,total:12,pct:0});
});

test('route preview clearly distinguishes static configuration from live automatic decisions', async () => {
  const { routeText } = await server.ssrLoadModule('/src/components/Models/routeEditorText.ts');
  assert.match(routeText('en', 'previewTitle'), /Static/);
  assert.match(routeText('en', 'previewDisclaimer'), /automatic routing decisions can differ/);
  assert.match(routeText('zh', 'previewDisclaimer'), /自动路由决策可能不同/);
});

test('route references include redirects and expanded candidates, not bound model names', async () => {
  const { routeReferences } = await server.ssrLoadModule('/src/components/Models/routeReferences.ts');
  const routes = [
    { alias: 'redirect', target_model: 'x', account_ids: '[]' },
    { alias: 'bound', target_model: 'x', account_ids: '[1]' },
    { alias: 'provider', target_model: 'x', provider_id: 'custom' },
    { alias: 'x', target_model: 'm' },
  ];
  const groups = [
    { alias: 'outer', candidates: [{ via_alias: 'x', via_aggregate: 'inner' }, { via_alias: 'x' }] },
    { alias: 'other', candidates: [{ via_aggregate: 'x' }] },
  ];
  assert.deepEqual(routeReferences(routes, groups, 'ordinary', 'x'), ['redirect', 'outer']);
  assert.deepEqual(routeReferences(routes, groups, 'aggregate', 'x'), ['other']);
  assert.deepEqual(routeReferences(routes, groups, 'aggregate', 'inner'), ['outer']);
});

test('route strategy selects the existing storage mode and only adaptive opts in to spill', async () => {
  const { routeDraft } = await server.ssrLoadModule('/src/components/Models/routeStrategy.ts');
  assert.deepEqual(routeDraft('  assistant ', 'direct'), { alias: 'assistant', kind: 'ordinary' });
  assert.deepEqual(routeDraft('assistant', 'fallback'), { alias: 'assistant', kind: 'aggregate', adaptiveSplit: false });
  assert.deepEqual(routeDraft('assistant', 'adaptive'), { alias: 'assistant', kind: 'aggregate', adaptiveSplit: true });
  assert.equal(routeDraft('  ', 'direct'), null);
});
