// Generates crates/libs/translate/tests/rerank.generated.json: rerank requests
// and answers as `libs/translate/src/rerank` takes them between its APIs.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/rerank.mts [cases per pair] [seed] [file]
//
// The Rust test reads the file FLOWAY_RERANK_VECTORS names instead, if any.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { realize, reseed } from './translate/random.mts';
import { request, response, SOURCES, TARGETS } from './translate/rerank.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const { parseRerankRequest, parseRerankResponse, renderRerankResponse, rerankRequestIncompatibility, serializeRerankRequest } = await ts('translate/src/rerank/index.ts');
const count = Number(process.argv[2] ?? 16);
reseed(Number(process.argv[3] ?? 53));
const copy = (value: unknown): any => parseJSONWithRawNumbers(JSON.stringify(value));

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
