// Structural diff of two normalized JSON values, reported as JSON-pointer
// style paths with both sides.

export const diff = (expected, actual, path = '') => {
  if (Object.is(expected, actual)) return [];
  const bothObjects = expected !== null && actual !== null && typeof expected === 'object' && typeof actual === 'object';
  if (!bothObjects || Array.isArray(expected) !== Array.isArray(actual)) {
    return [{ path: path || '/', expected, actual }];
  }
  const out = [];
  if (Array.isArray(expected)) {
    const length = Math.max(expected.length, actual.length);
    for (let i = 0; i < length; i++) {
      if (i >= expected.length) out.push({ path: `${path}/${i}`, expected: '<absent>', actual: actual[i] });
      else if (i >= actual.length) out.push({ path: `${path}/${i}`, expected: expected[i], actual: '<absent>' });
      else out.push(...diff(expected[i], actual[i], `${path}/${i}`));
    }
    return out;
  }
  const keys = new Set([...Object.keys(expected), ...Object.keys(actual)]);
  for (const key of [...keys].sort()) {
    const p = `${path}/${key.replaceAll('~', '~0').replaceAll('/', '~1')}`;
    if (!(key in expected)) out.push({ path: p, expected: '<absent>', actual: actual[key] });
    else if (!(key in actual)) out.push({ path: p, expected: expected[key], actual: '<absent>' });
    else out.push(...diff(expected[key], actual[key], p));
  }
  return out;
};
