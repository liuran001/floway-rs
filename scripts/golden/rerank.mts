// Generates crates/libs/translate/tests/rerank.generated.json: rerank requests
// and answers as `libs/translate/src/rerank` takes them between its APIs.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/rerank.mts [cases per pair] [seed] [file]
//
// The Rust test reads the file FLOWAY_RERANK_VECTORS names instead, if any.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chance, many, oneOf, pick, prose, raw, realize, reseed, some } from './translate/random.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const { parseRerankRequest, parseRerankResponse, renderRerankResponse, rerankRequestIncompatibility, serializeRerankRequest } = await ts('translate/src/rerank/index.ts');
const count = Number(process.argv[2] ?? 16);
reseed(Number(process.argv[3] ?? 53));
const copy = (value: unknown): any => parseJSONWithRawNumbers(JSON.stringify(value));
const rarely = <T,>(percent: number, values: readonly T[]): T[] => chance(percent) ? [...values] : [];

const SOURCES = ['cohere-v1', 'cohere-v2', 'jina-v1', 'voyage-v1'];
const TARGETS = [...SOURCES, 'dashscope-compatible', 'dashscope-native'];
const positive = () => oneOf<unknown>([1, 3, raw('2.0'), ...rarely(4, [0, -1, 1.5, 'x', null, raw('1e400')])]);
const flag = () => oneOf<unknown>([true, false, ...rarely(4, [null, 'x'])]);
const text = () => prose() || 'x';
const document = (source: string) => source === 'cohere-v1' ? oneOf<() => unknown>([text, text, () => ({ text: text() }), () => ({ title: 'a', body: text() }), ...rarely(3, [() => ({ text: 'a', n: 1 }), () => 5])])()
  : source === 'jina-v1' ? oneOf<() => unknown>([text, text, () => ({ text: text() }), () => ({ text: text(), more: raw('1.0') }), ...rarely(20, [() => ({ image: 'https://a.example/i.png' })]), ...rarely(3, [() => ({ other: 'a' }), () => null])])()
    : oneOf<() => unknown>([text, ...rarely(2, [() => ({ text: 'a' }), () => 5])])();
const FIELDS: Record<string, Record<string, [number, () => unknown]>> = {
  'cohere-v1': { top_n: [50, positive], return_documents: [50, flag], rank_fields: [15, () => oneOf<unknown>([['title'], ['text', 'body'], ...rarely(10, [[], [1], 'x'])])], max_chunks_per_doc: [10, positive] },
  'cohere-v2': { top_n: [50, positive], max_tokens_per_doc: [15, positive], priority: [10, () => oneOf<unknown>([5, 0, -3, ...rarely(10, [1.5, null])])] },
  'jina-v1': { top_n: [50, positive], return_documents: [50, flag], truncation: [30, flag], max_doc_length: [10, positive], return_embeddings: [20, flag] },
  'voyage-v1': { top_k: [50, positive], return_documents: [50, flag], truncation: [30, flag] },
};
const request = (source: string) => {
  const documents = many(1 + pick(4), () => document(source));
  return {
    ...chance(98) ? { model: oneOf(['rerank', 'rerank', 'rerank', ...rarely(4, ['', 5])]) } : {},
    query: source === 'jina-v1' && chance(15) ? oneOf<unknown>([{ image: 'https://a.example/q.png' }, { image: 'x', text: 'y' }, ...rarely(20, [{ text: 'y' }, null])]) : oneOf<unknown>([text(), text(), ...rarely(3, ['', 5])]),
    documents: chance(98) ? documents : oneOf<unknown>([[], 'x', null]),
    ...some(FIELDS[source]!), ...some({ other: [10, () => raw('1.0')] }),
    ...chance(3) ? some(FIELDS[oneOf(SOURCES)]!) : {},
  };
};

const score = () => oneOf<unknown>([0.5, 0.123456789, 1, raw('0.90'), raw('1e-7'), ...rarely(2, ['0.5', null, raw('1e400')])]);
const tokens = () => oneOf<unknown>([12, 0, raw('5.0'), ...rarely(3, [-1, null, 'x'])]);
const results = (documents: number) => many(pick(documents + 1), () => ({
  index: chance(97) ? pick(documents) : oneOf<unknown>([documents, -1, 0.5, '0', raw('0.0'), 1e300]), relevance_score: score(),
  ...some({ document: [25, () => oneOf<unknown>([{ text: 'theirs' }, 'theirs', null, ...rarely(5, [5])])], embedding: [15, () => oneOf<unknown>([[0.1, raw('1.0')], [], null, ...rarely(5, ['x', ['x']])])] }),
}));
const response = (target: string, documents: number) => {
  const list = chance(98) ? results(documents) : oneOf<unknown>([null, 'x', [5]]);
  const usage = () => oneOf<unknown>([{ total_tokens: tokens() }, { total_tokens: tokens(), more: 1 }, ...rarely(5, [{}, null, 'x'])]);
  const model = () => some({ model: [98, () => 'upstream-model'], object: [98, () => 'list'], usage: [80, usage] });
  if (target.startsWith('cohere')) {
    const units = () => oneOf<unknown>([some({ search_units: [90, tokens] }), null, ...rarely(5, ['x'])]);
    const counts = () => oneOf<unknown>([some({ input_tokens: [90, tokens] }), null, ...rarely(5, ['x'])]);
    return { ...some({ id: [80, () => oneOf<unknown>(['id', 5])] }), results: list, ...some({ meta: [80, () => oneOf<unknown>([some({ billed_units: [70, units], tokens: [70, counts] }), some({ billed_units: [70, units], tokens: [70, counts] }), null, ...rarely(5, [5])])] }) };
  }
  if (target === 'voyage-v1') return { ...model(), data: list };
  if (target === 'dashscope-native') return { ...some({ request_id: [98, () => 'id'], usage: [80, usage] }), output: chance(98) ? { results: list } : null };
  return { ...model(), ...some({ id: [97, () => 'id'] }), results: list };
};

const attempt = (run: () => any): any => {
  try {
    return { value: run() };
  } catch (error: any) {
    return { error: error.message };
  }
};
const cases: any[] = [];
for (const source of SOURCES) for (const target of TARGETS) for (let index = 0; index < count; index++) {
  const body = parseJSONWithRawNumbers(realize(request(source)));
  const entry: any = { source, target, body: copy(body) };
  cases.push(entry);
  const parsed = attempt(() => parseRerankRequest(source, body));
  if (parsed.error !== undefined) {
    entry.error = parsed.error;
    continue;
  }
  const { model, request: canonical } = parsed.value;
  entry.model = model;
  entry.incompatibility = rerankRequestIncompatibility(target, canonical);
  if (entry.incompatibility === null) entry.payload = copy(serializeRerankRequest(target, 'other-model', canonical));
  const answer = parseJSONWithRawNumbers(realize(response(target, canonical.documents.length)));
  entry.answer = copy(answer);
  const read = attempt(() => parseRerankResponse(target, answer));
  if (read.error !== undefined) {
    entry.result = { error: read.error };
    continue;
  }
  entry.usage = { ...read.value.totalTokens === undefined ? {} : { totalTokens: read.value.totalTokens }, ...read.value.searchUnits === undefined ? {} : { searchUnits: read.value.searchUnits } };
  entry.result = copy(attempt(() => renderRerankResponse(source, target, read.value, canonical)));
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/rerank.generated.json');
writeFileSync(file, `[\n${cases.map(value => JSON.stringify(value)).join(',\n')}\n]\n`);
const outcomes: Record<string, number> = {};
for (const { error, incompatibility, result } of cases) {
  const key = error ?? incompatibility ?? result?.error ?? 'ok';
  outcomes[key] = (outcomes[key] ?? 0) + 1;
}
console.log(Object.entries(outcomes).sort((a, b) => b[1] - a[1]).map(([key, value]) => `${value} ${key}`).join('\n'));
