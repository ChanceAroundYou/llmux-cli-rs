export const PROTOCOLS = ['chat', 'responses', 'messages'] as const;
export type Protocol = typeof PROTOCOLS[number];
export type EndpointData = Record<`${Protocol}_endpoint`, string> & { category: string };

export type FixedCategory = 'codex' | 'gemini-pro';

/// 该类别是否属于「上游地址由代码钉死」。是则返回它的类别键（用于展示哪几个
/// 协议 / 哪个地址），否则 null。
export const fixedEndpointCategory = (category: string): FixedCategory | null =>
  category === 'codex' || category === 'gemini-pro' ? (category as FixedCategory) : null;

// 需要网页登录凭据（Cookie/Token）而非 API Key 的余额查询类型。
export const COOKIE_KINDS = ['copilot', 'commandcode', 'opencode', 'opencode-go', 'opencode-zen', 'deepseek', 'chatgpt', 'openai', 'bailian', 'newapi'];

export function endpointPayload(data: EndpointData, enabled: Record<Protocol, boolean>) {
  const fixed = fixedEndpointCategory(data.category);
  const url = (p: Protocol) => !fixed && enabled[p] ? data[`${p}_endpoint`].trim() || null : null;
  return { chat_endpoint: url('chat'), responses_endpoint: url('responses'), messages_endpoint: url('messages') };
}

export function accountPayload<C extends string>(
  data: EndpointData & { category: C; alias: string; api_key: string; balance_provider: string; balance_auth: string },
  enabled: Record<Protocol, boolean>, mode: 'create' | 'edit',
) {
  const create = mode === 'create';
  const useKey = !fixedEndpointCategory(data.category) && (create || data.api_key);
  const auth = COOKIE_KINDS.includes(data.balance_provider) ? data.balance_auth : '';
  // Editing with empty fields must leave existing credentials untouched.
  return {
    alias: data.alias, category: data.category, balance_provider: data.balance_provider,
    ...endpointPayload(data, enabled),
    ...(useKey ? { api_key: data.api_key } : {}),
    ...(create || auth ? { balance_auth: auth } : {}),
  };
}
