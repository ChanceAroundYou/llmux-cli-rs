// Run with node --test tests/route-decisions.test.mjs from ui/.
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

const { default: i18n } = await server.ssrLoadModule('/src/i18n/config.ts');
const { RouteDecisions } = await server.ssrLoadModule('/src/components/Models/RouteDecisions.tsx');

const render = decisions =>
  renderToStaticMarkup(React.createElement(RouteDecisions, { decisions }));

const baseDecision = (overrides = {}) => ({
  alias: 'muse-route',
  strategy: 'adaptive',
  mode: 'shadow',
  reason: 'spill',
  active_index: 0,
  selected_index: 1,
  candidates: [],
  samples: 24,
  observed_at: 1700000000000,
  ...overrides,
});

const assertNoExternalResources = html => {
  assert.ok(!/<(?:img|link|script|iframe|video|audio)\b/i.test(html), 'no external/resource tags');
  assert.ok(!/\b(?:src|href)=/i.test(html), 'no src/href resource loads');
  assert.ok(!/@import|url\(\s*['"]?https?:/i.test(html), 'no remote CSS imports');
};

test('shadow decision distinguishes observation-only evaluation, spill reason and missing samples', async () => {
  await i18n.changeLanguage('en');
  const html = render([
    baseDecision({
      candidates: [
        {
          index: 0,
          account_id: 12,
          account_alias: 'primary',
          model: 'muse-a',
          metrics: { ttft_ms: 850, tokens_per_sec: 42.34, success_rate: 0.985, samples: 12 },
        },
        {
          index: 1,
          account_id: 13,
          account_alias: 'backup',
          model: 'muse-b',
          shadow: true,
          metrics: { ttft_ms: 1250, tokens_per_sec: 18.06, success_rate: 0.8, samples: 6 },
        },
        {
          index: 2,
          account_id: 14,
          account_alias: 'cold',
          model: 'muse-c',
          shadow: true,
          missing_samples: ['ttft_ms', 'tokens_per_sec', 'success_rate', 'samples'],
        },
      ],
    }),
  ]);

  assert.match(html, /^<details[^>]*data-testid="route-decisions"/);
  assert.ok(!/^<details[^>]*\bopen\b/.test(html), 'route decisions block is collapsed by default');
  assert.match(html, /<details[^>]*data-mode="shadow"/);
  assert.match(html, /<summary[^>]*min-h-11/);
  assert.match(html, /focus-visible:ring-2/);
  assert.match(html, /group-open:rotate-90/);

  assert.ok(html.includes('muse-route'));
  assert.ok(html.includes('Shadow'));
  assert.ok(html.includes('Observation only — live routing is unchanged.'));
  assert.ok(html.includes('Spill'));
  assert.ok(html.includes('Adaptive spill'));
  assert.ok(html.includes('Shadow pick'));
  assert.ok(html.includes('Shadow candidate'));
  assert.ok(!html.includes('>Selected<'), 'shadow mode must not say live Selected');

  assert.ok(!html.includes('Primary candidate is healthy and handles traffic.'));
  assert.equal((html.match(/Shadow pick/g) ?? []).length, 1, 'only selected_index gets the pick badge');
  assert.equal((html.match(/ring-primary\/30/g) ?? []).length, 1, 'selected candidate is visually marked');

  assert.ok(html.includes('850 ms'));
  assert.ok(html.includes('1.3 s'));
  assert.ok(html.includes('42.3 tok/s'));
  assert.ok(html.includes('98.5%'));
  assert.ok(html.includes('80%'));
  assert.ok(html.includes('12'));
  assert.ok(html.includes('6'));

  assert.ok(html.includes('No sample'));
  assert.ok(html.includes('Missing samples:'));
  assert.ok(html.includes('TTFT'));
  assert.ok(html.includes('Success rate'));
  assert.ok(html.includes('Samples'));
  assert.ok(!html.includes('No fresh samples'), 'decision has fresh samples');
  assert.ok(html.includes('Samples this round:'));
  assert.match(html, /<time[^>]*datetime="2023-11-14T22:13:20\.000Z"/i);

  assert.ok(html.includes('aria-hidden="true"'));
  assert.ok(html.includes('background-color:#2563eb'), 'metric bars use the validated series hue');
  assert.ok(html.includes('border-dashed'), 'shadow candidates use dashed shape cue, not color alone');
  assertNoExternalResources(html);
});

test('live decision shows failover, active vs selected, percentage scale and sample-zero missing state', async () => {
  await i18n.changeLanguage('en');
  const html = render([
    baseDecision({
      alias: 'live-route',
      strategy: 'fallback',
      mode: 'live',
      reason: 'failover',
      active_index: 0,
      selected_index: 1,
      samples: 9,
      candidates: [
        {
          index: 0,
          account_id: 21,
          model: 'primary-model',
          metrics: { ttft_ms: 1000, tokens_per_sec: 20, success_rate: 0.5, samples: 4 },
        },
        {
          index: 1,
          account_id: 22,
          model: 'backup-model',
          metrics: { ttft_ms: 500, tokens_per_sec: 40, success_rate: 1, samples: 4 },
        },
        {
          index: 2,
          account_id: 23,
          model: 'no-fresh-model',
          metrics: { ttft_ms: 750, tokens_per_sec: null, success_rate: 0.9, samples: 0 },
          missing_samples: ['samples'],
        },
      ],
    }),
  ]);

  assert.match(html, /data-mode="live"/);
  assert.ok(html.includes('Live'));
  assert.ok(html.includes('Failover'));
  assert.ok(html.includes('Active candidate was unavailable; planned a fallback.'));
  assert.ok(!html.includes('Observation only'));
  assert.ok(html.includes('Selected'));
  assert.ok(html.includes('Active'));
  assert.ok(!html.includes('Shadow pick'));
  assert.equal((html.match(/ring-primary\/30/g) ?? []).length, 1);

  assert.ok(html.includes('1.0 s'));
  assert.ok(html.includes('500 ms'));
  assert.ok(html.includes('100%'));
  assert.ok(html.includes('50%'));
  assert.ok(html.includes('20.0 tok/s'));
  assert.ok(html.includes('40.0 tok/s'));
  assert.ok(html.includes('width:50%'), 'success rate 0.5 fills half of the 0..100% track');
  assert.ok(html.includes('width:100%'), 'success rate 1 fills the full track');
  assert.ok(html.includes('width:50%;background-color:#2563eb'), 'relative TTFT scale uses the metric max');

  assert.ok(html.includes('No sample'));
  assert.ok(html.includes('Missing samples:'));
  assert.ok(!html.includes('No fresh samples'));
  assert.ok(html.includes('Samples this round:'));
  assertNoExternalResources(html);
});

test('no-sample decision explains missing decision evidence and server detail', async () => {
  await i18n.changeLanguage('en');
  const html = render([
    {
      alias: 'quiet-route',
      strategy: 'adaptive',
      mode: 'live',
      reason: 'no_sample',
      reason_text: 'upstream has not reported fresh samples',
      active_index: 0,
      selected_index: null,
      candidates: [
        { index: 0, model: 'cold-model', metrics: null, missing_samples: ['ttft_ms', 'samples'] },
      ],
      samples: 0,
      missing_samples: ['ttft_ms', 'samples'],
      observed_at: null,
    },
    {
      alias: 'unknown-route',
      strategy: 'custom-strategy',
      mode: 'staged',
      reason: 'maintenance',
      reason_text: 'operator hold',
      candidates: [],
      samples: null,
      missing_samples: [],
      observed_at: null,
    },
  ]);

  assert.ok(html.includes('No sample'));
  assert.ok(html.includes('Not enough fresh samples to decide yet.'));
  assert.ok(html.includes('No fresh samples'));
  assert.ok(html.includes('Server detail:'));
  assert.ok(html.includes('upstream has not reported fresh samples'));
  assert.ok(html.includes('Missing samples:'));
  assert.ok(html.includes('custom-strategy'));
  assert.ok(html.includes('maintenance'));
  assert.ok(html.includes('operator hold'));
  assert.ok(html.includes('staged'));
  assert.ok(!html.includes('NaN'));
  assert.ok(!html.includes('undefined'));
  assert.ok(!html.includes('Invalid Date'));
  assertNoExternalResources(html);
});

test('empty state and Chinese copy stay concise and localized', async () => {
  await i18n.changeLanguage('zh');
  try {
    const emptyHtml = render([]);
    assert.ok(emptyHtml.includes('role="status"'));
    assert.ok(emptyHtml.includes('暂无路由决策'));
    assert.ok(emptyHtml.includes('0 条'));
    assertNoExternalResources(emptyHtml);

    const html = render([
      baseDecision({
        alias: '中文路由',
        strategy: 'adaptive',
        mode: 'shadow',
        reason: 'spill',
        candidates: [
          {
            index: 0,
            account_id: 12,
            account_alias: '主力',
            model: '模型甲',
            metrics: { ttft_ms: 850, tokens_per_sec: 42.3, success_rate: 0.985, samples: 12 },
          },
          {
            index: 1,
            account_id: 13,
            model: '模型乙',
            shadow: true,
            missing_samples: ['success_rate', 'samples'],
          },
        ],
        samples: 12,
        missing_samples: ['success_rate'],
      }),
      baseDecision({
        alias: '实际路由',
        reason: 'failover',
        mode: 'live',
        selected_index: 0,
        candidates: [{ index: 0, model: '模型甲', metrics: { samples: 3, success_rate: 1 } }],
        missing_samples: [],
      }),
    ]);

    assert.ok(html.includes('路由决策'));
    assert.ok(html.includes('影子'));
    assert.ok(html.includes('实际'));
    assert.ok(html.includes('仅影子评估，不改变实际路由。'));
    assert.ok(html.includes('性能分流'));
    assert.ok(html.includes('影子建议'));
    assert.ok(html.includes('影子候选'));
    assert.ok(html.includes('当前主候选'));
    assert.ok(html.includes('计划选中'));
    assert.ok(html.includes('候选指标'));
    assert.ok(html.includes('TTFT 越低越好；tok/s 与成功率越高越好。'));
    assert.ok(html.includes('候选 1'));
    assert.ok(html.includes('账户 #12'));
    assert.ok(html.includes('缺样本'));
    assert.ok(html.includes('无样本'));
    assert.ok(html.includes('本轮样本'));
    assert.ok(html.includes('观察时间'));
    assert.ok(html.includes('2 条'));
    assert.ok(!html.includes('>Shadow<'));
    assert.ok(!html.includes('>Live<'));
    assertNoExternalResources(html);
  } finally {
    await i18n.changeLanguage('en');
  }
});

test('layout adapts to narrow screens and long identifiers without overflow', async () => {
  await i18n.changeLanguage('en');
  const longAlias = 'route-' + 'x'.repeat(120);
  const longModel = 'model-' + 'y'.repeat(120);
  const html = render([
    baseDecision({
      alias: longAlias,
      candidates: [
        {
          index: 0,
          account_id: 7,
          account_alias: 'a'.repeat(80),
          model: longModel,
          metrics: { ttft_ms: 999, tokens_per_sec: 1.2, success_rate: 0.999, samples: 100 },
        },
      ],
    }),
  ]);

  assert.ok(html.includes('min-w-0'));
  assert.ok(html.includes('break-words'));
  assert.ok(html.includes('flex-wrap'));
  assert.ok(html.includes('grid-cols-2'));
  assert.ok(html.includes('sm:grid-cols-4'));
  assert.ok(html.includes('overflow-hidden'));
  assert.ok(html.includes(longAlias));
  assert.ok(html.includes(longModel));
  assert.ok(html.includes('99.9%'));
  assert.ok(html.includes('100%'));
  assertNoExternalResources(html);
});

test('shadow pick is distinguished from the planned dispatch', async () => {
  await i18n.changeLanguage('en');
  const html = render([baseDecision({mode:'shadow', planned_index:1, selected_index:2})]);
  assert.ok(html.includes('Planned #2 · Shadow pick #3'));
});

test('cumulative shadow comparison and gate render as compact text, including when no spill is active', async () => {
  await i18n.changeLanguage('en');
  const html = render([
    baseDecision({
      alias: 'steady-route',
      reason: 'primary',
      selected_index: 0,
      planned_index: 0,
      shadow_stats: {
        spills: 18,
        compared: 7,
        different: 4,
        qualified: 2,
        estimated_saved_ms: 1460,
      },
      gate: 'qualified',
      estimated_gain_ms: 820,
      original_index: 1,
    }),
  ]);
  assert.ok(html.includes('data-testid="route-decision-shadow-summary"'));
  assert.ok(html.includes('Cumulative shadow comparison:'));
  assert.ok(html.includes('Spills'));
  assert.ok(html.includes('>18<'));
  assert.ok(html.includes('Comparable'));
  assert.ok(html.includes('>7<'));
  assert.ok(html.includes('Different'));
  assert.ok(html.includes('>4<'));
  assert.ok(html.includes('Qualified'));
  assert.ok(html.includes('>2<'));
  assert.ok(html.includes('Est. saved'));
  assert.ok(html.includes('1.5 s'));
  assert.ok(html.includes('In-memory counters, reset on restart or config change; estimate assumes 512 tokens, not measured.'));
  assert.ok(html.includes('Current gate:'));
  assert.ok(html.includes('Meets switch criteria'));
  assert.ok(html.includes('Estimated gain:'));
  assert.ok(html.includes('820 ms'));
  assert.ok(html.includes('Original plan #2'));
  assert.ok(html.includes('At least 5 complete samples per side in the last 10 minutes, and estimated savings ≥10% and ≥250 ms.'));
  assert.ok(!html.includes('NaN'));
  assert.ok(!html.includes('undefined'));
  assertNoExternalResources(html);
});

test('gate labels cover low gain and insufficient samples in English and Chinese', async () => {
  await i18n.changeLanguage('en');
  const en = render([
    baseDecision({ alias: 'low-gain', reason: 'primary', gate: 'low_gain', estimated_gain_ms: 120 }),
    baseDecision({ alias: 'few-samples', reason: 'no_sample', gate: 'insufficient_samples', estimated_gain_ms: 900 }),
    baseDecision({ alias: 'same', reason: 'primary', gate: 'same_target', estimated_gain_ms: 0 }),
    baseDecision({ alias: 'legacy', reason: 'primary' }),
  ]);
  assert.ok(en.includes('Gain below threshold'));
  assert.ok(en.includes('120 ms'));
  assert.ok(en.includes('Insufficient samples on both sides'));
  assert.ok(en.includes('900 ms'));
  assert.ok(en.includes('Same as planned target'));
  assert.equal((en.match(/data-testid="route-decision-shadow-summary"/g) ?? []).length, 3, 'legacy decision without new fields renders no summary');
  assert.ok(!en.includes('NaN'));
  assert.ok(!en.includes('undefined'));
  assertNoExternalResources(en);

  await i18n.changeLanguage('zh');
  try {
    const zh = render([
      baseDecision({
        alias: '中文累计',
        reason: 'primary',
        shadow_stats: {
          spills: 5,
          compared: 2,
          different: 1,
          qualified: 1,
          estimated_saved_ms: 420,
        },
        gate: 'qualified',
        estimated_gain_ms: 320,
        original_index: 0,
      }),
      baseDecision({ alias: '中文不足', reason: 'no_sample', gate: 'insufficient_samples', estimated_gain_ms: 80 }),
      baseDecision({ alias: '中文低收益', reason: 'primary', gate: 'low_gain' }),
      baseDecision({ alias: '中文同目标', reason: 'primary', gate: 'same_target' }),
      baseDecision({ alias: '旧响应', reason: 'primary' }),
    ]);
    assert.ok(zh.includes('当前门槛结论'));
    assert.ok(zh.includes('符合切换条件'));
    assert.ok(zh.includes('本次估算节省'));
    assert.ok(zh.includes('320 ms'));
    assert.ok(zh.includes('原计划 #1'));
    assert.ok(zh.includes('双侧近 10 分钟各至少 5 个完整样本，且估算节省 ≥ 10% 且 ≥ 250 ms。'));
    assert.ok(zh.includes('影子累计对照'));
    assert.ok(zh.includes('累计溢出'));
    assert.ok(zh.includes('可对照'));
    assert.ok(zh.includes('建议不同'));
    assert.ok(zh.includes('符合条件'));
    assert.ok(zh.includes('累计估算节省'));
    assert.ok(zh.includes('420 ms'));
    assert.ok(zh.includes('内存统计，重启或改配置重置；估算基于 512 tokens，非实测。'));
    assert.ok(zh.includes('双侧样本不足'));
    assert.ok(zh.includes('收益不足'));
    assert.ok(zh.includes('建议与原计划相同'));
    assert.ok(zh.includes('80 ms'));
    assert.equal((zh.match(/data-testid="route-decision-shadow-summary"/g) ?? []).length, 4);
    assert.ok(!zh.includes('NaN'));
    assert.ok(!zh.includes('undefined'));
    assertNoExternalResources(zh);
  } finally {
    await i18n.changeLanguage('en');
  }
});

test('candidate details distinguish cooldown from an unavailable account or protocol', async () => {
  await i18n.changeLanguage('zh');
  const html = render([baseDecision({ candidates: [
    { index: 0, model: 'a', blocked_by: 'cooldown' },
    { index: 1, model: 'b' },
    { index: 2, model: 'c', blocked_by: 'account_or_protocol' },
  ] })]);
  assert.match(html, /请求冷却中/);
  assert.match(html, /账户或协议不可用/);
});

test('quota preferences explain the shadow pick without implying a live switch', async () => {
  await i18n.changeLanguage('zh');
  const html = render([baseDecision({ mode: 'shadow', reason: 'quota_preference', selected_index: 1, planned_index: 0, candidates: [
    { index: 0, model: 'a', quota: 'model_exhausted' },
    { index: 1, model: 'b', quota: 'unknown' },
    { index: 2, model: 'c', quota: 'account_exhausted' },
  ] })]);
  for (const text of ['额度避让', '模型额度耗尽', '额度未知', '账户额度耗尽', '保留兜底']) assert.ok(html.includes(text), text);
});

test('dispatch outcome is distinct from plan and does not claim timeout replay', async () => {
  await i18n.changeLanguage('zh');
  const html = render([baseDecision({ planned_index: 1, actual_index: 0, dispatch_status: 'response' })]);
  assert.ok(html.includes('计划派发 #2 · 实际响应 #1'));
  const failed = render([baseDecision({ reason: 'first_token_escape', planned_index: 0, actual_index: 0, dispatch_status: 'failed' })]);
  assert.ok(failed.includes('最后尝试 #1（失败）'));
  assert.ok(!failed.includes('已改派'));
});

test('stream outcomes and history are separate from initial dispatch', async () => {
  await i18n.changeLanguage('zh');
  for (const [status, label] of Object.entries({completed:'流已完成', failed:'上游失败', truncated:'流被截断', cancelled:'客户端取消'})) {
    const html = render([baseDecision({ planned_index: 0, actual_index: 0, dispatch_status: `stream_${status}` })]);
    assert.ok(html.includes(`${label} #1`));
    assert.ok(html.includes('决策历史'));
  }
});
