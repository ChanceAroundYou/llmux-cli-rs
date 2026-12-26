import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import ts from 'typescript';
import vm from 'node:vm';

const page = readFileSync(new URL('../src/routes/logs.tsx', import.meta.url), 'utf8');
const source = `${page.slice(page.indexOf('const formatProtocolPath ='), page.indexOf('const PAGE_SIZE ='))}\n${page.slice(page.indexOf('const fetchLogs ='), page.indexOf('const resetPage ='))}`;
const js = ts.transpile(source, { target: ts.ScriptTarget.ES2022 });

function load(streamMode, apiFetch, setTotal = () => {}) {
  const noop = () => {};
  const context = { streamMode, apiFetch, setTotal, URLSearchParams, AbortController,
    useCallback: fn => fn, useEffect: fn => fn(), setIsLoading: noop, setError: noop, setLogs: noop,
    PAGE_SIZE: 50, page: 1, range: 'all', statusFilter: 'all', modelFilter: '', keyId: null,
    selectedAccountId: null, aliasName: '', aliasKind: null };
  const result = vm.runInNewContext(js, context);
  result.formatProtocolPath = vm.runInNewContext('formatProtocolPath', context);
  return result;
}

test('log protocol path is optional and displayed only when present', () => {
  const { formatProtocolPath } = load('all', async () => ({ ok: false }));
  assert.equal(formatProtocolPath({ protocolPath: 'Messages → Responses · candidate 2' }), 'Messages → Responses · candidate 2');
  assert.equal(formatProtocolPath({}), '—');
});

test('stream filter is sent before pagination', () => {
  for (const [mode, expected] of [['stream', '1'], ['nonStream', '0'], ['all', null]]) {
    let params;
    load(mode, async url => { params = new URL(url, 'http://localhost').searchParams; return { ok: false }; });
    assert.equal(params.get('offset'), '50');
    assert.equal(params.get('is_stream'), expected);
  }
});

test('obsolete page cannot overwrite the latest count', async () => {
  let total = 2;
  const cleanup = load('stream', async () => ({ ok: true, json: async () => ({ total: 99 }) }), n => total = n);
  cleanup?.();
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(total, 2);
});
