import type { BalanceResult } from './balance';

type Account = { id: number; balance_provider: string | null };
export type BalanceState = { balance?: BalanceResult; loading?: boolean; unsupported?: boolean };
type Entry = { provider: string | null; controller?: AbortController; balance?: BalanceResult };

export function balanceQueue(
  fetchBalance: (id: number, force: boolean, signal: AbortSignal) => Promise<BalanceResult | null>,
  publish: (id: number, state: BalanceState) => void,
) {
  const entries = new Map<number, Entry>();
  const automatic = new Set<number>();
  const priority = new Set<number>();
  let running = 0;

  async function run(id: number, entry: Entry, force: boolean) {
    const controller = new AbortController();
    entry.controller = controller;
    running++;
    publish(id, { loading: true, balance: entry.balance });
    try {
      const result = await fetchBalance(id, force, controller.signal);
      if (controller.signal.aborted) return;
      entry.balance = result ?? undefined;
      publish(id, result ? { balance: result } : { unsupported: true });
    } catch (error) {
      if (controller.signal.aborted) return;
      entry.balance = { provider: entry.provider ?? '', ok: false,
        error: error instanceof Error ? error.message : 'network error' };
      publish(id, { balance: entry.balance });
    } finally {
      // Aborted requests still occupy their slot until the fetch settles.
      entry.controller = undefined;
      running--;
      drain();
    }
  }

  function drain() {
    while (running < 2) {
      const pending = priority.size ? priority : automatic;
      const id = pending.values().next().value;
      if (id === undefined) return;
      pending.delete(id);
      void run(id, entries.get(id)!, pending === priority);
    }
  }

  function sync(accounts: Account[], invalidatedId?: number) {
    const ids = new Set(accounts.map(a => a.id));
    for (const [id, entry] of entries) {
      if (ids.has(id)) continue;
      entry.controller?.abort();
      entries.delete(id);
      automatic.delete(id);
      priority.delete(id);
      publish(id, {});
    }
    for (const { id, balance_provider: provider } of accounts) {
      const old = entries.get(id);
      if (old && old.provider === provider && id !== invalidatedId) continue;
      old?.controller?.abort();
      entries.set(id, { provider });
      automatic.delete(id);
      priority.delete(id);
      if (provider === 'none') publish(id, { unsupported: true });
      else {
        if (old) publish(id, {});
        // Credentials may change without changing the provider or account ID.
        (id === invalidatedId ? priority : automatic).add(id);
      }
    }
    drain();
  }

  function refresh(id: number) {
    const entry = entries.get(id);
    if (!entry || entry.controller || entry.provider === 'none') return;
    automatic.delete(id);
    priority.add(id);
    drain();
  }

  function clear() {
    for (const entry of entries.values()) entry.controller?.abort();
    entries.clear();
    automatic.clear();
    priority.clear();
  }

  return { sync, refresh, clear };
}
