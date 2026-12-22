// JSON values with a part replaced.

import { oneOf } from '../translate/random.mts';

type Any = any;
const DELETED = Symbol('deleted');
export const VALUES: unknown[] = [
  DELETED, DELETED, null, 0, 1, -1, 1.5, 3600, '', ' ', 'x', ' y ', 'none', '/a//b', '/a/../b', 'http://h.example/p', 'ftp://h.example', '2026-01-02T03:04:05Z', true, false, [], {}, ['x', 1], [null], { a: {} }, { key: 'x-a', value: null },
];
const pathsOf = (value: unknown, path: string[] = []): string[][] => [
  path, ...(value !== null && typeof value === 'object' ? Object.entries(value).flatMap(([key, child]) => pathsOf(child, [...path, key])) : []),
];

/** `base` with one of its members, at any depth, replaced or taken away. */
export const mutated = (base: unknown, values = VALUES): unknown => {
  const paths = pathsOf(base).slice(1);
  if (paths.length === 0) return oneOf(values.filter(value => value !== DELETED));
  const path = oneOf(paths);
  const copy = structuredClone(base) as Any;
  const parent = path.slice(0, -1).reduce((at, key) => at[key], copy);
  const value = oneOf(values);
  if (value !== DELETED) parent[path.at(-1)!] = structuredClone(value);
  else if (Array.isArray(parent)) parent.splice(Number(path.at(-1)), 1);
  else delete parent[path.at(-1)!];
  return copy;
};
