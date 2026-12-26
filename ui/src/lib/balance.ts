export interface BalanceWindow {
  label: string;
  percent: number;
  resets_at?: number;
  exceeded?: boolean;
  time_kind?: 'expiry' | 'reset';
}

const phaseOrder = (phase: string) => {
  if (/小时|每日|滚动/.test(phase)) return 0;
  if (phase.includes('周')) return 1;
  if (phase.includes('月')) return 2;
  return 3;
};

const groupOrder = (group: string) => !group ? 0 : /gemini|google/i.test(group) ? 1 : 2;

export function groupWindows(windows: BalanceWindow[]) {
  const groups = new Map<string, (BalanceWindow & { phase: string })[]>();
  for (const w of windows) {
    const i = w.label.lastIndexOf(' · ');
    const group = i < 0 ? '' : w.label.slice(0, i);
    const raw = i < 0 ? w.label : w.label.slice(i + 3);
    const phase = raw === '每周' ? '本周' : raw === '5 小时' ? '5小时' : raw;
    const items = groups.get(group) ?? [];
    items.push({ ...w, phase });
    groups.set(group, items);
  }
  return [...groups].map(([group, items]) => ({
    group, windows: items.sort((a, b) => phaseOrder(a.phase) - phaseOrder(b.phase)),
  })).sort((a, b) => groupOrder(a.group) - groupOrder(b.group));
}

export function windowTime(time: string, kind?: BalanceWindow['time_kind']) {
  return time ? `${kind === 'expiry' ? '过期于' : '重置于'} ${time}` : '—';
}
