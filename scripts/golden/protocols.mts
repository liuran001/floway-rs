// Generates crates/libs/protocols/tests/protocols.generated.json: SSE, the
// common helpers, and every stream protocol's decoding, reassembly and
// serialization, as `libs/protocols` does them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/protocols.mts
//
// Payloads keep to the types the protocols name. What a field of another type
// becomes is a recorded departure (docs/compat-contract.md).

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../floway.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) throw new Error('FLOWAY_TS_DIR is not at FLOWAY_COMMIT');

const load = (path: string) => import(pathToFileURL(join(tsDir, 'libs/protocols/src', path)).href);
const common = { ...await load('common/index.ts'), ...await load('common/decode-stream.ts') };
const extrasModule = await load('common/reassemble-extras.ts');
const chat = await load('openai-chat-completions/index.ts');
const completions = await load('openai-completions/index.ts');
const images = await load('openai-images/index.ts');
const audio = await load('openai-audio/index.ts');
const gemini = await load('gemini-generate-content/index.ts');
const geminiStream = await load('gemini-generate-content/stream.ts');
const geminiReassemble = await load('gemini-generate-content/reassemble.ts');
const geminiResult = await load('gemini-generate-content/to-result.ts');
const geminiPart = await load('gemini-generate-content/part.ts');
const geminiError = await load('gemini-generate-content/error.ts');
const rerank = await load('rerank/index.ts');
const decision = await load('decision/index.ts');

let seed = 11;
const pick = (n: number) => {
  seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
  return Math.floor((seed / 2 ** 32) * n);
};
const oneOf = <T,>(values: readonly T[]): T => values[pick(values.length)]!;
const chance = (percent: number) => pick(100) < percent;
const many = <T,>(count: number, make: (index: number) => T): T[] => Array.from({ length: count }, (_, index) => make(index));
// An object of the members whose chance comes up.
const some = (members: Record<string, [number, () => unknown]>): Record<string, unknown> =>
  Object.fromEntries(Object.entries(members).filter(([, [percent]]) => chance(percent)).map(([key, [, make]]) => [key, make()]));

const attempt = (run: () => unknown) => {
  try {
    return { value: run() };
  } catch (error) {
    return { error: (error as Error).message };
  }
};
const attemptAsync = async (run: () => Promise<unknown>) => {
  try {
    return { value: await run() };
  } catch (error) {
    return { error: (error as Error).message };
  }
};
const copy = <T,>(value: T): T => JSON.parse(JSON.stringify(value)) as T;
async function* iterate<T>(items: readonly T[]) {
  yield* items;
}

// ---- Reading and writing event streams.

// A frame with its members in one order, and no `event` for an undefined one.
const plainFrame = (frame: any) => frame && { type: frame.type, ...'comment' in frame ? { comment: frame.comment } : { data: frame.data }, ...frame.event === undefined ? {} : { event: frame.event } };

const readStream = async (bytes: Uint8Array) => {
  const frames: unknown[] = [];
  for await (const item of common.decodeSSEFrames(iterate([common.streamOk(bytes)]))) frames.push(plainFrame(item.value));
  return frames;
};

const linePieces = [
  'data: a', 'data:b', 'data:  c', 'data', 'data:', 'data: {"x":1}', 'data: \u00e9\u{1f600}', 'event: ping', 'event:pong', 'event', 'event: ', 'event:  two words ',
  'id: 7', 'id: a\u0000b', 'retry: 100', 'retry: x', ': comment', ':', '{"error":{"code":500}}', '{', '  "a": 1', '}', ' {"indented":1}', 'data : no', 'Data: no', 'junk', '[1]', 'dat', 'data: [DONE]', '\ufeffdata: marked',
  '{data: x', 'event: a:b', 'data: a:b: c', '',
];
const streams: Uint8Array[] = [
  '', '\n', '\r\n\r\n', '\ufeffdata: x\n\n', '\ufeff\ufeffdata: x\n\n', '\ufeff\ufeff\ufeffdata: x\n\n', '\u00ef\u00bb\u00bfdata: x\n\n', 'data: x\n\n\ufeffdata: y\n\n',
  'data: x', 'data: x\n', 'data: x\r', 'data: x\r\n', 'event: only\n\n', 'event: e\ndata: x', '{"a":1}', '{\n"a":1}\n', 'data: x\n{"a":1}\n\n', '{"a":1}\ndata: x\n\ndata: y\n\n', 'event: e\n{"a":1}\n\n',
  'data: 1\r\rdata: 2\n\rdata: 3\r\n\ndata: 4\n\n', 'data\n\n', 'data\ndata\n\n', 'data:\n\n', '\ufeff', '\ufeff\n', '\ufeff{"a":1}\n\n',
].map(text => new TextEncoder().encode(text));
for (let i = 0; i < 300; i++) {
  const lines = many(1 + pick(9), () => `${oneOf(linePieces)}${oneOf(['\n', '\n', '\n\n', '\n\n', '\r\n', '\r\n\r\n', '\r', '\r\r', '\n\r\n'])}`);
  streams.push(new TextEncoder().encode((chance(10) ? '\ufeff' : '') + lines.join('') + (chance(30) ? oneOf(linePieces) : '')));
}
// Bytes that are not UTF-8.
for (const bytes of [[0xff], [0xc3], [0xe2, 0x82], [0xf0, 0x9f, 0x98], [0xc3, 0x28], [0xed, 0xa0, 0x80], [0xf4, 0x90, 0x80, 0x80], [0xe2, 0x82, 0xff, 0x80]]) {
  const text = (value: string) => [...new TextEncoder().encode(value)];
  streams.push(Uint8Array.from([...text('event: '), ...bytes, ...text('\ndata: a'), ...bytes, ...text('b'), ...bytes, ...text('\n\ndata: '), ...bytes]));
}
const reads = [];
for (const bytes of streams) reads.push({ bytes: Buffer.from(bytes).toString('hex'), frames: await readStream(bytes) });

const writables = [
  common.sseFrame('x'), common.sseFrame(''), common.sseFrame('a\nb'), common.sseFrame('a\r\nb\rc\n'), common.sseFrame('\n\r'), common.sseFrame('x', 'e'), common.sseFrame('x', ''),
  common.sseFrame('x', 'a\nb'), common.sseFrame('x', 'a\rb'), common.sseFrame(' lead', ' lead'), common.sseFrame('\u00e9\u2028z'),
  common.sseCommentFrame('keepalive'), common.sseCommentFrame(''), common.sseCommentFrame('a\r\nb\n'), common.sseRawFrame('{"a":1}'), common.sseRawFrame('a\nb'), common.sseRawFrame(''),
];
const writes = writables.map(frame => ({ frame: plainFrame(frame), ...attempt(() => common.serializeSseFrame(frame)) }));

// ---- Media types and data URLs.

const mediaTypeTexts = [
  '', ' ', ';', '/', 'a/', '/b', 'a/b', 'A/B', ' a/b ', '\ta/b\t', 'a/b;c=d', 'a/b ; c=d', 'a/b;', 'a/b;;', 'a b/c', 'a/b c', 'a/b/c', 'a', 'a/b,c/d', 'a/\u00e9', '\u212a/b', '\na/b',
  'application/json', 'APPLICATION/JSON; charset=utf-8', 'application/problem+json', 'application/+json', 'application/a+json', 'application/a+xml', 'application/jsonp', 'application/a+b+json', 'text/json', 'application/ld+JSON',
  'application/xml', 'text/xml', 'image/svg+xml', 'application/+xml', 'application/javascript', 'text/javascript', 'application/x-www-form-urlencoded', 'text/plain', 'text/event-stream', 'text/event-stream;charset=utf-8',
  'image/png', 'IMAGE/PNG', 'image/', 'multipart/form-data', 'multipart/form-data; boundary=x', 'multipart/mixed', 'application/octet-stream', "a!#$%&'*+-.^_`|~/b", 'a(b/c', 'a/b"c"', 'text/plain; charset="utf-8"',
];
const mediaTypes = mediaTypeTexts.map(text => ({
  text,
  essence: common.mediaTypeEssence(text),
  json: common.isJsonMediaType(text),
  xml: common.isXmlMediaType(text),
  textual: common.isTextualMediaType(text),
  eventStream: common.isEventStreamMediaType(text),
  image: common.isImageMediaType(text),
  multipart: common.isMultipartFormDataMediaType(text),
}));

const dataUrls = [
  '', 'data:', 'data:image/png;base64,AAAA', 'DATA:IMAGE/PNG;BASE64,AAAA', 'data:image/png;base64,', 'data:image/png;base64', 'data:image/png,AAAA', 'data:image/png;charset=x;base64,AA', 'data:image/png;base64;charset=x,AA', 'data:;base64,AA',
  'data:text/plain;base64,AA', 'data:image/svg+xml;base64,PHN2Zz4=', 'data:image/;base64,AA', 'data:image;base64,AA', ' data:image/png;base64,AA', 'data:image/png;base64,A,B', 'data:image/png ;base64,AA', 'data: image/png;base64,AA', 'data:image/png; base64,AA',
  'data:image/png;base64 ,AA', 'https://x/a.png', 'dat\u00e9:', 'data:image/png;;base64,AA', 'data:image/png\n;base64,AA', 'data:image/png;a=\n;base64,AA', 'data:image/png;base64,A\nB',
].map(url => ({ url, parsed: common.parseBase64ImageDataUrl(url), is: common.isBase64ImageDataUrl(url) }));

// ---- Unknown fields.

const extraValue = (depth = 0): unknown => {
  switch (pick(depth > 1 ? 5 : 8)) {
    case 0: return null;
    case 1: return oneOf(['a', 'bc', '', '\u00e9']);
    case 2: return pick(5);
    case 3: return chance(50);
    case 4: return oneOf([1.5, -1, 0]);
    case 5: return Object.fromEntries(many(pick(3), () => [oneOf(['p', 'q', 'index']), extraValue(depth + 1)]));
    case 6: return many(pick(3), () => ({ ...chance(70) ? { index: oneOf([0, 1, 2, 7, 1.5, -1, '0', null]) } : {}, ...some({ t: [60, () => extraValue(depth + 1)], u: [40, () => extraValue(depth + 1)] }) }));
    default: return many(pick(3), () => extraValue(depth + 1));
  }
};
const streamedEntry = () => ({ ...some({ index: [90, () => pick(2)], t: [70, () => oneOf<unknown>(['a', 'b', null, 1])], o: [50, () => oneOf<unknown>([{ x: pick(3) }, { y: 1 }, null, 'c'])] }) });
const extras = many(500, round => {
  if (round >= 400) return many(2 + pick(3), () => ({ a: many(1 + pick(2), streamedEntry) }));
  return many(1 + pick(4), () => some({ a: [70, extraValue], b: [50, extraValue], known: [30, extraValue], c: [20, extraValue] }));
}).map(sources => {
  const into: Record<string, unknown> = {};
  const input = copy(sources);
  for (const source of sources) extrasModule.captureExtras(source, new Set(['known']), into);
  return { sources: input, result: into };
});

// ---- Token counts and errors.

const counts = [undefined, 0, 1, 7, 100, 2 ** 53 - 1, 2 ** 53, -1, 1.5, 1e21];
const splitInput = counts.slice(1).flatMap(input => counts.flatMap(read => [undefined, 0, 1, 93, -2].map(write => ({ args: [input, read ?? null, write ?? null], ...attempt(() => common.splitInclusiveInputTokens(input, read, write)) }))));
const splitOutput = counts.slice(1).flatMap(output => counts.map(reasoning => ({ args: [output, reasoning ?? null], ...attempt(() => common.splitInclusiveOutputTokens(output, reasoning)) })));

const statuses = [0, 200, 399, 400, 401, 402, 403, 404, 408, 409, 418, 429, 499, 500, 501, 502, 503, 504, 505, 599, 600, 1000]
  .map(status => ({ status, name: common.googleRpcStatusForHttpStatus(status) ?? null, code: common.googleRpcHttpStatusCode(status) }));
const errorBodies = [
  common.openaiErrorBody('m'), common.openaiErrorBody('m', 'k'), common.openaiErrorBody('m', 'k', { param: 'p' }), common.openaiErrorBody('m', 'k', { code: 'c' }), common.openaiErrorBody('m', 'k', { code: null, param: 'p' }),
];

const payloads = [
  {}, { error: null }, { error: '' }, { error: 'text' }, { error: 0 }, { error: true }, { error: [] }, { error: {} }, { error: { message: 'm' } }, { error: { message: '' } }, { error: { type: 't' } }, { error: { type: 't', message: 'm' } },
  { error: { type: '', message: 'm' } }, { error: { type: 5, message: 'm' } }, { error: { message: null, code: 3 } }, { error: { status: 's', message: 'm', code: 400 } }, { error: { status: 's', message: 'm', code: '400' } }, { error: { status: 's', code: 400 } },
  { error: { message: 'm', code: 400 } }, { error: { status: 's', message: 'm' } }, { message: 'm' }, [{ error: { status: 's', message: 'm', code: 400 } }], [{ error: { status: 's', message: 'm', code: 400 } }, 1], [], null, 'x', 5,
  { choices: [], usage: {} }, { choices: [], usage: null }, { choices: [] }, { usage: {} }, { choices: [{ index: 0 }], usage: { a: 1 } }, { choices: [{ index: 0, delta: {} }], usage: { a: 1 } }, { choices: [{ index: 0, delta: { content: '' } }], usage: { a: 1 } },
  { choices: [{ index: 0, delta: null, finish_reason: '' }], usage: {} }, { choices: [{ index: 0, finish_reason: 'stop' }], usage: {} }, { choices: [{ text: '' }], usage: {} }, { choices: [{ text: 'a' }], usage: {} }, { choices: [{ text: null }], usage: {} },
  { choices: [{}, { text: 'a' }], usage: {} }, { choices: [null], usage: {} }, { choices: ['a'], usage: {} }, { choices: null, usage: {} }, { choices: [{ delta: 'x' }], usage: {} }, { choices: [{ finish_reason: null }], usage: 0 },
].map(value => ({
  value,
  message: common.openaiErrorPayloadMessage(value),
  usageOnly: common.isOpenAIUsageOnlyEventShape(value),
  openaiBody: common.isOpenAIErrorBody(value),
  openaiDecoded: common.decodeOpenAIError({ kind: 'json', value }) !== null,
  geminiEvent: value !== null && typeof value === 'object' && geminiError.isGeminiGenerateContentErrorEvent(value),
  geminiDecoded: geminiError.decodeGeminiGenerateContentError({ kind: 'json', value })?.error ?? null,
}));

// ---- Streams. Each case holds what the SSE reader yields, what the decoder
// makes of it, the collected result and the frames for the client.

type Frame = { type: 'sse'; data: string; event?: string } | { type: 'sse-raw'; data: string };
interface Protocol {
  name: string;
  decode: (frames: AsyncIterable<unknown>, options: Record<string, unknown>) => AsyncIterable<any>;
  collect?: (frames: AsyncIterable<unknown>) => Promise<unknown>;
  toSse?: (frame: unknown, options: Record<string, unknown>) => unknown;
  finals?: () => unknown[];
  event: () => Record<string, unknown>;
}

const errorEvent = () => ({ error: oneOf<unknown>(['boom', { message: 'bad' }, { type: 'server_error', message: 'bad', code: null }, { code: 503, status: 'UNAVAILABLE', message: 'later' }]), ...some({ id: [30, () => 'x'] }) });
const logprob = () => ({ token: oneOf(['a', 'b']), logprob: -0.5, bytes: null, top_logprobs: [] });
const word = () => oneOf(['He', 'llo', ' ', 'w\u00f6rld', '', '\n', '\u{1f600}']);
const id = (prefix: string) => () => `${prefix}_${pick(3)}`;

// What a round's stream is mostly made of.
let focus: 'mixed' | 'tools' | 'details' = 'mixed';
const reasoningDetail = () => {
  if (chance(4)) return oneOf<unknown>(['odd', null, {}, { type: 'reasoning.text', text: 5 }, { type: 'reasoning.text', text: { a: 1 } }]);
  const type = oneOf(['reasoning.text', 'reasoning.text', focus === 'details' ? 'reasoning.text' : 'reasoning.summary', focus === 'details' ? 'reasoning.summary' : 'reasoning.encrypted']);
  return {
    type,
    ...some({
      id: [30, () => oneOf([null, 'r1', 'r2'])], index: [60, () => oneOf([0, 0, 0, 1, null])], format: [40, () => oneOf(['anthropic-claude-v1', 'anthropic-claude-v1', null, 'unknown'])],
      text: [type === 'reasoning.text' ? 85 : 5, () => oneOf([word(), word(), null])], summary: [type === 'reasoning.summary' ? 85 : 5, () => oneOf([word(), null])], data: [type === 'reasoning.encrypted' ? 100 : 0, () => 'enc'],
      signature: [25, () => oneOf(['s1', 's2', '', null, 5])], extra: [10, () => pick(3)],
    }),
  };
};
const chatToolCall = () => {
  const type = oneOf(['function', 'function', 'custom']);
  return {
    index: pick(focus === 'tools' ? 2 : 3),
    ...some({
      id: [40, id('call')], type: [50, () => type],
      [type === 'custom' ? 'custom' : 'function']: [90, () => some({ name: [50, () => oneOf(['f', 'g', ''])], [type === 'custom' ? 'input' : 'arguments']: [80, () => oneOf(['{"a', '":1}', '', 'x'])] })],
      provider_specific_fields: [focus === 'tools' ? 60 : 20, () => oneOf<unknown>([{ a: pick(4) }, { a: pick(4) }, { b: 2, a: 3 }, null, 'text'])],
      extra_content: [focus === 'tools' ? 50 : 20, () => oneOf<unknown>([{ google: { thought_signature: `t${pick(3)}`, other: 1 } }, { google: { thought_signature: '' } }, { google: {} }, { vendor: 1 }, null])],
      vendor: [10, () => oneOf(['v', 'w'])],
    }),
  };
};
const chatChoice = () => ({
  index: oneOf([0, 0, 0, 1, 2]),
  delta: some({
    role: [30, () => 'assistant'], content: [60, () => oneOf([word(), word(), null])], refusal: [10, () => oneOf([word(), null])], reasoning_text: [20, () => oneOf([word(), null])], reasoning_opaque: [10, () => oneOf(['op1', 'op2', null])],
    reasoning_items: [10, () => oneOf<unknown>([[{ type: 'reasoning', id: 'i' }], [], null])], reasoning_details: [focus === 'details' ? 90 : 25, () => oneOf<unknown>([many(1 + pick(3), reasoningDetail), many(1 + pick(3), reasoningDetail), [], null, { odd: 1 }])],
    function_call: [8, () => some({ name: [60, () => oneOf(['f', ''])], arguments: [80, word] })], tool_calls: [focus === 'tools' ? 90 : 25, () => oneOf([many(1 + pick(2), chatToolCall), many(1 + pick(2), chatToolCall), [], null])],
    audio: [10, () => oneOf<unknown>([some({ id: [80, id('audio')], expires_at: [80, () => 1700 + pick(3)], data: [80, () => 'AAAA'], transcript: [80, word] }), null])], vendor_delta: [10, extraValue],
  }),
  ...some({ finish_reason: [60, () => oneOf([null, null, '', 'stop', 'tool_calls', 'length'])], logprobs: [15, () => oneOf<unknown>([null, { content: [logprob()], refusal: null }, { content: null, refusal: [logprob()] }, { content: [] }, {}])], vendor_choice: [10, extraValue] }),
});
const chatChunk = () => ({
  ...some({
    id: [80, id('chatcmpl')], object: [90, () => 'chat.completion.chunk'], created: [80, () => oneOf([0, 1700000000, 1700000001])], model: [80, () => oneOf(['m', 'n', ''])], system_fingerprint: [30, () => oneOf(['fp1', 'fp2', '', null])],
    service_tier: [30, () => oneOf(['default', 'priority', '', null])], usage: [20, () => oneOf<unknown>([null, { prompt_tokens: pick(9), completion_tokens: 2, total_tokens: 11 }])], vendor_chunk: [15, extraValue],
  }),
  choices: many(oneOf([0, 1, 1, 1, 1, 2]), chatChoice),
});

const completionsLogprobs = () => oneOf<unknown>([null, some({ tokens: [70, () => ['a']], token_logprobs: [70, () => [-1.5, null]], top_logprobs: [50, () => oneOf<unknown>([null, [{ a: 1 }]])], text_offset: [70, () => [pick(9)]], vendor: [20, () => pick(5)] }), 'odd']);
const completionsChunk = () => ({
  ...some({
    id: [80, id('cmpl')], object: [90, () => 'text_completion'], created: [80, () => oneOf([0, 1700000000])], model: [80, () => oneOf(['m', 'n', ''])], system_fingerprint: [30, () => oneOf(['fp1', 'fp2', ''])], service_tier: [30, () => oneOf(['default', 'priority', null])],
    usage: [20, () => oneOf<unknown>([null, { prompt_tokens: pick(9), completion_tokens: 2, total_tokens: 11 }])], vendor_chunk: [10, () => 'v'],
    choices: [95, () => many(oneOf([0, 1, 1, 2]), () => ({ index: oneOf([0, 0, 1, 2]), ...some({ text: [85, word], finish_reason: [50, () => oneOf([null, '', 'stop', 'length'])], logprobs: [25, completionsLogprobs] }) }))],
  }),
});

const imagesEvent = () => {
  const family = oneOf(['image_generation', 'image_edit']);
  const kind = oneOf(['partial_image', 'partial_image', 'partial_image', 'other']);
  return { type: `${family}.${kind}`, ...some({ b64_json: [80, () => 'cGFydA=='], partial_image_index: [80, () => pick(3)] }) };
};
const imagesFinal = () => ({
  ...some({ type: [97, () => `${oneOf(['image_generation', 'image_edit'])}.completed`] }),
  ...some({ created_at: [80, () => 1700000000 + pick(3)], b64_json: [85, () => oneOf(['aW1n', ''])], background: [50, () => 'opaque'], output_format: [50, () => 'png'], size: [50, () => '1024x1024'], quality: [50, () => oneOf(['high', null])], usage: [60, () => oneOf<unknown>([{ total_tokens: 5 }, null])] }),
});
const audioEvent = () => ({ ...some({ type: [95, () => oneOf(['transcript.text.delta', 'transcript.text.segment', 'transcript.text.done.x'])] }), ...some({ delta: [70, word], text: [30, word], logprobs: [20, () => [logprob()]] }) });

const geminiPartOf = () => oneOf<() => Record<string, unknown>>([
  () => ({ text: word() }), () => ({ text: word() }), () => ({ text: word() }), () => ({ text: word(), thought: oneOf([true, false]) }), () => ({ text: word(), thoughtSignature: 'sig' }), () => ({ thoughtSignature: 'sig' }),
  () => ({ functionCall: { name: 'f', args: { a: pick(3) } } }), () => ({ inlineData: { mimeType: 'image/png', data: 'AAAA' } }), () => ({ executableCode: { language: 'PYTHON', code: '1' } }),
])();
const geminiLogprobs = () => some({ chosenCandidates: [70, () => [{ token: word(), logProbability: -1 }]], topCandidates: [60, () => [{ candidates: [] }]], logProbabilitySum: [60, () => oneOf([-0.5, -0.25, 0, 0.1, 0.2])] });
const geminiCandidate = () => some({
  content: [85, () => some({ role: [70, () => 'model'], parts: [90, () => many(oneOf([0, 1, 1, 2, 3]), geminiPartOf)] })],
  finishReason: [30, () => oneOf(['', 'FINISH_REASON_UNSPECIFIED', 'STOP', 'MAX_TOKENS'])],
  index: [50, () => oneOf([0, 0, 1, 2])], finishMessage: [10, word], safetyRatings: [20, () => [{ category: 'c', probability: oneOf(['LOW', 'HIGH']) }]], logprobsResult: [20, geminiLogprobs],
  citationMetadata: [15, () => ({ citationSources: many(pick(3), index => ({ startIndex: index })) })], avgLogprobs: [10, () => -0.5], groundingMetadata: [15, () => oneOf([{ webSearchQueries: ['q'] }, { groundingChunks: [{ web: { uri: 'u' } }] }])], vendor: [10, extraValue],
});
const geminiEvent = () => some({
  candidates: [90, () => many(oneOf([0, 1, 1, 1, 2]), geminiCandidate)],
  modelVersion: [60, () => oneOf(['gemini-3', 'gemini-3-pro'])], responseId: [60, id('r')], usageMetadata: [50, () => ({ promptTokenCount: 3, candidatesTokenCount: pick(9) })], promptFeedback: [10, () => oneOf([{}, { blockReason: '' }, { blockReason: 'BLOCK_REASON_UNSPECIFIED' }, { blockReason: 'BLOCKED_REASON_UNSPECIFIED' }, { safetyRatings: [] }, { blockReason: null }])],
  createTime: [15, () => oneOf(['t1', 't2'])], vendor: [10, extraValue], error: [5, () => oneOf([null, 'text'])],
});

const protocols: Protocol[] = [
  {
    name: 'openai-chat-completions',
    decode: chat.decodeOpenAIChatCompletionsStream,
    collect: chat.collectOpenAIChatCompletionsProtocolEventsToResult,
    toSse: chat.openaiChatCompletionsProtocolFrameToSSEFrame,
    finals: () => [chatChunk(), { ...chatChunk(), choices: [0, 1, 2].slice(0, 1 + pick(3)).map(index => ({ index, delta: {}, finish_reason: 'stop' })) }, { choices: [], usage: { total_tokens: 3 } }],
    event: chatChunk,
  },
  {
    name: 'openai-completions',
    decode: completions.decodeOpenAICompletionsStream,
    collect: async frames => {
      const events: unknown[] = [];
      for await (const frame of frames as AsyncIterable<any>) if (frame.type === 'event') events.push(frame.event);
      return await completions.reassembleOpenAICompletionsEvents(iterate(events));
    },
    toSse: completions.openaiCompletionsProtocolFrameToSSEFrame,
    event: completionsChunk,
  },
  { name: 'openai-images', decode: images.decodeOpenAIImagesStream, collect: images.collectOpenAIImagesProtocolEventsToResult, toSse: images.openaiImagesProtocolFrameToSSEFrame, finals: () => [imagesFinal()], event: imagesEvent },
  { name: 'openai-audio', decode: audio.decodeOpenAIAudioTranscriptionsStream, finals: () => [{ type: 'transcript.text.done', ...some({ text: [90, word], usage: [50, () => ({ seconds: 3 })] }) }], event: audioEvent },
  {
    name: 'gemini-generate-content',
    decode: geminiStream.decodeGeminiGenerateContentStream,
    collect: gemini.collectGeminiGenerateContentProtocolEventsToResult,
    toSse: gemini.geminiGenerateContentProtocolFrameToSSEFrame,
    finals: () => [oneOf<unknown>([{ candidates: [0, 1, 2].slice(0, 1 + pick(3)).map(index => ({ index, finishReason: 'STOP' })) }, { promptFeedback: { blockReason: 'SAFETY' }, ...some({ candidates: [30, () => [geminiCandidate()]] }) }])],
    event: geminiEvent,
  },
];

const oddFrames: Frame[] = [
  { type: 'sse', data: '' }, { type: 'sse', data: '  \n' }, { type: 'sse', data: 'nope' }, { type: 'sse', data: 'nope', event: 'named' }, { type: 'sse', data: '[1]' }, { type: 'sse', data: '"x"', event: 'named' }, { type: 'sse', data: 'null', event: '' },
  { type: 'sse', data: '\ufeff{"a":' }, { type: 'sse', data: ' [DONE] ' }, { type: 'sse-raw', data: '{"error":{"code":503,"status":"UNAVAILABLE","message":"later"}}' }, { type: 'sse-raw', data: '{"broken"' }, { type: 'sse-raw', data: ' {} ' },
];

const streamCases = [];
for (const protocol of protocols) {
  for (let round = 0; round < (protocol.name === 'openai-chat-completions' ? 320 : 160); round++) {
    focus = oneOf(['mixed', 'tools', 'tools', 'details']);
    const payloads: unknown[] = many(pick(6), protocol.event);
    if (protocol.finals && chance(80)) payloads.push(...protocol.finals());
    const frames: Frame[] = payloads.map(payload => ({ type: 'sse', data: JSON.stringify(payload), ...chance(20) ? { event: oneOf(['message', '']) } : {} }));
    if (chance(8)) frames.splice(pick(frames.length + 1), 0, { type: 'sse', data: JSON.stringify(errorEvent()) });
    if (chance(20)) frames.splice(pick(frames.length + 1), 0, oneOf(oddFrames));
    if (chance(60)) frames.push({ type: 'sse', data: '[DONE]' });
    if (chance(10)) frames.push({ type: 'sse', data: JSON.stringify(protocol.event()) });

    const expectedChoices = 1 + pick(3);
    const events: unknown[] = [];
    let error: { kind: string; message: string; raw?: string } | null = null;
    for await (const item of protocol.decode(iterate(frames.map(frame => common.streamOk(frame))), { expectedChoices })) {
      if (!item.ok) {
        error = { kind: item.error.kind, message: item.error.message, ...item.error.raw === undefined ? {} : { raw: item.error.raw } };
        break;
      }
      // Image and audio decoders yield the event beside its frame.
      events.push('frame' in item.value ? item.value.event : item.value);
    }
    const input = copy(events);
    const protocolFrames = [...events.map(event => common.eventFrame(event)), ...chance(90) ? [common.doneFrame()] : []];
    const includeUsageChunk = chance(50);
    const sse = protocol.toSse && protocolFrames.map(frame => plainFrame(protocol.toSse!(frame, { includeUsageChunk })));
    const collected = protocol.collect && await attemptAsync(() => protocol.collect!(iterate(protocolFrames)));
    streamCases.push({ protocol: protocol.name, expectedChoices, frames, events: input, error, done: protocolFrames.length > events.length, includeUsageChunk, sse, collected });
  }
}

// ---- What is left of the protocols.

const messages = many(60, () => ({
  role: 'assistant',
  ...some({ content: [70, word], refusal: [40, () => null], audio: [60, () => oneOf<unknown>([null, { id: 'a', data: 'AAAA', expires_at: 5, transcript: 't' }])], tool_calls: [30, () => []], vendor: [20, extraValue] }),
})).map(message => ({ message, input: chat.toOpenAIChatCompletionsInputAssistantMessage(copy(message)) }));

const parts = [
  {}, { text: '' }, { text: 'a', inlineData: {} }, { thoughtSignature: 's' }, { thought: true }, { thought: true, x: 1 }, { toolCall: {} }, { toolResponse: {} }, { fileData: {} }, { codeExecutionResult: {} }, { executableCode: {} }, { functionResponse: {} }, { functionCall: {} },
  { inlineData: {} }, { toolResponse: {}, functionCall: {}, text: 'a' }, { text: 'x', thoughtSignature: 's' }, { videoMetadata: {}, inlineData: {} },
].map(part => ({ part, has: geminiPart.hasGeminiGenerateContentPartData(part), ...attempt(() => geminiPart.geminiGenerateContentPartKind(part)) }));

const geminiRequests = [
  {}, { generationConfig: {} }, { generationConfig: { responseModalities: [] } }, { generationConfig: { responseModalities: [5] } }, { generationConfig: { responseModalities: ['TEXT', 'IMAGE'] } }, { generationConfig: { responseModalities: ['image'] } }, { generationConfig: { responseModalities: ['TEXT'] } },
  { contents: [] }, { contents: [{}] }, { contents: [{ parts: [{ inlineData: { mimeType: 'image/png', data: '' } }] }] }, { contents: [{ parts: [{ thought: true, inlineData: { mimeType: 'image/png', data: '' } }] }] }, { contents: [{ parts: [{ thought: false, inlineData: { mimeType: 'IMAGE/PNG; q=1', data: '' } }] }] },
  { contents: [{ parts: [{ text: 'x' }, { inlineData: { mimeType: 'audio/wav', data: '' } }] }, { parts: [{ inlineData: { mimeType: 'image/webp', data: '' } }] }] }, { contents: [{ parts: [{ inlineData: { mimeType: 'nope', data: '' } }] }] },
].map(payload => ({ payload, wantsImage: gemini.geminiGenerateContentWantsImageOutput(payload), hasImages: gemini.hasGeminiGenerateContentInlineInputImages({ contents: [], ...payload }) }));

const mergedLogprobs = many(60, () => [chance(20) ? null : geminiLogprobs(), chance(20) ? null : geminiLogprobs()]).map(([earlier, later]) => ({
  earlier, later, merged: geminiReassemble.mergeGeminiGenerateContentLogprobsResult(earlier ?? undefined, later ?? undefined) ?? null,
}));

const blockReasons = [null, '', 'SAFETY', 'BLOCK_REASON_UNSPECIFIED', 'BLOCKED_REASON_UNSPECIFIED', 'FINISH_REASON_UNSPECIFIED', 'STOP'].map(reason => ({
  reason, blocks: geminiResult.isGeminiGenerateContentPromptBlockReason(reason), finishes: geminiReassemble.isGeminiGenerateContentTerminalFinishReason(reason),
}));

const upload = (name: string, mediaType: string, text: string) => ({ type: 'upload', file: { name, mediaType, bytes: new TextEncoder().encode(text) } });
const png = 'data:image/png;base64,cG5n';
const editSources = [
  upload('a.png', 'image/png', 'png!'), upload('b', 'image/webp', ''), { type: 'inline', reference: { image_url: png } }, { type: 'inline', reference: { image_url: 'data:image/png;base64,c G 5 n' } }, { type: 'inline', reference: { image_url: 'data:image/png;base64,!' } },
  { type: 'inline', reference: { image_url: png, detail: 'high' } }, { type: 'reference', reference: { image_url: 'https://x/a.png' } }, { type: 'reference', reference: { file_id: 'file_1' } }, { type: 'inline', reference: { image_url: 'data:text/plain;base64,cG5n' } },
];
const editParameters: Record<string, unknown>[] = [{}, { prompt: 'p', n: 2, stream: true }, { prompt: 'p', temperature: 0.5, big: 1e21 }, { nested: { a: 1 } }, { nothing: null }, { model: 'mine', images: 'mine' }, { list: [1] }];
const plainFile = (file: any) => ({ name: file.name, mediaType: file.mediaType, bytes: Buffer.from(file.bytes).toString('hex') });
const plainBody = (body: any) => body.kind === 'multipart'
  ? { kind: 'multipart', parts: body.parts.map((part: any) => ({ name: part.name, value: typeof part.value === 'string' ? part.value : plainFile(part.value) })) }
  : body;
const edits = many(220, () => {
  const sources = chance(60) ? editSources.slice(0, 4) : editSources;
  return { images: many(oneOf([1, 1, 2, 3]), () => oneOf(sources)), ...chance(35) ? { mask: oneOf(sources) } : {}, parameters: chance(60) ? editParameters[pick(3)]! : oneOf(editParameters) };
}).map(request => {
  const plain = (source: any) => source.type === 'upload' ? { type: 'upload', file: plainFile(source.file) } : source;
  return {
    request: { images: request.images.map(plain), ...request.mask ? { mask: plain(request.mask) } : {}, parameters: request.parameters },
    json: images.serializeOpenAIImagesEditsJsonPayload(request, 'served'),
    body: plainBody(images.serializeOpenAIImagesEditsRequest(request, 'served')),
  };
});

const transcriptionFile = { name: 'a.wav', mediaType: 'audio/wav', bytes: new TextEncoder().encode('RIFF') };
const transcription = [
  [['file', transcriptionFile], ['model', 'mine']], [['model', 'mine'], ['file', transcriptionFile], ['include[]', 'logprobs'], ['include[]', 'x'], ['model', 'again']], [],
].map(entries => ({
  entries: entries.map(([name, value]) => ({ name, value: typeof value === 'string' ? value : plainFile(value) })),
  field: plainBody(audio.serializeModelFieldOpenAIAudioTranscriptionRequest({ entries: entries.map(([name, value]) => ({ name, value })) }, 'served')),
  path: plainBody(audio.serializeModelPathOpenAIAudioTranscriptionRequest({ entries: entries.map(([name, value]) => ({ name, value })) })),
}));

const tiers = ['fast', 'priority', 'FAST', '', 'default', null].map(tier => ({ tier, fast: common.isFastServiceTier(tier) }));

const out = {
  reads, writes, mediaTypes, dataUrls, extras, splitInput, splitOutput, statuses, errorBodies, payloads, streams: streamCases, messages, parts, geminiRequests, mergedLogprobs, blockReasons, edits, transcription, tiers,
  rerank, decision,
};
const target = join(repoRoot, 'crates/libs/protocols/tests/protocols.generated.json');
writeFileSync(target, `${JSON.stringify(out)}\n`);

const outcomes: Record<string, number> = {};
for (const item of streamCases) {
  const outcome = item.error ? item.error.kind : item.collected && 'error' in item.collected ? 'collect error' : 'result';
  outcomes[`${item.protocol} ${outcome}`] = (outcomes[`${item.protocol} ${outcome}`] ?? 0) + 1;
}
console.log(outcomes, Buffer.byteLength(JSON.stringify(out)), Object.keys(rerank), Object.keys(decision));
