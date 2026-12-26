import { test } from 'node:test';
import assert from 'node:assert/strict';
import { balanceUrl, groupWindows, parseBalanceResponse, remainingPercent, windowTime } from '../src/lib/balance.ts';

test('account first, model windows stay together and sort by period', () => {
  const labels = ['本周', 'A · 每周', 'B · 5小时', 'A · 5 小时', 'B · 本周'];
  const groups = groupWindows(labels.map(label => ({ label, percent: 25 })));
  assert.deepEqual(groups.map(g => [g.group, ...g.windows.map(w => w.phase)]), [
    ['', '本周'], ['A', '5小时', '本周'], ['B', '5小时', '本周'],
  ]);
});

test('quota resets are not plan expirations', () => {
  assert.equal(windowTime('12:00'), '重置于 12:00');
  assert.equal(windowTime('12:00', 'expiry'), '过期于 12:00');
  assert.equal(windowTime(''), '—');
});

test('structured group and period take precedence over legacy labels', () => {
  const groups = groupWindows([
    { label: 'old · bogus', group: 'Model A', period: 'weekly', percent: 12, remaining_percent: 88 },
    { label: 'old · bogus', group: 'Model A', period: 'five_hour', percent: 20, remaining_percent: 80 },
    { label: 'old · bogus', group: 'Model B', period: 'custom', percent: 6, remaining_percent: 94 },
  ]);
  assert.deepEqual(groups.map(g => [g.group, ...g.windows.map(w => w.phase)]), [
    ['Model A', '5小时', '本周'], ['Model B', '自定义'],
  ]);
  assert.equal(remainingPercent(groups[0].windows[0]), 80);
  assert.equal(remainingPercent({ label: 'quota', remaining_percent: 42 }), 42);
});

test('structured period values receive stable labels and ordering', () => {
  const groups = groupWindows(['custom', 'monthly', 'rolling', 'daily', 'weekly', 'five_hour'].map(period => ({
    label: 'legacy label', group: 'Account', period, remaining_percent: 100,
  })));
  assert.deepEqual(groups[0].windows.map(w => w.phase), ['5小时', '今日', '滚动', '本周', '本月', '自定义']);
});

test('legacy labels still provide period, group, and remaining percentage fallback', () => {
  const [group] = groupWindows([{ label: 'Gemini · 每周', percent: 35 }]);
  assert.equal(group.group, 'Gemini');
  assert.equal(group.windows[0].phase, '本周');
  assert.equal(remainingPercent(group.windows[0]), 35);
});

test('default balance reads use cache and manual refresh bypasses it', () => {
  assert.equal(balanceUrl(42), '/api/accounts/42/balance');
  assert.equal(balanceUrl(42, true), '/api/accounts/42/balance?force=true');
});

test('balance response keeps server cache metadata in milliseconds', () => {
  const result = parseBalanceResponse({
    balance: { provider: 'wallet', ok: true, rows: [] },
    cached_at: 1798290000123,
    stale: true,
    refresh_failed: true,
  });
  assert.equal(result.cached_at, 1798290000123);
  assert.equal(result.stale, true);
  assert.equal(result.refresh_failed, true);
  assert.equal(result.provider, 'wallet');
});

test('custom and legacy hour windows preserve exact durations', () => {
  const [group] = groupWindows([
    { label: '115小时', period: 'custom', percent: 60 },
    { label: '25小时', percent: 70 }, { label: '5小时', percent: 90 },
  ]);
  assert.deepEqual(group.windows.map(w => [w.phase, w.period]), [
    ['5小时', 'five_hour'], ['115小时', 'custom'], ['25小时', 'custom'],
  ]);
});

test('cached OpenCode usage is converted once to remaining quota', () => {
  const result = parseBalanceResponse({ balance: { provider: 'opencode', windows: [
    { label: '本周已用', percent: 20 }, { label: '滚动已用', percent: 100, remaining_percent: 0 },
  ] } });
  assert.deepEqual(result.windows.map(remainingPercent), [80, 0]);
});


test('account and alias labels describe cache freshness, not quota availability', async () => {
  const { balanceStatusLabel } = await import('../src/lib/balance.ts');
  assert.equal(balanceStatusLabel('fresh', 'zh'), '余额已更新');
  assert.equal(balanceStatusLabel('refresh_failed', 'zh'), '余额刷新失败，显示缓存');
  assert.equal(balanceStatusLabel('stale', 'en'), 'Balance cache expired');
  assert.equal(balanceStatusLabel('unknown', 'en'), '');
  assert.equal(balanceStatusLabel(undefined, 'zh'), '');
  assert.equal(balanceStatusLabel('fresh', 'zh', { ok: false }), '余额查询失败');
  assert.equal(balanceStatusLabel('failed', 'zh', { ok: true, windows: [{ exceeded: true }] }), '余额已更新');
});
