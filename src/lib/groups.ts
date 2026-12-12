/** Items in groups of the same key, each group where its key first comes, in their order. */
export function groups<T>(items: T[], key: (item: T) => string): T[][] {
  const by = new Map<string, T[]>();
  for (const item of items) {
    const k = key(item);
    by.set(k, [...(by.get(k) ?? []), item]);
  }
  return [...by.values()];
}
