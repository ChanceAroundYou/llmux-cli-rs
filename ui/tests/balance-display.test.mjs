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

const { BalanceDetails } = await server.ssrLoadModule('/src/components/shared/BalanceDisplay.tsx');
const render = balance => renderToStaticMarkup(React.createElement(BalanceDetails, { balance }));

test('wallet rows and detail render when there are no usage windows', () => {
  const html = render({
    ok: true,
    summary: '$12.34',
    detail: 'Wallet balance and billing status',
    rows: [
      { label: 'Available', value: '$12.34' },
      { label: 'Spent this month', value: '$3.21' },
    ],
  });
  assert.match(html, /Available/);
  assert.match(html, /\$12\.34/);
  assert.match(html, /Spent this month/);
  assert.match(html, /Wallet balance and billing status/);
});

test('usage windows and billing rows share the same details renderer', () => {
  const html = render({
    ok: true,
    windows: [{ label: 'legacy · unused', group: 'Model X', period: 'daily', remaining_percent: 62 }],
    rows: [{ label: 'Tokens', value: '1,234' }],
  });
  assert.match(html, /Model X/);
  assert.match(html, /今日/);
  assert.match(html, /62%/);
  assert.match(html, /Tokens/);
});

test('cache age and stale refresh failures are visible in expanded details', () => {
  const html = render({
    ok: true,
    rows: [{ label: 'Available', value: '$4.00' }],
    cached_at: 1798290000000,
    stale: true,
    refresh_failed: true,
  });
  assert.match(html, /刷新失败，当前显示缓存/);
  assert.match(html, /12月26日/);
});

test('English cache and window labels preserve the provider detail', () => {
  const balance = { ok: true, detail: '原始诊断', refresh_failed: true, cached_at: 1798290000000,
    windows: ['reset', 'expiry'].map(time_kind => ({ label: time_kind, remaining_percent: 50,
      resets_at: 1798290000000, time_kind })) };
  const html = renderToStaticMarkup(React.createElement(BalanceDetails, { balance, language: 'en-US' }));
  assert.match(html, /Refresh failed, showing cached data/);
  assert.match(html, /Resets at \d{2}\/\d{2}/);
  assert.match(html, /Expires at \d{2}\/\d{2}/);
  assert.match(html, /原始诊断/);
});

test('subscription windows do not repeat cached summaries and missing times are explicit', () => {
  const html = render({ provider: 'antigravity', ok: true, detail: '模型组共享额度',
    windows: [{ label: 'Gemini Models · 5小时', remaining_percent: 80 },
      { label: 'Claude and GPT models · 本周', remaining_percent: 0 }],
    rows: [{ label: 'Gemini Models', value: '5小时 80%' }] });
  assert.doesNotMatch(html, /模型组共享额度/);
  assert.equal((html.match(/Gemini Models/g) ?? []).length, 1);
  assert.match(html, /时间未提供/);
  assert.equal((html.match(/grid-cols-\[5\.5rem_3\.5rem_minmax\(0,1fr\)\]/g) ?? []).length, 2);
  const codex = render({ provider: 'chatgpt', ok: true, detail: '本周余 93%',
    windows: [{ label: '本周', percent: 93 }], rows: [{ label: '额度余额', value: '$5' }] });
  assert.doesNotMatch(codex, /本周余/);
  assert.match(codex, /额度余额/);
});
