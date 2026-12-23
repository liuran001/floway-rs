// Generates crates/libs/translate/tests/decision.generated.json: decision
// requests and answers as `libs/translate/src/decision` takes them between its
// APIs.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/decision.mts [cases per pair] [seed] [file]
//
// The Rust test reads the file FLOWAY_DECISION_VECTORS names instead, if any.
// Array indices come first among the keys of every object here, as they do in
// a JavaScript object; the test has its own case for other orders.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { answer, drawLarge, multipart, PROTOCOLS, request, type Protocol } from './translate/decision.mts';
import { realize, reseed } from './translate/random.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const { parseDecisionRequest, parseSystemOneMultipartRequest, decisionRequestIncompatibility, serializeDecisionRequest, parseDecisionResponse, renderDecisionResponse } = await ts('translate/src/decision/index.ts');
const count = Number(process.argv[2] ?? 30);
reseed(Number(process.argv[3] ?? 59));
if (count > 100) drawLarge();
const copy = (value: unknown): any => parseJSONWithRawNumbers(JSON.stringify(value));

const multipartOf = (parts: readonly any[]) => parts.map(({ name, contentType, text: value, bytes }) => ({ name, ...contentType === undefined ? {} : { contentType }, value: value ?? { name: 'file', mediaType: contentType ?? 'text/plain', bytes: new Uint8Array(Buffer.from(bytes, 'latin1')) } }));

const attempt = (run: () => any): any => {
  try {
    return { value: run() };
  } catch (error: any) {
    return { error: error.message };
  }
};
const cases: any[] = [];
const replay = (entry: any, target: Protocol, parse: () => any): void => {
  cases.push(entry);
  const parsed = attempt(parse);
  if (parsed.error !== undefined) {
    entry.error = parsed.error;
    return;
  }
  const { model, request: canonical } = parsed.value;
  entry.model = model;
  entry.incompatibility = decisionRequestIncompatibility(target, canonical);
  if (entry.incompatibility === null) entry.payload = copy(serializeDecisionRequest(target, 'other-model', canonical));
};
for (const source of PROTOCOLS) for (const target of PROTOCOLS) for (let index = 0; index < count; index++) {
  const body = parseJSONWithRawNumbers(realize(request(source) ?? null));
  replay({ source, target, body: copy(body) }, target, () => parseDecisionRequest(source, body));

  const received = parseJSONWithRawNumbers(realize(answer(target)));
  const entry: any = { upstream: target, client: source, answer: copy(received) };
  cases.push(entry);
  const read = attempt(() => parseDecisionResponse(target, received));
  if (read.error !== undefined) {
    entry.error = read.error;
    continue;
  }
  entry.usage = read.value.usage;
  entry.result = copy(attempt(() => renderDecisionResponse(source, read.value)));
}
for (const target of PROTOCOLS) for (let index = 0; index < count; index++) {
  const parts = multipart();
  replay({ target, parts }, target, () => parseSystemOneMultipartRequest(multipartOf(parts)));
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/decision.generated.json');
writeFileSync(file, `[\n${cases.map(value => JSON.stringify(value)).join(',\n')}\n]\n`);
const outcomes: Record<string, number> = {};
for (const { error, incompatibility, result, upstream } of cases) {
  const key = (error ?? incompatibility ?? result?.error ?? (upstream === undefined ? 'ok request' : 'ok answer')).replaceAll(/\d+/g, 'N').replaceAll(/"[^"]*"/g, '"…"');
  outcomes[key] = (outcomes[key] ?? 0) + 1;
}
console.log(Object.entries(outcomes).sort((a, b) => b[1] - a[1]).map(([key, value]) => `${value} ${key.slice(0, 120)}`).join('\n'));
