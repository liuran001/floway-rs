// The same draws on every run, for all generators of translation vectors.

let seed = 41;
export const reseed = (value: number) => { seed = value >>> 0; };
export const pick = (n: number) => {
  seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
  return Math.floor((seed / 2 ** 32) * n);
};
export const oneOf = <T,>(values: readonly T[]): T => values[pick(values.length)]!;
export const chance = (percent: number) => pick(100) < percent;
export const many = <T,>(count: number, make: (index: number) => T): T[] => Array.from({ length: count }, (_, index) => make(index));
export const some = (members: Record<string, [number, () => unknown]>): Record<string, unknown> =>
  Object.fromEntries(Object.entries(members).filter(([, [percent]]) => chance(percent)).map(([key, [, make]]) => [key, make()]));

export const SENTENCES = ['The quick brown fox jumps over the lazy dog, twice.', 'Größe \u{1f600} zählt: 北京 is a city, and so is Paris.', '# Title\n\n- one\n- two\n\n```js\nconst a = "b";\n```\n', 'x'.repeat(90)];
export const word = () => oneOf(['He', 'llo', ' ', 'wörld', '\n', '\u{1f600}', 'done.']);
/** Text of any length, in a way that some of it is worth a reference. */
export const prose = () => oneOf([word, word, () => oneOf(SENTENCES), () => oneOf(SENTENCES) + word(), () => ''])();
/** Cuts anywhere but in the middle of a character, as an upstream does. */
export const pieces = (text: string, longest = 24) => {
  const characters = [...text];
  const out: string[] = [];
  for (let at = 0; at < characters.length;) {
    const end = at + 1 + pick(longest);
    out.push(characters.slice(at, end).join(''));
    at = end;
  }
  return out;
};

/** Stands for a number that only its token spells, in text for `realize`. */
export const raw = (token: string) => `@raw:${token}`;
export const realize = (value: unknown) => JSON.stringify(value).replaceAll(/"@raw:([^"]*)"/g, '$1');

export const SCHEMAS = [
  { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
  { type: 'object', properties: { a: { type: 'integer', minimum: raw('1.0') }, b: { type: 'array', items: { $ref: '#/$defs/x' } } }, $defs: { x: { type: 'string', enum: ['p', 'q'] } }, additionalProperties: false },
  { type: 'object', properties: {} },
  { type: 'object' },
  { anyOf: [{ type: 'object', properties: { a: { type: 'string' } } }, { type: 'object', properties: { b: { type: 'number' } } }] },
  { type: 'object', oneOf: [{ required: ['a'] }, { required: ['b'] }], properties: { a: { type: 'string' }, b: { type: 'null' } } },
];
export const ARGUMENTS = ['{"city":"Paris"}', '{"a":1.0,"b":["p","q"]}', '{}', '{"text":"The quick brown fox jumps over the lazy dog, twice.","deep":{"n":[1,2,{"x":null}]}}', '{ "spaced" : true }', '{"big":12345678901234567890,"e":1e400}'];
export const BROKEN_ARGUMENTS = ['', '{"a":', '[1]', 'null', 'abc'];
export const PIXEL = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';

/** A tool as an upstream calls it: `enveloped` has its arguments in a member of
 *  an object, and `wrapped` a freeform input. */
export interface Tool { name: string; kind: 'function' | 'enveloped' | 'custom' | 'wrapped'; namespace?: string }
export interface ProtocolCases {
  /** A request, not yet `realize`d. */
  payload: () => any;
  /** Such a request with the assistant's answer and what a client says next. */
  next: (payload: any, frames: any[]) => any | undefined;
  /** An upstream's answer to `target`, for a client of `source`. */
  stream: (target: any, tools: readonly Tool[], source: string) => any[];
  /** The tools a request declares, by the names it states. */
  tools: (target: any) => Tool[];
  errors: unknown[];
}
