// Run with node --test tests/models-store.test.mjs from ui/.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'vite';

const server = await createServer({ configFile: false, resolve: { alias: { '@': new URL('../src', import.meta.url).pathname } }, server: { middlewareMode: true, hmr: false, watch: null }, optimizeDeps: { noDiscovery: true } });
const { useModelsStore: store } = await server.ssrLoadModule('/src/stores/models.ts');
const { useAccountsStore: accountsStore } = await server.ssrLoadModule('/src/stores/accounts.ts');
const original = globalThis.fetch;
after(async () => { globalThis.fetch = original; await server.close(); });
const snapshot = 'event: snapshot\ndata: {"data":[{"id":"cached"}]}\n\n';
const done = 'event: done\ndata: {}\n\n';

test('models and accounts stores share a single account request and models omit credentials', async () => {
  const paths = [];
  globalThis.fetch = async path => {
    paths.push(String(path));
    return Response.json([{ id: 9, alias: 'acct', api_key: 'secret', balance_auth: 'private', balance_snapshot: { valid_until_ms: 100, balance: 3 } }]);
  };
  accountsStore.setState({ accounts: [] });
  store.setState({ accounts: [] });
  await accountsStore.getState().fetchAccounts(true);
  await store.getState().fetchAccounts();
  assert.deepEqual(paths, ['/api/accounts?include_balance=true']);
  assert.equal(store.getState().accounts[0].api_key, undefined);
  assert.equal(store.getState().accounts[0].balance_snapshot, undefined);
  assert.equal(accountsStore.getState().accounts[0].api_key, 'secret');
  await store.getState().fetchAccounts();
  assert.equal(paths.length, 1);
});

test('compact summary expands account limits into health rows', async () => {
  const paths = [];
  globalThis.fetch = async path => {
    paths.push(String(path));
    return Response.json({
      accounts: [{ id: 8, alias: 'acct', api_key: 'secret', balance_auth: 'private', balance_snapshot: { internal: true } }],
      health: [{ account_id: 8, model: 'm', success: true, latency: 12 }],
      accountLimits: { '8': { limits_cache: { monthly: 5 }, limits_cache_updated_at: '2026-01-01T00:00:00Z' } },
    });
  };
  await store.getState().fetchSummary();
  assert.deepEqual(paths, ['/api/models/summary?compact=true']);
  assert.deepEqual(store.getState().healthCache[0].limits_cache, { monthly: 5 });
  assert.equal(store.getState().healthCache[0].limits_cache_updated_at, '2026-01-01T00:00:00Z');
  assert.equal(store.getState().accounts[0].api_key, undefined);
  assert.equal(store.getState().accounts[0].balance_auth, undefined);
  assert.equal(store.getState().accounts[0].balance_snapshot, undefined);
});

test('account store force reads bypass the shared snapshot cache', async () => {
  const paths = [];
  globalThis.fetch = async path => {
    paths.push(String(path));
    return Response.json([{ id: 4, alias: `v${paths.length}` }]);
  };
  accountsStore.setState({ accounts: [] });
  await accountsStore.getState().fetchAccounts();
  await accountsStore.getState().fetchAccounts();
  await accountsStore.getState().fetchAccounts(true);
  assert.equal(paths.length, 2);
});


test('targeted account model refresh updates only the requested owner', async () => {
  const account = { id: 42, alias: 'target' };
  store.setState({ accounts: [], availableModels: [
    { id: 'old', owned_by: 'target' }, { id: 'keep', owned_by: 'other' },
  ] });
  const stream = 'event: snapshot\ndata: {"data":[{"id":"new","owned_by":"target"},{"id":"ignored","owned_by":"other"}]}\n\nevent: account\ndata: {"account_id":42,"alias":"target","models":[{"id":"newer","owned_by":"target"}]}\n\nevent: done\ndata: {}\n\n';
  let path = '';
  globalThis.fetch = async url => { path = String(url); return new Response(stream); };
  await store.getState().refreshAccountModels(42, account.alias);
  assert.equal(path, '/api/models/available/stream?accounts=42&force=true');
  assert.deepEqual(store.getState().availableModels.map(model => [model.id, model.owned_by]), [['keep','other'],['newer','target']]);
});


test('server errors and premature EOF retain the snapshot without forcing another refresh', async () => {
  for (const tail of ['', 'event: error\ndata: {"error":"offline"}\n\n' + done]) {
    let calls = 0;
    globalThis.fetch = async () => { calls++; return new Response(snapshot + tail); };
    await store.getState().streamModels(true);
    assert.ok(store.getState().error);
    assert.equal(store.getState().availableModels[0].id, 'cached');
    assert.equal(calls, 1);
  }
});

test('concurrent model snapshot requests share one in-flight GET', async () => {
  let release;
  let calls = 0;
  globalThis.fetch = () => {
    calls++;
    return new Promise(resolve => { release = resolve; });
  };
  const first = store.getState().fetchModels();
  const second = store.getState().fetchModels();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls, 1);
  release(Response.json([{id:'shared'}]));
  await Promise.all([first, second]);
  assert.equal(store.getState().availableModels[0].id, 'shared');
});

test('concurrent non-forced model streams share one request', async () => {
  let release;
  let calls = 0;
  globalThis.fetch = () => {
    calls++;
    return new Promise(resolve => { release = resolve; });
  };
  const first = store.getState().streamModels();
  const second = store.getState().streamModels();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls, 1);
  release(new Response(snapshot + done));
  await Promise.all([first, second]);
});

test('only a pre-snapshot failure needs the GET fallback', async () => {
  const paths = [];
  globalThis.fetch = async path => {
    paths.push(path);
    return path.includes('stream') ? new Response('', {status: 503}) : Response.json([{id:'fallback'}]);
  };
  await store.getState().streamModels();
  assert.equal(paths.length, 2);
  assert.equal(store.getState().availableModels[0].id, 'fallback');
  assert.ok(store.getState().error);
});

test('a superseded request cannot overwrite newer results', async () => {
  let release;
  globalThis.fetch = () => new Promise(resolve => { release = resolve; });
  const old = store.getState().streamModels();
  globalThis.fetch = async () => new Response((snapshot + done).replace('cached','new').replaceAll('\n','\r\n'));
  await store.getState().streamModels(true);
  release(new Response(snapshot + done));
  await old;
  assert.equal(store.getState().availableModels[0].id, 'new');
  assert.equal(store.getState().error, null);
});

test('aggregate create and edit explicitly identify their intent, including overwrite', async () => {
  const posts = [];
  globalThis.fetch = async (_, init) => {
    if (init?.method === 'POST') posts.push(JSON.parse(init.body));
    return Response.json([]);
  };
  for (const id of [undefined, 37]) {
    await store.getState().saveAggregateAlias('test', [], 180, true, 75, {split:true,maxSpillPct:20}, id);
  }
  assert.equal(posts[0].create, true);
  assert.ok(posts.every(post => !('upstream_api' in post)));
  assert.equal(posts[1].id, 37);
  assert.ok(!posts[1].create);
  assert.equal(posts[1].first_byte_timeout_secs, 75);
  assert.equal(posts[1].adaptive_max_spill_pct, 20);
});

test('summary refresh keeps only the newest routing decision and supports legacy responses', async () => {
  let release;
  globalThis.fetch = () => new Promise(resolve => { release = resolve; });
  const pending = store.getState().fetchSummary();
  const decisions = [{alias: 'latest', mode: 'shadow'}];
  globalThis.fetch = async () => Response.json({route_decisions: decisions, aliases:[{alias:'latest'}]});
  await store.getState().fetchSummary();
  release(Response.json({route_decisions: [{alias:'obsolete'}]}));
  await pending;
  assert.deepEqual(store.getState().routeDecisions, decisions);
  assert.equal(store.getState().aliases[0].alias, 'latest');
  globalThis.fetch = async () => Response.json({aliases:[]});
  await store.getState().fetchSummary();
  assert.deepEqual(store.getState().routeDecisions, []);
});

test('failed scoped refresh never falls back to a global snapshot', async () => {
  const paths = [];
  globalThis.fetch = async path => { paths.push(path); return new Response('', {status:503}); };
  await store.getState().refreshAccountModels(42, 'target');
  assert.deepEqual(paths, ['/api/models/available/stream?accounts=42&force=true']);
});

test('legacy fan-out cannot replace a newer successful summary', async () => {
  const releases = [];
  accountsStore.setState({accounts: []});
  const paths = [];
  globalThis.fetch = async path => {
    paths.push(path);
    if (path === '/api/models/summary?compact=true') return new Response('', {status:404});
    return new Promise(resolve => releases.push(() => resolve(Response.json([{alias:'old'}]))));
  };
  const old = store.getState().fetchSummary();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(paths, ['/api/models/summary?compact=true', '/api/models/aliases', '/api/aggregate-aliases', '/api/accounts']);
  globalThis.fetch = async () => Response.json({aliases:[{alias:'new'}]});
  await store.getState().fetchSummary();
  releases.forEach(finish => finish());
  await old;
  assert.equal(store.getState().aliases[0].alias, 'new');
});

test('same-name cards toggle only the selected account without a forced refresh', async () => {
  const calls = [];
  store.setState({accounts:[{id:1,alias:'a'},{id:2,alias:'b'}], availableModels:[{id:'m',owned_by:'a'},{id:'m',owned_by:'b'}]});
  globalThis.fetch = async (path, init) => { calls.push(path); return Response.json({...JSON.parse(init?.body || '{}'),success:true}); };
  for (const flag of [true,false]) {
    await store.getState().setModelDisabled(2,'m',flag);
    assert.equal(store.getState().availableModels[1]?.disabled,flag);
    assert.ok(!store.getState().availableModels[0].disabled);
  }
  assert.equal(calls.length,2);
});

test('a late SSE account update cannot undo a successful card toggle', async () => {
  store.setState({accounts:[{id:2,alias:'b'}]});
  let release;
  globalThis.fetch = async path => path.endsWith('/disabled') ? Response.json({success:true}) :
    new Promise(resolve => { release = resolve; });
  const pending = store.getState().streamModels(false);
  await store.getState().setModelDisabled(2,'m',true);
  const update = 'event: account\ndata: {"alias":"b","models":[{"id":"m","owned_by":"b","disabled":false}]}\n\n';
  release(new Response(snapshot + update + done));
  await pending;
  assert.equal(store.getState().availableModels.find(m=>m.id==='m').disabled,true);
  globalThis.fetch = async () => new Response(snapshot + update + done);
  await store.getState().streamModels(false);
  assert.equal(store.getState().availableModels.find(m=>m.id==='m').disabled,false);
});

test('pinning a candidate sends a single mutation with its index', async () => {
  const writes = [];
  globalThis.fetch = async (path, init) => {
    if (init?.method === 'POST') writes.push([path, JSON.parse(init.body)]);
    return Response.json([]);
  };
  await store.getState().setAggregateLock(7, true, 0);
  assert.deepEqual(writes, [['/api/aggregate-aliases/7/lock', { locked: true, active: 0 }]]);
});
