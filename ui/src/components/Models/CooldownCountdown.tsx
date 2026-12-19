import React, { useEffect, useRef, useState } from 'react';

export function normalizeCooldownSeconds(value: unknown): number {
  const n = Number(value);
  if (!Number.isFinite(n) || n <= 0) return 0;
  return Math.floor(n);
}

export function formatCooldownSeconds(totalSeconds: number): string {
  const secs = normalizeCooldownSeconds(totalSeconds);
  const mins = Math.floor(secs / 60);
  const rest = secs % 60;
  return `${mins}:${String(rest).padStart(2, '0')}`;
}

// Each suspended card/row owns its countdown so one tick never re-renders the page.
export function useCooldownRemaining(remainingSecs: number): number {
  const normalized = normalizeCooldownSeconds(remainingSecs);
  const [remaining, setRemaining] = useState(normalized);
  const deadlineRef = useRef(normalized > 0 ? Date.now() + normalized * 1000 : 0);

  useEffect(() => {
    const total = normalizeCooldownSeconds(remainingSecs);
    if (total <= 0) {
      deadlineRef.current = 0;
      setRemaining(0);
      return;
    }
    const deadline = Date.now() + total * 1000;
    deadlineRef.current = deadline;
    setRemaining(total);
    const timer = setInterval(() => {
      const left = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      setRemaining(left);
      if (left <= 0) clearInterval(timer);
    }, 1000);
    return () => clearInterval(timer);
  }, [remainingSecs]);

  return remaining;
}

export function CooldownCountdown({
  remainingSecs,
  children,
}: {
  remainingSecs: number;
  children: (remaining: number, text: string) => React.ReactNode;
}) {
  const remaining = useCooldownRemaining(remainingSecs);
  const text = remaining > 0 ? formatCooldownSeconds(remaining) : '';
  return <>{children(remaining, text)}</>;
}
