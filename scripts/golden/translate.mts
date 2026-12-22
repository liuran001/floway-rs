// Generates crates/libs/translate/tests/translate.generated.json: requests,
// responses, errors and the turns that return, as `libs/translate` takes them
// from each protocol to each other.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/translate.mts [cases per pair] [seed] [file]
//
// More cases than are checked in, or others, go to a file of their own. The
// Rust test reads that one if FLOWAY_TRANSLATE_VECTORS names it.

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { anthropic } from './translate/anthropic.mts';
import { chat } from './translate/chat.mts';
import { gemini } from './translate/gemini.mts';
import { type ProtocolCases, chance, realize, reseed } from './translate/random.mts';
import { responses } from './translate/responses.mts';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== head(join(repoRoot, 'floway'))) throw new Error('FLOWAY_TS_DIR is not at the submodule pin');
const perPair = Number(process.argv[2] ?? 12);
reseed(Number(process.argv[3] ?? 41));

// Ids and times are the same on every run, and in the Rust test.
const fill = (bytes: Uint8Array) => bytes.map((_, index) => (index * 17 + 1) & 255);
Object.defineProperty(globalThis.crypto, 'getRandomValues', { value: (bytes: Uint8Array) => { bytes.set(fill(bytes)); return bytes; } });
Object.defineProperty(globalThis.crypto, 'randomUUID', {
  value: () => {
    const bytes = fill(new Uint8Array(16));
    bytes[6] = (bytes[6]! & 0x0f) | 0x40;
    bytes[8] = (bytes[8]! & 0x3f) | 0x80;
    const hex = Buffer.from(bytes).toString('hex');
    return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-');
  },
});
Date.now = () => 1_700_000_000_123;
console.warn = () => {};

const ts = (path: string) => import(pathToFileURL(join(tsDir, 'libs', path)).href);
const { composeTranslation } = await ts('translate/src/composition/index.ts');
const { SidecarTaggedValue } = await ts('translate/src/round-trip/codec.ts');
const { parseJSONWithRawNumbers } = await ts('json/shared/src/json.ts');
const { TranslateInputException } = await ts('translate/src/shared/input-error.ts');
const { anthropicMessagesSourceProtocol } = await ts('translate/src/protocols/anthropic-messages/as-source.ts');
const { anthropicMessagesTargetProtocol } = await ts('translate/src/protocols/anthropic-messages/as-target.ts');
const { openaiChatCompletionsSourceProtocol } = await ts('translate/src/protocols/openai-chat-completions/as-source.ts');
const { openaiChatCompletionsTargetProtocol } = await ts('translate/src/protocols/openai-chat-completions/as-target.ts');
const { openaiResponsesSourceProtocol } = await ts('translate/src/protocols/openai-responses/as-source.ts');
const { openaiResponsesTargetProtocol } = await ts('translate/src/protocols/openai-responses/as-target.ts');
const { geminiGenerateContentSourceProtocol } = await ts('translate/src/protocols/gemini-generate-content/as-source.ts');
const { geminiGenerateContentTargetProtocol } = await ts('translate/src/protocols/gemini-generate-content/as-target.ts');

const protocols: Record<string, { source: any; target: any; cases: ProtocolCases }> = {
  anthropicMessages: { source: anthropicMessagesSourceProtocol, target: anthropicMessagesTargetProtocol, cases: anthropic },
  openaiChatCompletions: { source: openaiChatCompletionsSourceProtocol, target: openaiChatCompletionsTargetProtocol, cases: chat },
  openaiResponses: { source: openaiResponsesSourceProtocol, target: openaiResponsesTargetProtocol, cases: responses },
  geminiGenerateContent: { source: geminiGenerateContentSourceProtocol, target: geminiGenerateContentTargetProtocol, cases: gemini },
};

/** Spells a sidecar as JSON, with marks for what JSON has no value for. */
const isRaw = (value: unknown) => (JSON as any).isRawJSON(value);
const encode = (value: any): unknown => {
  if (value instanceof SidecarTaggedValue) return { $tag: [value.tag, encode(value.value)] };
  if (value instanceof Uint8Array) return { $bytes: Buffer.from(value).toString('hex') };
  if (Array.isArray(value)) return value.map(encode);
  if (value !== null && typeof value === 'object' && !isRaw(value)) return Object.fromEntries(Object.entries(value).filter(([, member]) => member !== undefined).map(([key, member]) => [key, encode(member)]));
  return value;
};
const decode = (value: any): unknown => {
  if (Array.isArray(value)) return value.map(decode);
  if (value === null || typeof value !== 'object' || isRaw(value)) return value;
  if ('$tag' in value) return new SidecarTaggedValue(value.$tag[0], decode(value.$tag[1]));
  if ('$bytes' in value) return new Uint8Array(Buffer.from(value.$bytes, 'hex'));
  return Object.fromEntries(Object.entries(value).map(([key, member]) => [key, decode(member)]));
};
const sidecarCodec = {
  encode: async (sidecar: unknown) => `sidecar:${JSON.stringify(encode(sidecar))}`,
  decode: async (text: string) => text.startsWith('sidecar:') ? decode(parseJSONWithRawNumbers(text.slice(8))) : undefined,
};

// The engine's own words for malformed JSON are not part of the contract, and
// neither is how the output IR names the state a broken stream leads to, or that
// TypeScript runs into a member of nothing.
const describe = (error: any) => error instanceof TranslateInputException ? { inputError: error.failure }
  : { error: error instanceof SyntaxError ? 'SyntaxError' : error.message.includes('output IR') ? 'output IR' : /^Cannot (read|destructure) propert/.test(error.message) ? 'crash' : error.message };

async function* iterate(frames: readonly any[]) { yield* frames; }
const respond = async (trip: any, frames: any[]) => {
  const out: any[] = [];
  try {
    for await (const frame of trip.events(iterate(parseJSONWithRawNumbers(JSON.stringify(frames))))) out.push(frame.type === 'done' ? null : parseJSONWithRawNumbers(JSON.stringify(frame.event)));
    return { frames: out };
  } catch (error) {
    return { frames: out, ...describe(error) };
  }
};
const attempt = async (translate: any, payload: unknown, options: any) => {
  try {
    const trip = await translate(payload, { sidecarCodec, ...options });
    if (trip.type === 'trip') return { trip, result: { payload: trip.target } };
    const { type: _, ...inputError } = trip;
    return { result: { inputError } };
  } catch (error) {
    return { result: describe(error) };
  }
};

const translations: unknown[] = [];
const errors: unknown[] = [];
for (const [sourceName, { source, cases }] of Object.entries(protocols)) {
  for (const [targetName, { target, cases: upstream }] of Object.entries(protocols)) {
    const translate = composeTranslation(source, target);
    const pair = { source: sourceName, target: targetName };
    for (let index = 0; index < perPair; index++) {
      const options = { ...chance(20) ? { fallbackMaxOutputTokens: 777 } : {}, ...chance(50) ? { fallbackModel: 'fallback-model' } : {} };
      let payload = parseJSONWithRawNumbers(realize(cases.payload()));
      const turns: unknown[] = [];
      // A conversation goes on while its turns translate.
      for (let turn = 0; turn < 3; turn++) {
        // TypeScript may add to parts of the payload it is given.
        const entry: any = { payload: parseJSONWithRawNumbers(JSON.stringify(payload)) };
        const { trip, result } = await attempt(translate, payload, options);
        entry.result = result;
        turns.push(entry);
        if (trip === undefined) break;
        const upstreamFrames = parseJSONWithRawNumbers(realize(upstream.stream(trip.target, upstream.tools(trip.target), sourceName))) as any[];
        const response = await respond(trip, upstreamFrames);
        entry.upstream = upstreamFrames.map(frame => frame.type === 'done' ? null : frame.event);
        entry.response = response;
        const next = cases.next(payload, response.frames.map((event: any) => ({ event })));
        if (next === undefined) break;
        payload = parseJSONWithRawNumbers(realize(next));
      }
      translations.push({ ...pair, options, turns });
    }
    let trip: any;
    while (trip === undefined) ({ trip } = await attempt(translate, parseJSONWithRawNumbers(realize(cases.payload())), {}));
    errors.push({ ...pair, bodies: upstream.errors.map(body => ({ body, statuses: [400, 429, 503].map(status => trip.error(status, structuredClone(body)) ?? null) })) });
  }
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/translate.generated.json');
const lines = (values: unknown[]) => `[\n${values.map(value => JSON.stringify(value)).join(',\n')}\n]`;
writeFileSync(file, `{"translations":${lines(translations)},"errors":${lines(errors)}}\n`);
const outcomes: Record<string, number> = {};
for (const { turns } of translations as any[]) for (const { result, response } of turns) {
  for (const outcome of [result, response]) if (outcome) {
    const key = 'error' in outcome || 'inputError' in outcome ? `! ${String(outcome.error ?? outcome.inputError.message).slice(0, 90)}` : 'ok';
    outcomes[key] = (outcomes[key] ?? 0) + 1;
  }
}
console.log(Object.entries(outcomes).sort((a, b) => b[1] - a[1]).map(([key, count]) => `${count} ${key}`).join('\n'));
