// Run with node --test tests/models-store.test.mjs from ui/.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'vite';

const server = await createServer({ configFile: false, resolve: { alias: { '@': new URL('../src', import.meta.url).pathname } }, server: { middlewareMode: true, hmr: false, watch: null }, optimizeDeps: { noDiscovery: true } });
const { useModelsStore: store } = await server.ssrLoadModule('/src/stores/models.ts');
const original = globalThis.fetch;
after(async () => { globalThis.fetch = original; await server.close(); });
const snapshot = 'event: snapshot\ndata: {"data":[{"id":"cached"}]}\n\n';
const done = 'event: done\ndata: {}\n\n';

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
  await store.getState().streamModels();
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
    await store.getState().saveAggregateAlias('test', [], 180, true, 'chat', 75, {split:true,maxSpillPct:20}, id);
  }
  assert.equal(posts[0].create, true);
  assert.equal(posts[1].id, 37);
  assert.ok(!posts[1].create);
  assert.equal(posts[1].first_byte_timeout_secs, 75);
  assert.equal(posts[1].adaptive_max_spill_pct, 20);
});
