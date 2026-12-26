import test from 'node:test';
import assert from 'node:assert/strict';
import { toggleEndpoint, endpointPayload } from '../src/lib/account-endpoints.ts';

const enabled = { chat: true, responses: true, messages: false };
test('disabling the default selects the remaining endpoint', () => {
  const next = toggleEndpoint(enabled, 'chat', 'chat', false);
  assert.equal(next.default_protocol, 'responses');
  assert.equal(toggleEndpoint(next.enabled, 'responses', 'responses', false).default_protocol, '');
  assert.equal(toggleEndpoint(enabled, 'responses', 'messages', true).default_protocol, 'responses');
});

test('custom URLs are trimmed; disabled and fixed endpoints never submit stale URLs', () => {
  const data = { category: 'custom', default_protocol: 'responses', chat_endpoint: ' chat ',
    responses_endpoint: ' responses ', messages_endpoint: 'messages' };
  assert.deepEqual(endpointPayload(data, enabled), { chat_endpoint: 'chat', responses_endpoint: 'responses',
    messages_endpoint: null, default_protocol: 'responses' });
  for (const [category, protocol] of [['codex','responses'], ['gemini-pro','chat']]) {
    assert.deepEqual(endpointPayload({ ...data, category }, enabled), { chat_endpoint: null,
      responses_endpoint: null, messages_endpoint: null, default_protocol: protocol });
  }
});
