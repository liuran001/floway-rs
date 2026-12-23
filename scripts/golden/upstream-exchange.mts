// What `upstreams/core/runtime` sends for a body and makes of a response.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/upstream-exchange.mts [responses] [seed] [file]
import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, many, oneOf, pick, reseed } from './translate/random.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const count = Number(process.argv[2] ?? 260);
reseed(Number(process.argv[3] ?? 61));
const file = process.argv[4] ?? join(repoRoot, 'crates/upstreams/core/runtime/tests/exchange.generated.json');

const load = (path: string) => import(pathToFileURL(join(process.env.FLOWAY_TS_DIR!, path)).href);
const runtime = 'upstreams/core/runtime';
const { compose, defineStep, required, isStream, unwrapSecret } = await load('libs/pipeline/src/index.ts');
const { createLazyText } = await ts('json/shared/src/lazy-text.ts');
const { upstreamSpace, protocolOpSpaces, OPERATION_RESPONSE, UPSTREAM_REQUEST, UPSTREAM_ANTHROPIC_REQUEST, UPSTREAM_OPENAI_RESPONSES_REQUEST } = await load(`${runtime}/src/pipeline/space.ts`);
const { PROTOCOL_OPS } = await load(`${runtime}/src/pipeline/ops.ts`);
const { createDecodeOpenAIResponsesStage, createDecodeProtocolResponseStage } = await load(`${runtime}/src/pipeline/stages/decode-protocol-response.ts`);
const { readHttpResponseStage } = await load(`${runtime}/src/pipeline/stages/read-http-response.ts`);
const { sendHttpStage } = await load(`${runtime}/src/pipeline/stages/send-http.ts`);
const { runPipeline, stubUpstreamModel, stubUpstreamServices, stubUpstreamSnapshot } = await load(`${runtime}/__tests__/pipeline/helpers.ts`);
const { serializeHttpRequestBody } = await load(`${runtime}/src/http/body.ts`);
const opaque = await load(`${runtime}/src/opaque-trailer.ts`);
const { UpstreamModelsUnavailableError } = await load(`${runtime}/src/models-fetch.ts`);

const base64 = (bytes: Uint8Array) => Buffer.from(bytes).toString('base64');
const utf8 = (text: string) => new TextEncoder().encode(text);

// --- Responses -----------------------------------------------------------

const event = (value: unknown, name?: string) => `${name === undefined ? '' : `event: ${name}\n`}data: ${typeof value === 'string' ? value : JSON.stringify(value)}\n\n`;
const typed = (value: any) => event(value, value.type);
const STREAMS = [
  event({ id: 'c', object: 'chat.completion.chunk', created: 1, model: 'm', choices: [{ index: 0, delta: { role: 'assistant', content: 'Hé' }, finish_reason: null }] })
    + event('{"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1.0,"completion_tokens":2,"total_tokens":3}}') + event('[DONE]'),
  event({ id: 'c', choices: [{ index: 0, delta: { content: 'x' }, finish_reason: 'stop' }] }) + event({ id: 'c', choices: [{ index: 1, delta: { content: 'y' }, finish_reason: 'stop' }] }),
  typed({ type: 'message_start', message: { id: 'msg', type: 'message', role: 'assistant', content: [], model: 'm', stop_reason: null, usage: { input_tokens: 3, output_tokens: 1 } } })
    + typed({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } }) + typed({ type: 'ping' })
    + typed({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'hi\n' } }) + typed({ type: 'content_block_stop', index: 0 })
    + typed({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 4 } }) + typed({ type: 'message_stop' }),
  typed({ type: 'response.created', sequence_number: 0, response: { id: 'r', object: 'response', status: 'in_progress', output: [] } })
    + typed({ type: 'response.output_text.delta', sequence_number: 1, item_id: 'i', output_index: 0, content_index: 0, delta: 'a' })
    + typed({ type: 'response.completed', sequence_number: 2, response: { id: 'r', object: 'response', status: 'completed', output: [], usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } } }),
  event({ candidates: [{ content: { role: 'model', parts: [{ text: 'a' }] }, index: 0 }] })
    + event({ candidates: [{ content: { role: 'model', parts: [{ text: 'b' }] }, finishReason: 'STOP', index: 0 }], usageMetadata: { promptTokenCount: 1, candidatesTokenCount: 2, totalTokenCount: 3 } }),
  event({ id: 'cmpl', object: 'text_completion', choices: [{ text: 'a', index: 0, finish_reason: 'stop' }] }) + event('[DONE]'),
  typed({ type: 'image_generation.partial_image', partial_image_index: 0, b64_json: 'aGk=' }) + typed({ type: 'image_generation.completed', b64_json: 'aGk=', usage: { total_tokens: 3 } }),
  typed({ type: 'transcript.text.delta', delta: 'he' }) + typed({ type: 'transcript.text.done', text: 'hey', usage: { type: 'tokens', total_tokens: 3 } }),
  typed({ type: 'error', error: { type: 'overloaded_error', message: 'busy' } }),
  event({ error: { message: 'late', type: 'server_error', code: 'x' } }),
  ': comment\n\n{"error":{"message":"bare","type":"server_error"}}\n\n',
  '',
];
const BODIES = [
  '{"id":"x","object":"list","data":[{"index":0,"embedding":[0.10,1e-7]}],"usage":{"prompt_tokens":2,"total_tokens":2}}',
  '{"input_tokens":12}', '{"totalTokens":5.0}', '[1,2]', 'null', '7', '"text"', '  ', 'plain text', '\ufeff{"a":1}', '\ufeffwörds',
  '{"error":{"message":"bad","type":"invalid_request_error","param":null,"code":"c"}}',
  '{"type":"error","error":{"type":"rate_limit_error","message":"slow"},"request_id":"r"}',
  '{"error":{"code":400,"message":"bad","status":"INVALID_ARGUMENT","details":[]}}', '{"error":"flat"}', '{"detail":"nope"}', '{"broken":',
  '{"id":"resp_1","object":"response.compaction","created_at":5,"output":[{"type":"message","role":"user","content":[{"type":"input_text","text":"q"}]},{"type":"compaction","id":"cmp","encrypted_content":"e"}],"usage":{"input_tokens":9,"output_tokens":3,"total_tokens":12}}',
  '{"id":"rr","results":[{"index":1,"relevance_score":0.5},{"index":0,"relevance_score":0.25}],"meta":{"billed_units":{"search_units":1}}}',
  '{"object":"list","model":"m","data":[{"index":0,"relevance_score":0.5}],"usage":{"total_tokens":4}}',
  '{"model":"m","answers":{},"usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":5},"cached_input_tokens":5,"output_tokens":1}}',
  `{"long":"${'\u{1f600}'.repeat(700)}"}`, `x${'\u{1f600}'.repeat(700)}`,
].map(utf8).concat([new Uint8Array([0xff, 0xfe, 0x41]), new Uint8Array([0xef, 0xbb, 0xbf, 0x41, 0xc3]), utf8('{"model":"m","answers":{},"usage":{"input_tokens":5.0,"output_tokens":0}}')]);
const TYPES = ['application/json', 'application/json; charset=utf-8', 'text/event-stream', 'text/event-stream; charset=utf-8', 'text/plain', 'application/problem+json', '', ' ', 'nonsense', undefined];

const MODELS = {
  cohere: { rerankTarget: { protocol: 'cohere-v2' }, decisionTarget: { protocol: 'typesafe-systemone' } },
  bare: {},
} as Record<string, object>;
// The streams, successful and error bodies each operation knows.
const OWN: Record<string, readonly [readonly number[], readonly number[], readonly number[]]> = {
  openaiChatCompletions: [[0, 1, 9], [], [11]], openaiResponses: [[3, 9], [17], [11]], anthropicMessages: [[2, 8], [], [12]],
  anthropicMessagesCountTokens: [[], [1], [12]], geminiGenerateContent: [[4, 9], [], [13]], geminiGenerateContentCountTokens: [[], [2], [13]],
  openaiCompletions: [[5, 9], [0], [11]], openaiEmbeddings: [[], [0], [11]], openaiImagesGenerations: [[6, 8], [0], [11]],
  openaiImagesEdits: [[6], [0], [11]], openaiAudioTranscriptions: [[7, 8], [8, 0], [11]], rerank: [[], [18], [11]],
  decision: [[], [20, 25], [11]], alphaSearch: [[], [0], [11]],
};
const requestFor = (op: string, compact: boolean) => {
  const payload = op === 'openaiChatCompletions' ? { messages: [], ...(chance(30) ? { n: 2 } : {}) } : {};
  if (op === 'openaiResponses') return { payload, action: compact ? 'compact' : 'generate' };
  return op.startsWith('anthropicMessages') ? { payload, anthropicBeta: [] } : { payload };
};
const requestKeys = (op: string) => op === 'openaiResponses' ? UPSTREAM_OPENAI_RESPONSES_REQUEST
  : op.startsWith('anthropicMessages') ? UPSTREAM_ANTHROPIC_REQUEST : UPSTREAM_REQUEST;
const pipelines = Object.fromEntries(Object.keys(PROTOCOL_OPS).map(op => [op, compose({
  name: `golden:${op}`,
  spaces: [upstreamSpace, protocolOpSpaces[op]],
  request: requestKeys(op),
  response: OPERATION_RESPONSE,
  stages: [
    defineStep({
      name: 'golden:request',
      request: {
        needs: { upstream: required() },
        provides: { 'outbound.http.url': required(), 'outbound.http.method': required(), 'outbound.http.headers': required(), 'outbound.http.body': required() },
      },
      execute: async (req: any, scope: any) => await scope.next({
        ...req, 'outbound.http.url': 'https://upstream.test/', 'outbound.http.method': 'POST', 'outbound.http.headers': [], 'outbound.http.body': { kind: 'none' },
      }),
    }),
    op === 'openaiResponses' ? createDecodeOpenAIResponsesStage() : createDecodeProtocolResponseStage(op),
    readHttpResponseStage,
    sendHttpStage,
  ],
} as any)]));

// Values carry their JSON as text, so that numbers keep their spelling.
const buffered = (body: any) => body.kind === 'json' ? { json: JSON.stringify(body.value) }
  : body.kind === 'text' ? { text: body.text } : body.kind === 'bytes' ? { bytes: base64(body.bytes) } : { none: true };
const innermost = (error: any): any => error.error === undefined ? error : innermost(error.error);
const failure = (error: any) => ({
  message: error.message,
  ...(error.bodySnippet === undefined ? {} : { snippet: error.bodySnippet }),
});
const responses = [];
for (let index = 0; index < count; index += 1) {
  const ops = Object.keys(PROTOCOL_OPS);
  const op = ops[index % ops.length]!;
  const [ownStreams, ownBodies, ownErrors] = OWN[op]!;
  const own = chance(65);
  const streams = own ? ownStreams.length > 0 && chance(ownBodies.length > 0 ? 55 : 70) : chance(45);
  const failed = chance(streams ? 8 : own ? 30 : 40);
  const known = failed ? ownErrors : ownBodies;
  let body: Uint8Array | null = streams ? utf8(own ? STREAMS[oneOf(ownStreams)]! : oneOf(STREAMS)) : own && known.length > 0 ? BODIES[oneOf(known)]! : oneOf(BODIES);
  if (streams && chance(20)) body = body.slice(0, pick(body.length + 1));
  const contentType = chance(85) ? streams ? 'text/event-stream' : 'application/json' : oneOf(TYPES);
  const status = failed ? oneOf([400, 401, 429, 500, 503]) : oneOf([200, 200, 201]);
  const breaks = body.length > 0 && chance(8) ? pick(body.length) : null;
  if (body.length === 0 && chance(50)) body = null;
  const headers = [...(contentType === undefined ? [] : [['content-type', contentType]]), ['x-request-id', 'r1']] as [string, string][];
  const chunks: Uint8Array[] = [];
  if (body !== null) {
    const sent = breaks === null ? body : body.slice(0, breaks);
    for (let at = 0; at < sent.length;) {
      const size = 1 + pick(200);
      chunks.push(sent.slice(at, at + size));
      at += size;
    }
  }
  const stream = body === null ? null : new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(chunk);
      if (breaks === null) controller.close();
    },
    pull(controller) {
      if (breaks !== null) controller.error(new Error('connection reset'));
    },
  });
  const model = chance(90) ? 'cohere' : 'bare';
  const request = requestFor(op, !streams && chance(80));
  const fetcher = async () => new Response(stream, { status, headers });
  let result: any;
  try {
    await runPipeline(pipelines[op], {
      upstream: stubUpstreamSnapshot(), model: stubUpstreamModel({ id: 'm', ...MODELS[model] }), ...request,
    }, stubUpstreamServices({ http: { fetcher: () => fetcher } }), {
      onResponse: async ({ response }: any, host: any) => {
        if (!response.ok) {
          const { kind, head, error, body } = response.error;
          result = { [kind]: kind === 'protocol' ? JSON.stringify(error) : kind === 'raw' ? buffered(body) : failure(error), status: head?.status ?? null };
          return;
        }
        const value = response.value.body;
        if (isStream(value)) {
          const events: unknown[] = [];
          result = { events, failed: null };
          for await (const item of host.open(value)) {
            if (item.ok) events.push(JSON.stringify(item.value.event !== undefined && item.value.frame !== undefined ? item.value.event : item.value));
            else result.failed = { message: innermost(item.error).message };
          }
          return;
        }
        result = op === 'rerank' || op === 'decision' ? { parsed: JSON.stringify(value.raw) }
          : ['openaiAudioTranscriptions', 'alphaSearch'].includes(op) ? { body: buffered(value) } : { value: JSON.stringify(value) };
      },
    });
  } catch (error: any) {
    result = { internal: error.message };
  }
  responses.push({
    op, model, request: JSON.stringify(request.payload), compact: (request as any).action === 'compact', status, headers,
    chunks: body === null ? null : chunks.map(base64), breaks: breaks !== null, result,
  });
}

// --- Request bodies ------------------------------------------------------

const files: Record<string, string> = {};
const jsonEscaped = (text: string) => utf8(JSON.stringify(text)).length - 2;
const blob = (content: Uint8Array | string, encoding: 'utf8' | 'base64-binary', broken: object = {}) => {
  const bytes = typeof content === 'string' ? utf8(content) : content;
  const text = encoding === 'utf8' ? new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes) : base64(bytes);
  const fileKey = `spill/${Object.keys(files).length}`;
  files[fileKey] = base64(bytes);
  const ref = {
    fileKey, encoding, rawByteLength: bytes.length, textByteLength: utf8(text).length,
    jsonEscapedByteLength: jsonEscaped(text), sha256: createHash('sha256').update(bytes).digest('hex'), ...broken,
  };
  return { kind: 'blob', blob: ref };
};
const inline = (text: string) => ({ kind: 'inline', text });
const randomBytes = (length: number) => Uint8Array.from({ length }, () => pick(256));
const longText = '\ufeffA "quoted" line\n\u0001 wörld \u{1f600}\\ '.repeat(2200);
const binary = randomBytes(70_001);
const LAZY: Record<string, any[]> = {
  text: [blob(longText, 'utf8')],
  mixed: [inline('data:image/png;base64,'), blob(binary, 'base64-binary')],
  several: [blob('a"b', 'utf8'), inline('\n'), blob(randomBytes(7), 'base64-binary'), inline('end')],
  missing: [blob('gone', 'utf8', { fileKey: 'spill/none' })],
  corrupt: [blob('changed', 'utf8', { sha256: '0'.repeat(64) })],
  short: [blob('longer than it says', 'utf8', { rawByteLength: 5 })],
  long: [blob('short', 'utf8', { rawByteLength: 50 })],
  notUtf8: [blob(new Uint8Array([0x61, 0xff, 0x62]), 'utf8')],
  cutUtf8: [blob(new Uint8Array([0x61, 0xe4, 0xbd]), 'utf8')],
  lessEscaped: [blob('a"b', 'utf8', { jsonEscapedByteLength: 3 })],
  moreEscaped: [blob('a"b', 'utf8', { jsonEscapedByteLength: 9 })],
};
const store = {
  get: async (key: string) => files[key] === undefined ? null : new Uint8Array(Buffer.from(files[key]!, 'base64')),
  getStream: async (key: string) => {
    if (files[key] === undefined) return null;
    const bytes = new Uint8Array(Buffer.from(files[key]!, 'base64'));
    return new ReadableStream<Uint8Array>({
      start(controller) {
        for (let at = 0; at < bytes.length; at += 65536) controller.enqueue(bytes.slice(at, at + 65536));
        controller.close();
      },
    });
  },
};
const half = randomBytes(4);
const b64 = (bytes: Uint8Array) => base64(bytes);
// Base64 in a UTF-8 blob, split anywhere.
const asText = b64(randomBytes(70_000));
const FILES: Record<string, any> = {
  plain: { name: 'a "b"\r\n.png', mediaType: 'image/png', bytes: 'AAEC' },
  untyped: { name: 'x', mediaType: '', bytes: '' },
  badType: { name: 'x', mediaType: 'a\r\nb: c', bytes: '' },
  direct: { name: 'd', mediaType: 'image/png', chunks: LAZY.mixed!.slice(1), byteLength: binary.length },
  directWrong: { name: 'd', mediaType: 'image/png', chunks: LAZY.mixed!.slice(1), byteLength: 3 },
  joined: { name: 'j', mediaType: 'image/png', chunks: [inline(b64(half.slice(0, 3))), blob(half, 'base64-binary')], byteLength: 7 },
  padded: { name: 'p', mediaType: 'image/png', chunks: [blob(half, 'base64-binary'), inline('AAAA')], byteLength: 7 },
  text: { name: 't', mediaType: 'image/png', chunks: [inline(asText.slice(0, 5)), blob(asText.slice(5), 'utf8')], byteLength: 70_000 },
  tooMany: { name: 't', mediaType: 'image/png', chunks: [blob(asText, 'utf8')], byteLength: 9 },
  tooFew: { name: 't', mediaType: 'image/png', chunks: [blob('AAAA', 'utf8')], byteLength: 9 },
  cut: { name: 't', mediaType: 'image/png', chunks: [blob('AAAAA', 'utf8')], byteLength: 3 },
  notBase64: { name: 't', mediaType: 'image/png', chunks: [blob('AA*A', 'utf8')], byteLength: 3 },
  gone: { name: 't', mediaType: 'image/png', chunks: LAZY.missing, byteLength: 3 },
};
const revive = (value: any): any => typeof value === 'string' && value.startsWith('@lazy:') ? createLazyText(LAZY[value.slice(6)]!)
  : Array.isArray(value) ? value.map(revive)
  : value !== null && typeof value === 'object' && Object.getPrototypeOf(value) === Object.prototype ? Object.fromEntries(Object.entries(value).map(([key, entry]) => [key, revive(entry)])) : value;
const upload = ({ name, mediaType, bytes, chunks, byteLength }: any) => chunks === undefined
  ? { name, mediaType, bytes: new Uint8Array(Buffer.from(bytes, 'base64')) } : { name, mediaType, lazyBase64: createLazyText(chunks), byteLength };
const read = async (body: any) => {
  const reader = (body instanceof Uint8Array ? new Blob([body]).stream() : body.open()).getReader();
  const parts: Uint8Array[] = [];
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return Buffer.concat(parts);
    parts.push(value);
  }
};
const requests = [];
const describeBody = [
  { none: true }, { text: 'Grüße' }, { bytes: 'AP8=', mediaType: null }, { bytes: 'AP8=', mediaType: 'audio/wav' }, { bytes: 'AP8=', mediaType: ' ' },
  { json: '{"a":[1.0,"é\\n",{"b":null}],"z":true}' },
  ...Object.keys(LAZY).map(name => ({ json: `{"model":"m","input":[{"text":"@lazy:${name}"},1]}` })),
  { json: '["@lazy:text","@lazy:mixed","@lazy:several"]' }, { json: '"@lazy:mixed"' },
  { parts: [] }, { parts: [['model', 'm'], ['a"\n', 'v\r\nw']] },
  ...Object.keys(FILES).map(name => ({ parts: [['image[]', { file: name }], ['prompt', 'draw']] })),
  { parts: [['a', { file: 'plain' }], ['b', { file: 'direct' }], ['c', { file: 'joined' }]] },
] as any[];
for (const body of describeBody) {
  for (const headers of [[], [['Content-Type', 'x/y'], ['x-a', '1']]] as [string, string][][]) {
    const input = body.none ? { kind: 'none' } : body.text !== undefined ? { kind: 'text', text: body.text }
      : body.bytes !== undefined ? { kind: 'bytes', bytes: new Uint8Array(Buffer.from(body.bytes, 'base64')), ...(body.mediaType === null ? {} : { mediaType: body.mediaType }) }
      : body.json !== undefined ? { kind: 'json', value: revive(parseJSONWithRawNumbers(body.json)) }
      : { kind: 'multipart', parts: body.parts.map(([name, value]: any) => ({ name, value: typeof value === 'string' ? value : upload(FILES[value.file]) })) };
    let result: any;
    try {
      const serialized = serializeHttpRequestBody(input, headers, store);
      const lines = serialized.headers.map(([name, value]: any) => [name, unwrapSecret(value)]);
      result = { headers: lines };
      if (serialized.body !== undefined) {
        result.contentLength = serialized.body.contentLength ?? serialized.body.byteLength;
        try {
          const bytes = await read(serialized.body);
          // Large bodies are compared by their hash.
          result.sent = bytes.length > 2000 ? createHash('sha256').update(bytes).digest('hex') : bytes.toString('base64');
        } catch (error: any) {
          result.failed = error.message;
        }
      }
    } catch (error: any) {
      result = { error: error.message };
    }
    requests.push({ body, headers, result });
  }
}

// --- Opaque values and model listing errors -------------------------------

const opaques = many(120, () => {
  const bytes = randomBytes(pick(12));
  const value = oneOf([() => base64(bytes), () => Buffer.from(bytes).toString('base64url'), () => 'wörd \u{1f600}\ud800', () => '', () => 'abc', () => base64(new Uint8Array([...bytes, 0, pick(6)]))])();
  const trailer = randomBytes(pick(9));
  const decoded = opaque.decodeOpaqueValue(value);
  const joined = opaque.appendOpaqueTrailer(chance(80) ? decoded : undefined, trailer);
  const split = (text: string, minimum: number) => {
    const found = opaque.splitOpaqueTrailer(text, minimum);
    return found === null ? null : [base64(found.original), base64(found.trailer)];
  };
  const minimum = pick(3);
  return {
    value, trailer: base64(trailer), minimum, origin: decoded.origin, bytes: base64(decoded.bytes), again: opaque.encodeOpaqueValue(decoded.bytes, decoded.origin),
    withoutOriginal: opaque.appendOpaqueTrailer(undefined, trailer), joined: opaque.appendOpaqueTrailer(decoded, trailer), split: split(joined, minimum), splitFrom: joined, splitValue: split(value, 1),
  };
});
const displayed = ['{"b":1.0,"a":[],"1":{},"c":"é\\u0001"}', 'nope', '', '"x"', `[${'"\u{1f600}",'.repeat(2500)}1]`, '\u{1f600}'.repeat(7000)].map(body => ({
  body, shown: new UpstreamModelsUnavailableError({ status: 500, headers: new Headers({ 'X-B': '1', a: '2' }), body }).displayResponse,
}));

writeFileSync(file, `{"files":${JSON.stringify(files)},\n"lazy":${JSON.stringify(LAZY)},\n"uploads":${JSON.stringify(FILES)},\n"responses":[\n${responses.map(value => JSON.stringify(value)).join(',\n')}\n],\n"requests":[\n${requests.map(value => JSON.stringify(value)).join(',\n')}\n],\n"opaques":${JSON.stringify(opaques)},\n"displayed":${JSON.stringify(displayed)}}\n`);
const kinds: Record<string, number> = {};
for (const { result } of responses) kinds[Object.keys(result)[0]!] = (kinds[Object.keys(result)[0]!] ?? 0) + 1;
console.log(responses.length, 'responses', kinds, requests.length, 'requests');
