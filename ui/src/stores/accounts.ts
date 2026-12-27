import { parseBalanceResponse } from '@/lib/balance';
import { create } from 'zustand';
import { apiFetch } from "@/lib/api";

export interface Account {
  balance_snapshot?: import('@/lib/balance-queue').BalanceSnapshot;
  balance_status?: import('@/lib/balance').BalanceStatus;
  id: number;
  alias: string;
  provider_id: string;
  category: 'custom' | 'codex' | 'zen' | 'gemini-pro' | string;
  api_key?: string | null;
  base_url: string | null;
  is_active: number;
  weight: number;
  notes: string | null;
  openai_compatible: number | null;
  created_at: string;
  chat_endpoint: string | null;
  responses_endpoint: string | null;
  messages_endpoint: string | null;
  balance_provider: string | null;
  balance_auth: string | null;
  // Activity (server-computed, read-only): rolling 5h/24h/7d + normalized score
  requests_5h?: number | null;
  requests_24h?: number | null;
  requests_7d?: number | null;
  activity_score?: number | null;
  activity_bucket?: number | null;
  balance_ok?: boolean | null;
  balance_tier?: number | null;
  // codex 账户是否已存 OAuth 凭据（codex_auth_json 非空）。界面用它决定
  // 「Codex 登录」按钮是「已登录，可重登」还是「待登录」。
  codex_configured?: boolean;
  // gemini-pro 账户是否已存 Google AI Pro 的 OAuth 凭据（gemini_auth_json 非空）。
  gemini_configured?: boolean;
}

interface AccountsState {
  accounts: Account[];
  isLoading: boolean;
  error: string | null;
  keys: Record<number, string>;
  fetchAccounts: (force?: boolean) => Promise<void>;
  fetchAccountKey: (id: number) => Promise<string | null>;
  addAccount: (account: { alias: string; provider_id: string; category?: 'custom' | 'codex' | 'zen' | 'gemini-pro'; api_key?: string; chat_endpoint?: string | null; responses_endpoint?: string | null; messages_endpoint?: string | null; balance_provider?: string; balance_auth?: string; openai_compatible?: number; skip_validation?: boolean }) => Promise<number>;
  updateAccount: (id: number, account: { alias?: string; provider_id?: string; category?: 'custom' | 'codex' | 'zen' | 'gemini-pro'; api_key?: string; chat_endpoint?: string | null; responses_endpoint?: string | null; messages_endpoint?: string | null; balance_provider?: string; balance_auth?: string; notes?: string; openai_compatible?: number; skip_validation?: boolean }) => Promise<void>;
  deleteAccount: (id: number) => Promise<void>;
  toggleActive: (id: number, currentStatus: number) => Promise<void>;
}

let _fetchedAt = 0;
let currentRead: AbortController | undefined;
let _inflight: Promise<Account[] | null> | null = null;

export function getFreshAccounts(): Account[] | null {
  return Date.now() - _fetchedAt < 60_000 && useAccountsStore.getState().accounts.length > 0
    ? useAccountsStore.getState().accounts
    : null;
}

/** Shared account snapshot used by both account and model stores. */
export function readAccounts(force = false): Promise<Account[] | null> {
  const fresh = !force && getFreshAccounts();
  if (fresh) return Promise.resolve(fresh);
  if (!force && _inflight) return _inflight;
  currentRead?.abort();
  const read = new AbortController();
  currentRead = read;
  _fetchedAt = 0;
  useAccountsStore.setState({ isLoading: true, error: null });
  const request = (async (): Promise<Account[] | null> => {
    try {
      const res = await apiFetch('/api/accounts?include_balance=true', { signal: read.signal });
      if (!res.ok) throw new Error('Failed to fetch accounts');
      const data = await res.json();
      if (read.signal.aborted) return null;
      for (const account of data) {
        const snapshot = account.balance_snapshot;
        if (snapshot) account.balance_snapshot = {
          valid_until_ms: snapshot.valid_until_ms, balance: parseBalanceResponse(snapshot),
        };
      }
      useAccountsStore.setState({ accounts: data, isLoading: false });
      _fetchedAt = Date.now();
      return data;
    } catch (err: any) {
      if (!read.signal.aborted) useAccountsStore.setState({ error: err.message, isLoading: false });
      return null;
    } finally {
      if (currentRead === read) {
        _inflight = null;
        currentRead = undefined;
      }
    }
  })();
  _inflight = request;
  return request;
}

export const useAccountsStore = create<AccountsState>((set, get) => ({
  accounts: [],
  isLoading: false,
  error: null,
  keys: {},

  fetchAccounts: async (force = false) => {
    await readAccounts(force);
  },

  fetchAccountKey: async (id: number) => {
    const cached = get().keys[id];
    if (cached) return cached;
    try {
      const res = await apiFetch(`/api/accounts/${id}/key`);
      if (!res.ok) return null;
      const data = await res.json();
      const k: string = data.key ?? '';
      if (k) set(s => ({ keys: { ...s.keys, [id]: k } }));
      return k || null;
    } catch { return null; }
  },

  addAccount: async (account) => {
    try {
      const res = await apiFetch('/api/accounts', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(account),
      });
      if (!res.ok) {
        const data = await res.json();
        throw new Error(data.error || 'Failed to add account');
      }
      const data = await res.json();
      await get().fetchAccounts(true);
      return data.id as number;
    } catch (err: any) {
      set({ error: err.message });
      throw err;
    }
  },

  updateAccount: async (id, account) => {
    try {
      const res = await apiFetch(`/api/accounts/${id}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(account),
      });
      if (!res.ok) {
        const data = await res.json();
        throw new Error(data.error || 'Failed to update account');
      }
      if (account.api_key) {
        set(s => {
          const next = { ...s.keys };
          delete next[id];
          return { keys: next };
        });
      }
      await get().fetchAccounts(true);
    } catch (err: any) {
      set({ error: err.message });
      throw err;
    }
  },

  deleteAccount: async (id) => {
    try {
      const res = await apiFetch(`/api/accounts/${id}`, { method: 'DELETE' });
      if (!res.ok) throw new Error('Failed to delete account');
      await get().fetchAccounts(true);
    } catch (err: any) {
      set({ error: err.message });
      throw err;
    }
  },

  toggleActive: async (id, currentStatus) => {
    try {
      const res = await apiFetch(`/api/accounts/${id}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ is_active: currentStatus === 1 ? 0 : 1 }),
      });
      if (!res.ok) throw new Error('Failed to update account');
      await get().fetchAccounts(true);
    } catch (err: any) {
      set({ error: err.message });
      throw err;
    }
  },
}));
