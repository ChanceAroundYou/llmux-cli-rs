// Run with node --test tests/accounts-store.test.mjs from ui/.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'vite';

const server = await createServer({ configFile: false, resolve: { alias: { '@': new URL('../src', import.meta.url).pathname } }, server: { middlewareMode: true, hmr: false, watch: null }, optimizeDeps: { noDiscovery: true } });
const { useAccountsStore: store } = await server.ssrLoadModule('/src/stores/accounts.ts');
const original = globalThis.fetch;
after(async () => { globalThis.fetch = original; await server.close(); });

test('post-edit list wins even when an older read completes last', async () => {
  let release;
  globalThis.fetch = () => new Promise(resolve => { release = resolve; });
  const old = store.getState().fetchAccounts();
  const calls = [];
  globalThis.fetch = async (_, init) => {
    calls.push(init?.method ?? 'GET');
    return Response.json([{id:1,alias:'new'}]);
  };
  const edit = store.getState().updateAccount(1, {alias:'new'});
  await new Promise(resolve => setImmediate(resolve));
  release(Response.json([{id:1,alias:'old'}]));
  await Promise.all([old,edit]);
  assert.deepEqual(calls, ['PUT','GET']);
  assert.equal(store.getState().accounts[0].alias, 'new');
  await store.getState().fetchAccounts();
  assert.equal(calls.length,2);
});
