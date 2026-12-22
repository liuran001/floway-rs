// Vectors for the schema envelope of the translator: schemas that combine
// others at the root, as TypeScript puts them into an envelope, and what it
// makes of the arguments a model answers with.
//
//   FLOWAY_TS_DIR=… node --import ./scripts/golden/ts-loader.mjs scripts/golden/tool-schemas.mts [count] [seed] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chance, many, oneOf, pick, raw, realize, reseed, some } from './translate/random.mts';
import { describe, parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const COUNT = Number(process.argv[2] ?? 400);
reseed(Number(process.argv[3] ?? 7));
const { envelopeRootToolSchema, unwrapToolArguments } = await ts('translate/src/shared/tool-schema-envelope.ts');

const NAMES = ['a', 'b', 'c', 'd e'];
const REFERENCES = ['#', '#/', '#/properties', '#/properties/a', '#/propertiesX', '#/$defs/d', '#anchor', 'https://schemas.example/x#/properties/a'];
const map = (depth: number) => Object.fromEntries(many(pick(3), () => [oneOf(NAMES), schema(depth)]));
const names = () => oneOf<() => unknown>([
  () => many(pick(3), () => oneOf(NAMES)),
  () => many(1 + pick(3), () => oneOf(NAMES)),
  () => ['a', 1],
  () => 'a',
])();
const schemas = (depth: number) => many(pick(3), () => schema(depth));
const KEYWORDS = ['additionalItems', 'contains', 'contentSchema', 'else', 'if', 'items', 'not', 'propertyNames', 'then', 'unevaluatedItems', 'unevaluatedProperties'];
const MAPS = ['definitions', 'dependencies', 'dependentSchemas', 'patternProperties'];

function schema(depth: number): unknown {
  if (depth === 0 || chance(15)) return oneOf<unknown>([true, false, {}, null, 'text', { type: 'string' }, { $ref: oneOf(REFERENCES) }, { const: raw('1.0') }, { const: 1 }]);
  return object(depth - 1);
}
function object(depth: number): Record<string, unknown> {
  const members = some({
    type: [40, () => oneOf<unknown>(['object', 'object', 'object', 'string', null, ['object', 'null']])],
    properties: [40, () => chance(95) ? map(depth) : [1]],
    required: [35, names],
    additionalProperties: [35, () => chance(60) ? oneOf<unknown>([true, false, { type: 'string' }, { type: 'number' }]) : schema(depth)],
    $ref: [12, () => chance(95) ? oneOf(REFERENCES) : 5],
    $defs: [15, () => ({ ...map(depth), ...(chance(40) ? { envelopedRootObject: {} } : {}), ...(chance(30) ? { envelopedRootObject_2: true } : {}) })],
    anyOf: [20, () => schemas(depth)],
    oneOf: [10, () => schemas(depth)],
    allOf: [10, () => schemas(depth)],
    description: [15, () => '#/properties/a'],
    $id: [5, () => oneOf<unknown>(['https://schemas.example/y', 3])],
    [oneOf(KEYWORDS)]: [15, () => chance(70) ? schema(depth) : schemas(depth)],
    [oneOf(MAPS)]: [10, () => map(depth)],
    [oneOf(['$recursiveRef', '$recursiveAnchor', '$dynamicRef', '$dynamicAnchor'])]: [1, () => '#'],
    $comment: [10, () => ({ $ref: '#', $dynamicRef: '#' })],
  });
  // Members come in any order.
  return Object.fromEntries(Object.entries(members).sort(() => pick(3) - 1));
}

const attempt = (run: () => unknown) => {
  try {
    return { value: JSON.stringify(run()) };
  } catch (error) {
    return describe(error);
  }
};

const enveloped = [];
while (enveloped.length < COUNT) {
  const root = { ...object(2), ...(chance(50) ? some({ type: [80, () => 'object'], anyOf: [70, () => schemas(1)], allOf: [30, () => schemas(1)] }) : {}) };
  if (!['anyOf', 'oneOf', 'allOf'].some(key => Array.isArray(root[key]))) continue;
  const text = realize(root);
  enveloped.push([text, attempt(() => envelopeRootToolSchema(parseJSONWithRawNumbers(text)))]);
}
const ARGUMENTS = ['', '{', '{}', '[]', 'null', '"arguments"', '{"arguments":null}', '{"arguments":{}}', '{"arguments":{"a":1.0}}', '{"arguments":[1]}', '{"b":1,"arguments":"x"}', '{"arguments":{"a":1}', '{ "arguments" : { "arguments" : 1 } }'];
const unwrapped = ARGUMENTS.map(text => [text, unwrapToolArguments(text)]);

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/tool-schemas.generated.json');
writeFileSync(file, `${JSON.stringify({ enveloped, unwrapped })}\n`);
console.log(`wrote ${enveloped.length} schemas to ${file}`);
