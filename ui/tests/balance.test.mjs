import { test } from 'node:test';
import assert from 'node:assert/strict';
import { groupWindows, windowTime } from '../src/lib/balance.ts';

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
