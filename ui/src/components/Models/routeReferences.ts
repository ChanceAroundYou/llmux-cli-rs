import type { AggregateAlias, ModelAlias } from '@/stores/models';

export function isRedirect(route: ModelAlias): boolean {
  if (route.provider_id != null) return false;
  if (!route.account_ids) return true;
  try {
    const ids = JSON.parse(route.account_ids);
    return Array.isArray(ids) && ids.length === 0;
  } catch {
    return false;
  }
}

// Show stored dependencies, including inherited origins on flattened candidates.
export function routeReferences(routes: ModelAlias[], groups: AggregateAlias[],
  kind: 'ordinary' | 'aggregate', name: string): string[] {
  const refs = new Set<string>();
  if (kind === 'ordinary' || !routes.some(r => r.alias === name)) {
    for (const r of routes) {
      if (r.target_model === name && isRedirect(r)) refs.add(r.alias);
    }
  }
  const key = kind === 'ordinary' ? 'via_alias' : 'via_aggregate';
  for (const group of groups) {
    if (group.candidates.some(c => c[key] === name)) refs.add(group.alias);
  }
  return [...refs];
}
