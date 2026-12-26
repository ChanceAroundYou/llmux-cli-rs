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

test('create and edit share endpoint rules but omit blank edit credentials', async () => {
  const { accountPayload } = await import('../src/lib/account-endpoints.ts');
  const form = { alias: 'demo', category: 'custom', chat_endpoint: ' url ', responses_endpoint: '',
    messages_endpoint: '', balance_provider: 'newapi', balance_auth: '', api_key: '' };
  const edit = accountPayload(form, enabled, 'edit');
  assert.equal(edit.chat_endpoint, 'url');
  assert.ok(!('api_key' in edit) && !('balance_auth' in edit));
  assert.equal(accountPayload(form, enabled, 'create').balance_auth, '');
  const changed = { ...form, category: 'codex', api_key: 'unused', balance_auth: 'entered' };
  const fixed = accountPayload(changed, enabled, 'edit');
  assert.equal(fixed.chat_endpoint, null);
  assert.ok(!('api_key' in fixed));
  assert.equal(fixed.balance_auth, 'entered');
  assert.ok(!('balance_auth' in accountPayload({ ...changed, balance_provider: 'none' }, enabled, 'edit')));
});
