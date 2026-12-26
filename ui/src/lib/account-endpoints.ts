export const PROTOCOLS = ['chat', 'responses', 'messages'] as const;
export type Protocol = typeof PROTOCOLS[number];
/// 固定端点账户提交时的默认协议：codex 只有 responses，gemini-pro 只有 chat，
/// 其余走用户选择。
const defaultProtocolFor = (category: string, fallback: string): string =>
  category === 'codex' ? 'responses' : category === 'gemini-pro' ? 'chat' : fallback;

type Enabled = Record<Protocol, boolean>;
export type EndpointData = Record<`${Protocol}_endpoint`, string> & { category: string; default_protocol: string };

export function toggleEndpoint(enabled: Enabled, current: string, protocol: Protocol, value: boolean) {
  const next = { ...enabled, [protocol]: value };
  const available = PROTOCOLS.filter(p => next[p]);
  return { enabled: next, default_protocol: available.find(p => p === current) ?? available[0] ?? '' };
}

export function endpointPayload(data: EndpointData, enabled: Enabled) {
  const fixed = data.category === 'codex' || data.category === 'gemini-pro';
  const url = (p: Protocol) => !fixed && enabled[p] ? data[`${p}_endpoint`].trim() || null : null;
  return { chat_endpoint: url('chat'), responses_endpoint: url('responses'), messages_endpoint: url('messages'),
    default_protocol: defaultProtocolFor(data.category, data.default_protocol) };
}
