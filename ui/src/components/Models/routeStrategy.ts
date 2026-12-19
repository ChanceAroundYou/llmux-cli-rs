export const strategies = ['direct', 'fallback', 'adaptive'] as const;
export type Strategy = typeof strategies[number];

export function routeDraft(name: string, strategy: Strategy) {
  const alias = name.trim();
  if (!alias) return null;
  return strategy === 'direct'
    ? { alias, kind: 'ordinary' as const }
    : { alias, kind: 'aggregate' as const, adaptiveSplit: strategy === 'adaptive' };
}
