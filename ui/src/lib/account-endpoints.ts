export const PROTOCOLS = ['chat', 'responses', 'messages'] as const;
export type Protocol = typeof PROTOCOLS[number];
export type EndpointData = Record<`${Protocol}_endpoint`, string> & { category: string };

export function endpointPayload(data: EndpointData, enabled: Record<Protocol, boolean>) {
  const fixed = data.category === 'codex' || data.category === 'gemini-pro';
  const url = (p: Protocol) => !fixed && enabled[p] ? data[`${p}_endpoint`].trim() || null : null;
  return { chat_endpoint: url('chat'), responses_endpoint: url('responses'), messages_endpoint: url('messages') };
}
