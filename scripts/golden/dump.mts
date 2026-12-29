// Generates crates/gateway/dump/tests/dump.generated.json: requests recorded by
// gateway/dump `DumpAccumulator` and stored by `FileDumpStore`, as calls the
// Rust test repeats, with the rows, files and dashboard JSON they lead to.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/dump.mts [requests] [seed] [file]

import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { gunzipSync } from 'node:zlib';

import { chance, many, oneOf, pick, prose, raw, realize, reseed, word } from './translate/random.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';
import { migrationsDir } from '../floway.mjs';

type Any = any;
const { createNodeSqliteDatabase } = await ts('../platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await ts('../platforms/node/src/migrate.ts');
const { SqlRepo } = await ts('../gateway/repo/src/sql.ts');
const { DumpAccumulator } = await ts('../gateway/dump/src/accumulator.ts');
const { FileDumpStore } = await ts('../gateway/dump/src/dump-store.ts');
const { secret } = await ts('pipeline/src/secret.ts');

const REQUESTS = Number(process.argv[2] ?? 60);
reseed(Number(process.argv[3] ?? 9));
const START_MS = Date.UTC(2026, 0, 2, 3, 59, 59, 0);
let clock = START_MS;
Date.now = () => clock;

const SETUP = [
  `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret, dump_retention_seconds) VALUES ('kept', 1, 'kept', 'sk-1', '2026', '${'01'.repeat(32)}', 90), ('off', 1, 'off', 'sk-2', '2026', '${'02'.repeat(32)}', NULL)`,
  `INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, hue) VALUES ('u1', 'custom', 'First "one"', 'x', 'x', '{}', 12), ('u2', 'azure', 'Second', 'x', 'x', '{}', 0)`,
];
const db = createNodeSqliteDatabase(':memory:') as Any;
await applyMigrations(db, migrationsDir);
for (const sql of SETUP) await db.exec(sql);

const collect = async (stream: ReadableStream<Uint8Array>) => new Uint8Array(await new Response(stream).arrayBuffer());
const files = new Map<string, Uint8Array>();
// Low, so that many bodies have a file of their own.
const SPILL_THRESHOLD_BYTES = 100;
const store = new FileDumpStore(db, {
  put: async (key: string, bytes: Uint8Array) => void files.set(key, bytes),
  putStream: async (key: string, stream: ReadableStream<Uint8Array>) => void files.set(key, await collect(stream)),
  getStream: async (key: string) => files.has(key) ? new Response(files.get(key)).body : null,
  get: async (key: string) => files.get(key) ?? null,
  deleteKeys: async (keys: string[]) => keys.forEach(key => files.delete(key)),
}, { spillThresholdBytes: SPILL_THRESHOLD_BYTES });
const repo = new SqlRepo(db, store);
let published: unknown[] = [];
const broker = { publish: async (keyId: string, meta: unknown) => void published.push([keyId, meta]) };

const ERRORS = ['boom', 'two\n  lines\tand  more ', `long ${'é'.repeat(600)}`, `${'\u{1f600}'.repeat(260)}`, ''];
const CONTENT_TYPES = ['application/json', 'text/event-stream; charset=utf-8', 'image/png', 'multipart/form-data; boundary=x', 'text/plain', 'application/vnd.x+json', 'nonsense'];
const UPSTREAMS = ['u1', 'u2', 'gone'];
const base64 = (bytes: Uint8Array) => Buffer.from(bytes).toString('base64');
// Texts and files as they are, or by their hash when they are long.
const brief = (bytes: Uint8Array) => bytes.length > 3_000
  ? `${bytes.length} ${createHash('sha256').update(bytes).digest('hex')}`
  : base64(bytes);
const bytes = (): string => oneOf([
  () => '',
  () => base64(Buffer.from(prose())),
  () => base64(Buffer.from(JSON.stringify({ text: prose(), n: [1.5, null] }))),
  () => base64(Uint8Array.from({ length: pick(40) }, () => pick(256))),
  () => base64(Buffer.from(`\ufeff${'€uro\u0001'.repeat(chance(20) ? oneOf([6_000, 20_000]) : 3)}`)),
  () => base64(Buffer.from(`${'ß'.repeat(100)}`).subarray(0, 77)),
])();
const headers = () => many(pick(4), () => oneOf([
  () => ['Content-Type', oneOf(CONTENT_TYPES)],
  () => ['Authorization', `Bearer ${word()}`],
  () => ['x-api-key', 'k'],
  () => ['Set-Cookie', 'a=b'],
  () => ['x-thing', oneOf(['é', 'plain', '"quoted"'])],
])());
// A secret header is the only one of its name.
const sentHeaders = () => headers().map(([name, value], at, all) =>
  chance(30) && all.every(([other], index) => index === at || other !== name) ? [name, value, true] : [name, value]);
const event = () => oneOf([
  () => ({ type: 'delta', text: prose(), n: raw('1.0') }),
  () => ({ big: raw('12345678901234567890'), deep: { a: [true, null, { b: 'x' }] } }),
  () => ({}),
  () => null,
])();
const frame = () => chance(85) ? { type: 'event', event: event() } : { type: 'done' };
// Tokens are whole.
const quantity = (metric: string) => metric === 'rerank_searches' ? '0.5' : oneOf(['1', '12', '2500', '0', '123456']);
const METRICS = ['input_tokens', 'input_cache_read_tokens', 'input_cache_write_tokens', 'input_cache_write_1h_tokens', 'input_image_tokens', 'input_audio_tokens', 'output_tokens', 'output_image_tokens', 'rerank_searches'];
const someMetrics = () => METRICS.filter(() => chance(35));

const exchange = () => ({
  upstreamId: oneOf(UPSTREAMS),
  url: `https://up.example/${word()}`,
  method: 'POST',
  headers: sentHeaders(),
  body: chance(15) ? null : chance(40) ? { stream: many(pick(4), bytes) } : bytes(),
  response: chance(80) ? { status: oneOf([200, 429, 500]), headers: sentHeaders(), chunks: many(pick(5), bytes) } : null,
  end: oneOf(['finish', 'finish', 'finish', 'cancel', 'none', { fail: oneOf(ERRORS) }]),
});

const TARGETS = ['anthropicMessages', 'geminiGenerateContent', 'openaiResponses', 'openaiChatCompletions', 'openaiImagesGenerations', 'openaiImagesEdits'];
const step = (): unknown[] => oneOf<() => unknown[]>([
  () => ['requestedModel', word()],
  () => ['setUpstream', oneOf(UPSTREAMS)],
  () => ['setTtftMs', oneOf([12, 40.25, 0])],
  () => ['setTpotUs', oneOf([900, 1234.5])],
  () => ['setUpstreamRequestId', oneOf(['req-1', '', 'r'.repeat(200)])],
  () => ['beginFailoverAttempt'],
  () => ['markUpstreamAttemptError', oneOf(UPSTREAMS), oneOf([null, 429, 503]), oneOf([null, ...ERRORS])],
  () => ['consumeFailoverAttemptUpstreamError'],
  () => ['error', 'gateway'],
  () => ['error', 'upstream', oneOf(UPSTREAMS)],
  () => ['failed', oneOf(ERRORS), chance(50)],
  () => ['frame', frame()],
  () => ['frame', frame()],
  () => ['setUpstreamTargetApi', oneOf(TARGETS)],
  () => ['setUpstreamTargetApi', oneOf(TARGETS)],
  () => ['upstreamFrame', frame()],
  () => ['upstreamFrame', frame()],
  () => ['upstreamApiError', { status: 400, headers: headers(), body: chance(25) ? null : bytes() }],
  () => ['success', { model: word(), upstream: oneOf(UPSTREAMS) }, chance(20) ? null : Object.fromEntries(someMetrics().map(metric => [metric, quantity(metric)]))],
  () => ['recordUsageDetail', someMetrics().map(metric => ({ metric, quantity: quantity(metric), unitPrice: oneOf([null, '0.0000025', '0.00000000015', '3']) })), oneOf([{}, { serviceTier: 'flex' }]), ...oneOf([[], [null], ['priority']])],
  () => ['exchange', exchange()],
  () => ['exchange', exchange()],
])();

const withoutStack = (message: string) => Object.assign(new Error(message), { stack: undefined });
const decode = (text: string) => new Uint8Array(Buffer.from(text, 'base64'));
const httpHeaders = (lines: Any[]) => lines.map(([name, value, isSecret]) => [name, isSecret ? secret(value) : value]);

// Blobs are numbered as bodies grow large, which TypeScript notices a few
// promises later than Rust.
const settle = () => new Promise(resolve => setImmediate(resolve));

const run = async (dump: Any, [name, ...args]: Any[]) => {
  if (name === 'failed') return dump.failed(args[1] ? withoutStack(args[0]) : args[0]);
  if (name === 'frame' || name === 'upstreamFrame') return dump[name](args[0]);
  if (name === 'upstreamApiError') return dump.upstreamApiError({ ...args[0], body: args[0].body === null ? null : decode(args[0].body) });
  if (name !== 'exchange') return dump[name](...args) ?? null;
  const { body, response, end, ...request } = args[0];
  const recorder = dump.httpCapture?.({
    ...request,
    headers: httpHeaders(request.headers),
    body: body === null ? undefined : typeof body === 'string' ? decode(body) : new ReadableStream({
      start(controller) {
        for (const chunk of body.stream) controller.enqueue(decode(chunk));
        controller.close();
      },
    }),
  });
  if (recorder === undefined) return null;
  await settle();
  if (response !== null) {
    recorder.recordResponse({ status: response.status, headers: httpHeaders(response.headers) });
    for (const chunk of response.chunks) recorder.recordChunk(decode(chunk));
    await settle();
  }
  if (end === 'finish') recorder.finish();
  else if (end === 'cancel') recorder.cancel(withoutStack('This operation was aborted'));
  else if (end !== 'none') recorder.fail(withoutStack(end.fail));
  return null;
};

// Ids are random: each stands for the request that got it.
const idOf = new Map<string, string>();
const settledIds = (text: string) => [...idOf].reduce((text, [id, name]) => text.replaceAll(id, name), text);
// An error text may be cut inside a surrogate pair, which Rust text cannot be.
const settled = (text: string) => settledIds(text).replaceAll(/\\+ud83d(?=…)/g, '\ufffd');
const rows = async (sql: string, ...values: unknown[]) => (await db.prepare(sql).bind(...values).all()).results.map((row: Any) => Object.values(row));
const wire = async (keyId: string, id: string) => {
  const stream = await store.openWireStream(keyId, id);
  if (stream === null) return null;
  const text = new TextDecoder('utf-8', { ignoreBOM: true }).decode(await collect(stream));
  return brief(new TextEncoder().encode(settled(text)));
};

const requests = [];
for (let at = 0; at < REQUESTS; at++) {
  clock += oneOf([0, 1, 700, 4_000]);
  const keyId = chance(90) ? 'kept' : 'off';
  const input = {
    keyId,
    at: clock,
    request: { method: 'POST', path: oneOf(['/v1/messages', '/v1/responses']), headers: headers(), bodyByteLength: pick(5000), streamError: chance(10) ? 'body cut' : null },
    body: bytes(),
    capturePayloads: chance(85),
    requestLog: chance(80) ? { userId: 1, operation: oneOf(['chat', 'images', 'count_tokens']), runtimeLocation: 'LOCAL', clientIp: oneOf([null, '10.0.0.1']) } : null,
  };
  // Large bodies are written while the request runs.
  const before = new Set(files.keys());
  const dump = new DumpAccumulator({ id: keyId }, input.request, decode(input.body), clock, {
    repo, dumpStore: store, dumpBroker: broker,
    capturePayloads: input.capturePayloads,
    requestLog: input.requestLog === null ? null : { enabled: true, ...input.requestLog },
  });
  // Numbers that JSON.parse would change travel as text.
  const steps: Any[] = JSON.parse(JSON.stringify(many(pick(14), step))).map((it: unknown) => realize(it));
  const answers = [];
  for (const text of steps) {
    clock += pick(30);
    answers.push({ step: text, at: clock, answer: await run(dump, parseJSONWithRawNumbers(text)) });
  }
  clock += pick(2_000);
  const response = chance(8) ? null : {
    status: oneOf([200, 200, 400, 502]), headers: headers(), rawCaptured: chance(70), streamed: chance(50),
    bytes: bytes(), payloadBytes: pick(9000), streamError: chance(12) ? 'client left' : null,
  };
  published = [];
  if (response === null) {
    await dump.writeAborted();
    await dump.discard();
  } else await dump.writeCaptured({ ...response, bytes: decode(response.bytes) });
  const written = [...files.keys()].filter(key => !before.has(key));
  const [id] = (await rows('SELECT id FROM dump_records ORDER BY rowid DESC LIMIT 1'))[0] ?? [];
  const [logId] = (await rows('SELECT id FROM request_logs ORDER BY rowid DESC LIMIT 1'))[0] ?? [];
  const isNew = id !== undefined && !idOf.has(id);
  for (const known of [id, logId]) if (known !== undefined && !idOf.has(known)) idOf.set(known, `#${at}#`);
  requests.push({
    input, steps: answers, response, respondedAt: clock,
    published,
    files: written.map(key => [key, brief(Buffer.from(settledIds(gunzipSync(files.get(key)!).toString('latin1')), 'latin1'))]),
    wire: isNew ? await wire(keyId, id) : null,
  });
}

const dumped = async () => ({
  records: await rows('SELECT * FROM dump_records ORDER BY rowid'),
  logs: await rows('SELECT * FROM request_logs ORDER BY rowid'),
  spilled: await rows('SELECT file_key, owner_kind, owner_key, state, collect_after FROM spilled_files'),
  blobs: await rows('SELECT * FROM dump_record_blobs'),
});
const tables = await dumped();

const ids = (await rows('SELECT id FROM dump_records ORDER BY rowid')).map(([id]: Any) => id);
const queries = [];
for (let at = 0; at < 40; at++) {
  const options = {
    ...(chance(40) ? { before: chance(90) ? oneOf(ids) : 'unknown' } : {}),
    ...(chance(50) ? { q: oneOf(['MESSAGES', 'first', ' 429', 'gateway', 'boom', '', '%', 'zz-none', 'done.']) } : {}),
    failures: chance(30),
    limit: oneOf([1, 5, 100]),
  };
  const keyId = chance(90) ? 'kept' : 'off';
  queries.push({ keyId, options, result: await store.list(keyId, options) });
}

const sweeps = [];
for (const [keyId, now, limit] of [['kept', clock - 20_000, 3], ['kept', clock, 10_000], ['off', clock, 2], ['off', clock, 100], ['kept', clock, 5]] as const) {
  const oldest = await store.findOldestCreatedAt(keyId);
  sweeps.push({ keyId, now, limit, oldest, deleted: await store.deleteExpiredBatch(keyId, now, limit) });
}

const text = settled(JSON.stringify({ setup: SETUP, spillThreshold: SPILL_THRESHOLD_BYTES, now: clock, requests, tables, queries, sweeps, after: await dumped() }));
const file = process.argv[4] ?? join(repoRoot, 'crates/gateway/dump/tests/dump.generated.json');
writeFileSync(file, `${text}\n`);
console.log(`wrote ${requests.length} requests, ${ids.length} dumps to ${file} (${text.length} bytes)`);
