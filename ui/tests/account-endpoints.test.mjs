import test from 'node:test';
import assert from 'node:assert/strict';
import { endpointPayload } from '../src/lib/account-endpoints.ts';

const enabled = { chat: true, responses: true, messages: false };
test('endpoint payload retains configured URLs but never submits a manual protocol default', () => {
  const data = { category: 'custom', default_protocol: 'responses', chat_endpoint: ' chat ',
    responses_endpoint: ' responses ', messages_endpoint: 'messages' };
  assert.deepEqual(endpointPayload(data, enabled), { chat_endpoint: 'chat', responses_endpoint: 'responses',
    messages_endpoint: null });
  for (const category of ['codex', 'gemini-pro']) {
    assert.deepEqual(endpointPayload({ ...data, category }, enabled), { chat_endpoint: null,
      responses_endpoint: null, messages_endpoint: null });
  }
});
