// Masks values that legitimately differ between two runs of the same scenario
// (clock readings, generated identifiers, measured durations) so the rest of
// the output can be compared exactly. Identifiers are numbered in order of
// first appearance, so "the same id is reused" relationships stay checked.

const ISO_TIMESTAMP = /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const ULID = /^[0-9A-HJKMNP-TV-Z]{26}$/;
// Hour buckets used by usage and performance rollups (`2026-12-21T11`).
const HOUR_BUCKET = /^\d{4}-\d{2}-\d{2}T\d{2}$/;
const HTTP_DATE = /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d{2}:\d{2}:\d{2} GMT$/;

const DAY_MS = 86_400_000;

export const createNormalizer = ({ now = Date.now(), idPatterns = [] } = {}) => {
  const ids = new Map();
  const idFor = (kind, value) => {
    const key = `${kind}:${value}`;
    if (!ids.has(key)) ids.set(key, `<${kind}#${[...ids.keys()].filter(k => k.startsWith(`${kind}:`)).length + 1}>`);
    return ids.get(key);
  };

  const string = value => {
    // The Claude subscription upstream is not in the Rust server, by decision.
    if (value.startsWith('kind must be one of: ')) return value.replace(' claude-code,', '');
    if (ISO_TIMESTAMP.test(value) && Math.abs(Date.parse(value) - now) < 7 * DAY_MS) return '<timestamp>';
    if (HTTP_DATE.test(value)) return '<http-date>';
    if (HOUR_BUCKET.test(value) && Math.abs(Date.parse(`${value}:00:00Z`) - now) < 7 * DAY_MS) return '<hour>';
    if (UUID.test(value)) return idFor('uuid', value.toLowerCase());
    if (ULID.test(value)) return idFor('ulid', value);
    for (const { name, pattern } of idPatterns) {
      if (pattern.test(value)) return idFor(name, value);
    }
    return value;
  };

  const number = value => {
    if (Number.isInteger(value)) {
      if (Math.abs(value - now) < 7 * DAY_MS) return '<epoch-ms>';
      if (Math.abs(value * 1000 - now) < 7 * DAY_MS) return '<epoch-s>';
    }
    return value;
  };

  /**
   * @param value     any JSON value
   * @param volatile  predicate(pathArray) → true to mask the value at that path
   */
  const normalize = (value, volatile = () => false, path = []) => {
    if (volatile(path)) return '<volatile>';
    if (typeof value === 'string') return string(value);
    if (typeof value === 'number') return number(value);
    if (Array.isArray(value)) return value.map((v, i) => normalize(v, volatile, [...path, i]));
    if (value !== null && typeof value === 'object') {
      return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, normalize(v, volatile, [...path, k])]));
    }
    return value;
  };

  return { normalize };
};

/** Builds a path predicate from glob-ish patterns: `a.*.b`, `**` for any depth. */
export const pathMatcher = patterns => {
  const compiled = patterns.map(p => p.split('.'));
  const match = (pattern, path) => {
    if (pattern.length === 0) return path.length === 0;
    const [head, ...rest] = pattern;
    if (head === '**') return path.some((_, i) => match(rest, path.slice(i))) || match(rest, []);
    if (path.length === 0) return false;
    return (head === '*' || head === String(path[0])) && match(rest, path.slice(1));
  };
  return path => compiled.some(pattern => match(pattern, path));
};
