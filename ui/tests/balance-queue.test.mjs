import test from 'node:test';
import assert from 'node:assert/strict';
import { setImmediate as tick } from 'node:timers/promises';
import { balanceQueue } from '../src/lib/balance-queue.ts';

const account = id => ({id, balance_provider:'codex'});
function setup() {
  const calls = [], events = [];
  const queue = balanceQueue((id, force, signal) => new Promise((resolve, reject) => {
    calls.push({id, force, signal, resolve, reject});
  }), (id, state) => events.push({id, ...state}));
  return {queue, calls, events};
}

test('initial balance requests are bounded, deduplicated and manual work takes priority', async () => {
  const {queue, calls} = setup();
  const accounts = Array.from({length: 12}, (_, i) => account(i));
  queue.sync(accounts);
  queue.sync(accounts);
  assert.equal(calls.length, 2);
  queue.refresh(11);
  calls[0].resolve({ok:true});
  await tick();
  assert.equal(calls[2].id, 11);
  assert.equal(calls[2].force, true);
  for (let i=1; i<12; i++) { calls[i].resolve({ok:true}); await tick(); }
  queue.sync(accounts);
  assert.equal(calls.length, 12);
  assert.equal(new Set(calls.map(c=>c.id)).size, 12);
});

test('edit or login replaces in-flight work; late unsupported and success results cannot win', async () => {
  const {queue, calls, events} = setup();
  queue.sync([account(1)]);
  queue.sync([account(1)], 1);
  assert.ok(calls[0].signal.aborted);
  calls[1].resolve({ok:true, summary:'new'});
  await tick();
  calls[0].resolve(null);
  await tick();
  assert.equal(events.at(-1).balance.summary, 'new');
  queue.refresh(1);
  queue.sync([{...account(1),balance_provider:'none'}]);
  calls[2].resolve({ok:true});
  await tick();
  assert.ok(events.at(-1).unsupported);
  queue.sync([account(1)]);
  assert.equal(calls.length,4);
});

test('same-size replacement, unsupported cache and unmount cancellation', async () => {
  const {queue, calls, events} = setup();
  queue.sync([account(1)]);
  calls[0].resolve(null);
  await tick();
  queue.sync([account(1)]);
  queue.sync([account(2)]);
  assert.deepEqual(calls.map(c=>c.id), [1,2]);
  const count = events.length;
  queue.clear();
  assert.ok(calls[1].signal.aborted);
  calls[1].resolve({ok:true});
  await tick();
  assert.equal(events.length, count);
});

test('rejection frees capacity and repeated manual retry preserves the previous result', async () => {
  const {queue, calls, events} = setup();
  queue.sync([1,2,3].map(account));
  calls[0].reject(new Error('offline'));
  await tick();
  assert.equal(calls[2].id, 3);
  queue.refresh(1);
  queue.refresh(1);
  calls[1].resolve({ok:true});
  await tick();
  assert.equal(events.at(-1).balance.error, 'offline');
  assert.equal(events.at(-1).loading, true);
  calls[3].resolve({ok:true});
  calls[2].resolve({ok:true});
  await tick();
  assert.equal(calls.length, 4);
  assert.equal(events.findLast(e => e.id === 1).balance.ok, true);
});

test('remount waits for cancelled slots and ignores aborted failures', async () => {
  const {queue, calls, events} = setup();
  queue.sync([1,2,3].map(account));
  queue.clear();
  queue.sync([account(1)]);
  assert.equal(calls.length, 2);
  calls[0].reject(new DOMException('cancelled', 'AbortError'));
  calls[1].resolve(null);
  await tick();
  assert.deepEqual(calls.map(c => c.id), [1,2,1]);
  assert.ok(events.every(e => e.loading && !e.balance));
});

test('12 warm snapshots need zero requests; expired snapshots fall back and manual work wins', async () => {
  const {queue,calls,events} = setup();
  const warm = Array.from({length:12}, (_,i) => ({...account(i), balance_snapshot:{
    balance:{ok:true,provider:'codex',summary:'warm'},valid_until_ms:Date.now()+60000,
  }}));
  queue.sync(warm);
  assert.equal(calls.length,0);
  assert.equal(events.length,12);
  assert.equal(events[0].balance.summary,'warm');
  queue.refresh(0);
  calls[0].resolve({ok:true,summary:'manual'});
  await tick();
  queue.sync(warm);
  assert.equal(events.at(-1).balance.summary,'manual');
  queue.clear();
  warm[2].balance_snapshot.valid_until_ms = Date.now();
  queue.sync(warm);
  assert.deepEqual(calls.map(c=>[c.id,c.force]),[[0,true],[2,false]]);
});

test('filtering defers hidden automatic work without losing completed results', async () => {
  const {queue,calls} = setup();
  const accounts = [1,2,3,4].map(account);
  queue.sync(accounts, undefined, new Set([3]));
  assert.deepEqual(calls.map(c => c.id), [3]);
  calls[0].resolve({ok:true});
  await tick();
  queue.sync(accounts, undefined, new Set([2,3,4]));
  assert.deepEqual(calls.map(c => c.id), [3,2,4]);
});
