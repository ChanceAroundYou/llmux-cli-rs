// Run with node --test tests/grouped-catalog.test.mjs from ui/.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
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

const {
  GroupedCatalog,
  buildGroupedCatalog,
  catalogCopyFor,
  catalogModelGroupKey,
  defaultGroupExpanded,
  filterCatalogModels,
  groupCatalogModels,
  normalizeCatalogQuery,
} = await server.ssrLoadModule('/src/components/Models/GroupedCatalog.tsx');

const model = (id, owned_by, extra = {}) => ({
  id,
  name: extra.name ?? id,
  object: 'model',
  created: 0,
  owned_by,
  ...extra,
});

test('same model id across accounts groups once and keeps every account card', () => {
  const models = [
    model('gpt-shared', 'alpha', { context_length: 128000 }),
    model('other-model', 'alpha', { context_length: 32000 }),
    model('gpt-shared', 'beta', { context_length: 200000, disabled: true }),
    model('gpt-shared', 'gamma', { context_length: 64000 }),
  ];
  const { groups } = buildGroupedCatalog(models, '');
  assert.deepEqual(groups.map(g => g.key), ['gpt-shared', 'other-model']);

  const shared = groups[0];
  assert.equal(shared.name, 'gpt-shared');
  assert.deepEqual(shared.accounts, ['alpha', 'gamma', 'beta']);
  assert.equal(shared.models.length, 3);
  assert.equal(shared.enabledCount, 2);
  assert.equal(shared.disabledCount, 1);
  assert.equal(shared.contextLength, 200000);
  // 组内启用项排在禁用项前，但同账户/同模型记录都保留。
  assert.deepEqual(shared.models.map(m => `${m.owned_by}:${m.disabled ? 1 : 0}`), ['alpha:0', 'gamma:0', 'beta:1']);
  assert.equal(new Set(shared.models.map(m => `${m.owned_by}:${m.id}`)).size, 3);
});

test('group ordering is stable and all-disabled groups sink after enabled groups', () => {
  const groups = groupCatalogModels([
    model('disabled-model', 'b', { disabled: true }),
    model('enabled-model', 'a'),
    model('disabled-model', 'a', { disabled: true }),
    model('enabled-model', 'b'),
  ]);
  assert.deepEqual(groups.map(g => g.key), ['enabled-model', 'disabled-model']);
  assert.equal(groups[1].enabledCount, 0);
  assert.equal(groups[1].disabledCount, 2);
  // 组内同 disabled 状态保持输入顺序。
  assert.deepEqual(groups[0].models.map(m => m.owned_by), ['a', 'b']);
});

test('search matches model id, display name and account alias without losing grouping', () => {
  const models = [
    model('gpt-shared', 'alpha', { name: 'Shared Display' }),
    model('gpt-shared', 'beta', { name: 'Shared Display' }),
    model('claude-x', 'gamma', { name: 'Claude X' }),
  ];
  assert.equal(normalizeCatalogQuery('  GAMMA  '), 'gamma');
  assert.deepEqual(filterCatalogModels(models, 'alpha').map(m => m.owned_by), ['alpha']);
  assert.deepEqual(filterCatalogModels(models, 'shared display').map(m => m.owned_by), ['alpha', 'beta']);
  const { groups } = buildGroupedCatalog(models, 'beta');
  assert.equal(groups.length, 1);
  assert.equal(groups[0].key, 'gpt-shared');
  assert.deepEqual(groups[0].accounts, ['beta']);
  // 搜不到时为空组，组件走空态。
  assert.equal(buildGroupedCatalog(models, 'no-such-model').groups.length, 0);
});

test('group identity falls back safely when id is missing', () => {
  assert.equal(catalogModelGroupKey(model('', 'alpha', { name: 'Display' })), 'name:display');
  assert.equal(catalogModelGroupKey(model('', 'alpha', { name: '' })), 'owner:alpha');
  assert.equal(catalogModelGroupKey(model(' gpt-4o ', 'alpha')), 'gpt-4o');
});

test('pagination is applied to groups and never splits one model group across pages', () => {
  const models = [];
  for (let i = 0; i < 25; i += 1) {
    // 每个模型都在两个账户下，组必须整体留在同一页。
    models.push(model(`m-${String(i).padStart(2, '0')}`, 'alpha'));
    models.push(model(`m-${String(i).padStart(2, '0')}`, 'beta'));
  }
  const { groups } = buildGroupedCatalog(models, '');
  assert.equal(groups.length, 25);
  assert.equal(groupCatalogModels(models).length, 25);
  assert.ok(groups.every(g => g.models.length === 2));
});

test('default expansion keeps single-account cards visible and collapses multi-account groups', () => {
  const single = { models: [model('one', 'a')] };
  const multi = { models: [model('same', 'a'), model('same', 'b')] };
  assert.equal(defaultGroupExpanded(single, 'auto'), true);
  assert.equal(defaultGroupExpanded(multi, 'auto'), false);
  assert.equal(defaultGroupExpanded(single, 'none'), false);
  assert.equal(defaultGroupExpanded(multi, 'all'), true);
});

test('built-in copy is bilingual for both Chinese and English languages', () => {
  const zh = catalogCopyFor('zh-CN');
  const en = catalogCopyFor('en-US');
  assert.equal(zh.expand, '展开账户');
  assert.equal(zh.collapse, '收起账户');
  assert.equal(zh.emptyNoModels, '未找到匹配的模型');
  assert.equal(en.expand, 'Show accounts');
  assert.equal(en.collapse, 'Hide accounts');
  assert.equal(en.emptyNoModels, 'No matching models found');
  assert.equal(catalogCopyFor(undefined).expand, 'Show accounts');
});

test('SSR auto mode renders single-account cards but skips collapsed multi-account card work', () => {
  const models = [
    model('solo', 'alpha'),
    model('shared', 'alpha'),
    model('shared', 'beta'),
  ];
  const resolved = [];
  const html = renderToStaticMarkup(
    React.createElement(GroupedCatalog, {
      models,
      search: '',
      page: 1,
      pageSize: 20,
      onPageChange: () => {},
      resolveCard: m => {
        resolved.push(`${m.owned_by}:${m.id}`);
        return { accountId: m.owned_by === 'alpha' ? 1 : 2 };
      },
      queueBusy: false,
      onTest: () => {},
      onSetDisabled: () => {},
      onAssign: () => {},
      language: 'en',
    }),
  );
  // 单账户组默认展开 → 触发一次 resolveCard；多账户组折叠 → 不调用 resolveCard。
  assert.deepEqual(resolved, ['alpha:solo']);
  assert.match(html, /data-model-group="solo"/);
  assert.match(html, /data-model-group="shared"/);
  assert.match(html, /aria-expanded="true"/);
  assert.match(html, /aria-expanded="false"/);
  assert.match(html, /Show accounts/);
  assert.match(html, /2 accounts/);
});

test('SSR defaultExpanded=all renders every account card and preserves card operations', () => {
  const models = [
    model('shared', 'alpha', { context_length: 128000 }),
    model('shared', 'beta', { context_length: 64000, disabled: true }),
  ];
  const resolved = [];
  const html = renderToStaticMarkup(
    React.createElement(GroupedCatalog, {
      models,
      search: '',
      page: 1,
      pageSize: 20,
      onPageChange: () => {},
      resolveCard: m => {
        resolved.push(`${m.owned_by}:${m.id}`);
        return { accountId: m.owned_by === 'alpha' ? 7 : 8, result: { success: true } };
      },
      queueBusy: false,
      onTest: () => {},
      onSetDisabled: () => {},
      onAssign: () => {},
      defaultExpanded: 'all',
      language: 'zh-CN',
    }),
  );
  assert.deepEqual(resolved, ['alpha:shared', 'beta:shared']);
  assert.match(html, /展开账户|收起账户/);
  assert.match(html, /2 个账户/);
  assert.match(html, /data-model-group="shared"/);
  assert.ok((html.match(/min-h-\[160px\]/g) ?? []).length === 2, 'two account cards rendered');
});

test('SSR pagination slices groups and shows Chinese pagination copy', () => {
  const models = [];
  for (let i = 0; i < 25; i += 1) models.push(model(`m-${String(i).padStart(2, '0')}`, 'alpha'));
  const html = renderToStaticMarkup(
    React.createElement(GroupedCatalog, {
      models,
      search: '',
      page: 2,
      pageSize: 20,
      onPageChange: () => {},
      resolveCard: () => ({ accountId: 1 }),
      queueBusy: false,
      onTest: () => {},
      onSetDisabled: () => {},
      onAssign: () => {},
      language: 'zh-CN',
    }),
  );
  assert.match(html, /data-model-group="m-20"/);
  assert.match(html, /data-model-group="m-24"/);
  assert.doesNotMatch(html, /data-model-group="m-00"/);
  assert.ok((html.match(/data-model-group=/g) ?? []).length === 5);
});
