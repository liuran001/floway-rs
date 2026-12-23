// The data plane of the TypeScript server on a database of its own, with a
// scripted upstream: what a client gets, what upstreams are sent and what is
// written down of it.

import { mkdtempSync, rmSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { brotliDecompressSync, gunzipSync, inflateSync, zstdDecompressSync } from 'node:zlib';

import { chance, many, oneOf, pick, prose, realize, some, word } from '../translate/random.mts';
import { repoRoot, ts } from '../translate/setup.mts';
import { migrationsDir } from '../../floway.mjs';

type Any = any;
const { createNodeSqliteDatabase } = await ts('../platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await ts('../platforms/node/src/migrate.ts');
const { FsFileStore } = await ts('../platforms/node/src/fs-file-store.ts');
const { nodeHttpContentDecoders } = await ts('../platforms/node/src/http-content-decoders.ts');
const { nodeHttpContentEncoders } = await ts('../platforms/node/src/http-content-encoders.ts');
const { SqliteImageCacheStore } = await ts('../platforms/node/src/sqlite-image-cache-store.ts');
const { HttpTransportError, isReplayableBody, readReplayableBody } = await ts('http/src/index.ts');
const platform = await ts('platform/src/index.ts');
const { SqlRepo } = await ts('../gateway/repo/src/sql.ts');
const { initRepo } = await ts('../gateway/repo/src/index.ts');
const { DumpAccumulator, FileDumpStore, initDumpBroker, initDumpStore } = await ts('../gateway/dump/src/index.ts');
const { initBackgroundSchedulerResolver } = await ts('../gateway/runtime/src/background.ts');
const { initWebSocketUpgradeResolver } = await ts('../gateway/runtime/src/websocket.ts');
const { initGatewayRuntimeBindingsResolver } = await ts('../gateway/runtime/src/bindings.ts');
const { flushBackground, trackBackground } = await ts('../gateway/runtime/__tests__/test-utils/background-tracker.ts');
const { createMockUpstreamRegistration, installMockUpstreamRegistrations } = await ts('../upstreams/core/runtime/__tests__/mock-upstream.ts');
const { mountDataPlane } = await ts('../gateway/data-plane/src/routes.ts');
const { internalErrorResponse } = await ts('../gateway/runtime/src/index.ts');
const { Hono } = await import(pathToFileURL(createRequire(join(process.env.FLOWAY_TS_DIR!, 'gateway/data-plane/package.json')).resolve('hono')).href);

// Every id is another one. They are compared as ids only.
let drawn = 0;
const uuid = globalThis.crypto.randomUUID();
const subtle = globalThis.crypto.subtle;
Object.defineProperty(globalThis, 'crypto', {
  value: {
    subtle,
    getRandomValues: (bytes: Uint8Array) => {
      drawn += 1;
      bytes.forEach((_, index) => { bytes[index] = index < 4 ? (drawn >> (8 * index)) & 255 : (drawn * 31 + index * 17) & 255; });
      return bytes;
    },
    randomUUID: () => (++drawn).toString(16).padStart(8, '0') + uuid.slice(8),
  },
});

/** One request of an upstream, as it is sent. */
export interface Sent { url: string; method: string; headers: [string, string][]; body: string }
/**
 * `chunks` in base64. The connection fails after them, or instead of them. A
 * request to open a WebSocket has the method `UPGRADE`, and a message on it
 * `MESSAGE`; what answers one are `frames`, after which the connection may be
 * closed.
 */
export interface Answer { status?: number; headers?: [string, string][]; chunks?: string[]; fails?: string; frames?: string[]; closes?: { code: number; reason: string } }
export interface Model { id: string; kind: string; endpoints: Record<string, object>; [more: string]: unknown }
/** A response, as its client reads it. */
export interface Received { status: number; text: string; credentials: [string, string][] }
export interface Suite {
  /** The models that upstreams offer, of which each has some. */
  models: Model[];
  /** What differs between the upstreams that offer a model. */
  vary?: (model: Model) => Record<string, unknown>;
  /** The rules of an alias for one of its models. */
  rules?: () => unknown;
  /** What an operator changes before a request. */
  before?: () => string[];
  /** A request. The body is not yet `realize`d; a string or bytes are sent as they are. */
  request: () => { path: string; body?: unknown; method?: 'GET'; credentials?: [string, string][]; headers?: [string, string][] };
  received?: (response: Received) => void;
  answer: (sent: Sent, body: Any) => Answer;
  /** What is not as usual about an upstream. */
  upstream?: (id: string) => object;
  /** Aliases besides the usual one. */
  aliases?: () => { name: string; kind: string; [more: string]: unknown }[];
  /** The headers of an upstream that lets a WebSocket open. */
  upgraded?: () => [string, string][];
  /** Texts that are long are shown by their digests. */
  digests?: boolean;
  /** The vendor packages that serve the upstreams, instead of the mocks. */
  registrations?: unknown[];
  /** Requests are messages on WebSockets. */
  isSocket?: boolean;
}

const START = Date.UTC(2026, 0, 2, 3, 59, 0);
let clock = START;
globalThis.Date = class extends Date {
  constructor(...args: Any[]) {
    super(...(args.length === 0 ? [clock] : args) as [Any]);
  }
  static override now() { return clock; }
} as Any;

const USERS = [
  { id: 1, username: 'admin', isAdmin: true },
  { id: 2, username: 'user', isAdmin: false },
  { id: 3, username: 'nobody', isAdmin: false },
  { id: 4, username: 'disabled', isAdmin: false },
];
const KEYS = [
  { id: 'k-admin', userId: 1, key: 'sk-admin' },
  { id: 'k-user', userId: 2, key: 'sk-user' },
  { id: 'k-dump', userId: 2, key: 'sk-dump', dumpRetentionSeconds: 3600 },
  { id: 'k-one', userId: 2, key: 'sk-one', upstreamIds: ['u2'] },
  { id: 'k-off', userId: 2, key: 'sk-off', enabled: false },
  { id: 'k-nobody', userId: 3, key: 'sk-nobody' },
  { id: 'k-disabled', userId: 4, key: 'sk-disabled' },
];
export const RATES = { input_tokens: '0.0000025', input_cache_read_tokens: '0.00000025', output_tokens: '0.00001' };
export const PRICING = [
  { entries: [{ rates: RATES }] },
  { entries: [{ rates: RATES }, { selector: { serviceTier: 'priority' }, rates: { ...RATES, input_tokens: '0.000005' } }] },
];
const TABLES = [
  'users', 'api_keys', 'client_settings', 'access_records', 'upstreams', 'upstream_models', 'model_aliases', 'site_settings',
];
const RECORDED = ['search_usage', 'usage', 'usage_requests', 'performance_summary', 'performance_buckets', 'request_logs', 'dump_records', 'upstream_metrics'];
/** What requests add to and read again. */
const KEPT = { responses_items: 'id, api_key_id, payload_json, refreshed_at', responses_snapshots: '*' };

/** Names what it would have made, unless the image is `broken`. */
const imageProcessor = {
  compressToWebp: async (input: Uint8Array, target: { width: number; height: number } | null) => {
    if (Buffer.from(input).includes('broken')) throw new Error('Input buffer contains unsupported image format');
    return new TextEncoder().encode(`webp ${target === null ? 'orig' : `${target.width}x${target.height}`} ${createHash('sha256').update(input).digest('hex')}`);
  },
};

const literal = (value: unknown) => value === null ? 'NULL' : typeof value === 'string' ? `'${value.replaceAll("'", "''")}'` : String(value);
const base64 = (bytes: Uint8Array | string) => Buffer.from(bytes as Any).toString('base64');

const DECODERS: Record<string, (bytes: Buffer) => Buffer> = { br: brotliDecompressSync, deflate: inflateSync, gzip: gunzipSync, zstd: zstdDecompressSync };

/** The JSON `text` with the digests of its long strings in their place. */
const digested = (text: string) => text.replace(/"(?:[^"\\]|\\.){1000,}"/g, long => `"${createHash('sha256').update(long).digest('hex')}"`);

/** `text` in pieces that split anywhere, also within a character. */
export const chunked = (text: string): string[] => {
  const bytes = Buffer.from(text);
  const chunks: string[] = [];
  for (let at = 0; at < bytes.length;) {
    const size = 1 + pick(chance(50) ? 400 : 40);
    chunks.push(base64(bytes.subarray(at, at + size)));
    at += size;
  }
  return chunks;
};
export const sse = (events: readonly unknown[], done = true) =>
  `${events.map(event => typeof event === 'string' ? event : `${(event as Any).type === undefined ? '' : `event: ${(event as Any).type}\n`}data: ${realize(event)}\n\n`).join('')}${done ? 'data: [DONE]\n\n' : ''}`;

const NOISE: [string, string][] = [
  ['x-request-id', 'req-1'], ['request-id', 'req-2'], ['anthropic-request-id', ' '], ['server', 'up'], ['set-cookie', 'a=b'], ['x-ratelimit-remaining', '7'],
  ['cache-control', 'no-store'], ['connection', 'keep-alive, x-hop'], ['x-hop', '1'], ['date', 'Thu, 01 Jan 2026 00:00:00 GMT'], ['openai-model', 'other'],
];
const noise = () => NOISE.filter(() => chance(18));
export const answerJson = (body: unknown, status = 200, more: [string, string][] = []): Answer => ({
  status, headers: [['content-type', oneOf(['application/json', 'application/json; charset=utf-8'])], ...noise(), ...more],
  chunks: chunked(typeof body === 'string' ? body : realize(body)),
});
export const answerEvents = (text: string): Answer => ({
  headers: [['content-type', oneOf(['text/event-stream', 'text/event-stream; charset=utf-8'])], ...noise()],
  chunks: chunked(text), ...(chance(8) ? { fails: 'connection reset' } : {}),
});
const RETRY = ['5', '1.5', '120', 'Fri, 02 Jan 2026 05:00:00 GMT', 'Thu, 01 Jan 2026 00:00:00 GMT', 'soon', '-1', ''];
export const refusal = (errors: readonly unknown[]): Answer => oneOf<() => Answer>([
  () => answerJson(oneOf(errors), oneOf([400, 401, 403, 404, 422, 429, 429, 500, 502, 503, 529]), chance(50) ? [['retry-after', oneOf(RETRY)]] : []),
  () => answerJson(oneOf(errors), 429, [['retry-after', oneOf(RETRY)]]),
  () => ({ status: oneOf([400, 404, 500, 502]), headers: [['content-type', oneOf(['text/html', 'text/plain', 'application/json'])], ...noise()], chunks: chunked(oneOf(['<html>nope</html>', 'plain wörds', '', '{"broken":'])) }),
  () => ({ fails: oneOf(['fetch failed', 'connect ECONNREFUSED']) }),
])();
export const OPENAI_ERRORS = [
  { error: { message: 'bad', type: 'invalid_request_error', param: null, code: 'c' } }, { error: { message: 'slow down', type: 'rate_limit_error' } },
  { error: { message: 'é', type: 'server_error', code: null, inner: [1, { a: null }] } }, { error: 'flat' }, { detail: 'nope' }, [], 'null',
];

const upstream = (id: string, sortOrder: number, kind: string) => ({
  id, kind, name: `Up ${id}`, enabled: true, usageRefreshIntervalMinutes: 0, sortOrder,
  createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z', state: null, optionOverrides: {}, disabledPublicModelIds: [],
  config: { baseUrl: `https://${id}.example/v1`, ...(chance(80) ? { apiKey: `key-${id}` } : {}), ...(id === 'u3' ? { openaiResponsesRetentionSeconds: 315_360_000 } : {}) },
  proxyFallbackList: [{ id: 'direct_fetch' }], modelPrefix: null, hue: sortOrder,
});

export const createHarness = async (suite: Suite) => {
  const directory = mkdtempSync(join(tmpdir(), 'floway-golden-'));
  const files = new FsFileStore(directory);
  const db = createNodeSqliteDatabase(':memory:') as Any;
  await applyMigrations(db, migrationsDir);
  const dumps = new FileDumpStore(db, files);
  const repo = new SqlRepo(db, files);
  const broker = { publish: async () => {}, subscribe: () => new ReadableStream() };

  // --- What everything takes ------------------------------------------------
  platform.initRuntimeKind('node');
  platform.initEnv(() => undefined);
  platform.initExternalResourceFetcher(async () => new Response(null, { status: 404 }));
  platform.initHttpContentEncoders(nodeHttpContentEncoders);
  platform.initFileStore(files);
  const images = new SqliteImageCacheStore(db, platform.IMAGE_CACHE_POLICY);
  platform.initImageCacheStore(images);
  initRepo(repo);
  initDumpStore(dumps);
  initDumpBroker(broker);
  const bindings = {
    repo, fileStore: files, imageProcessor, dumpStore: dumps, dumpBroker: broker,
    // Nothing else is there outside, as the default fetcher above has it.
    externalResourceFetcher: async (url: URL) => url.hostname === 'img.example' ? answerFetch(url, { method: 'GET' }) : new Response(null, { status: 404 }),
  };
  initGatewayRuntimeBindingsResolver(() => bindings);
  // A connection registers itself, and does not end before its client leaves.
  initBackgroundSchedulerResolver(() => suite.isSocket ? () => {} : trackBackground);
  // `copilot` does nothing that a client asks for.
  installMockUpstreamRegistrations(suite.registrations ?? [
    createMockUpstreamRegistration({ kind: 'custom' }), createMockUpstreamRegistration({ kind: 'copilot', pipelines: {} }), createMockUpstreamRegistration({ kind: 'chatgpt', pipelines: {} }),
  ]);
  const app = new Hono().onError((error: Any, c: Any) => internalErrorResponse(error, c));
  mountDataPlane(app);
  app.all('*', (c: Any) => c.notFound());

  // --- The database ---------------------------------------------------------
  for (const user of USERS) await repo.users.save({ passwordHash: null, createdAt: '2026-01-01T00:00:00.000Z', deletedAt: null, ...user });
  await db.exec('UPDATE users SET enabled = 0 WHERE id = 4');
  for (const [at, key] of KEYS.entries()) {
    await repo.apiKeys.save({
      name: key.id, serverSecret: `a${at}`.repeat(32), createdAt: '2026-01-01T00:00:00.000Z', upstreamIds: null, enabled: true, deletedAt: null, dumpRetentionSeconds: null, ...key,
    });
  }
  await repo.accessRecords.save({ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstreams' }, sortOrder: 0, values: { 'Model.Use': true } });
  const vary: NonNullable<Suite['vary']> = suite.vary ?? (() => ({ options: some({ usageCachedTokensAccounting: [40, () => oneOf(['exclusive', 'auto'])] }) }));
  for (const [at, [id, kind]] of [['u1', 'custom'], ['u2', 'custom'], ['u3', 'custom'], ['u4', 'copilot']].entries()) {
    const models = suite.models.filter(() => chance(kind === 'copilot' ? 30 : 75)).map(model => ({
      limits: {}, opaqueBlobCompatibilityScope: { bindToUpstream: true }, ...some({ pricing: [70, () => oneOf(PRICING)] }),
      ...model, upstreamModelId: chance(60) ? model.id : `${model.id}@${id}`, ...vary(model),
    }));
    await repo.upstreams.insert({
      upstream: { ...upstream(id!, at, kind!), ...suite.upstream?.(id!) },
      modelsWrite: { models: models.map(model => ({ source: 'auto', model })), cacheAction: { kind: 'set-fresh', revision: 44, fetchedAt: 1 } },
    });
  }
  const targets = suite.models.map(model => ({ target_model_id: model.id, rules: suite.rules?.() ?? {} }));
  await repo.modelAliases.insert({
    id: 'a1', name: 'alias', kind: suite.models[0]!.kind, selection: 'first-available', displayName: null, visibleInModelsList: true,
    targets, announcedMetadata: null, sortOrder: 0, createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z',
  });
  for (const [at, alias] of (suite.aliases?.() ?? []).entries()) {
    await repo.modelAliases.insert({
      id: `b${at}`, selection: 'first-available', displayName: null, visibleInModelsList: true, announcedMetadata: null, sortOrder: at,
      createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z', ...alias,
    });
  }
  const rows = async (table: string): Promise<Any[]> => (await db.prepare(`SELECT * FROM ${table} ORDER BY rowid`).all()).results;
  const setup: string[] = [...TABLES].reverse().map(table => `DELETE FROM ${table}`);
  for (const table of TABLES) {
    for (const row of await rows(table)) {
      setup.push(`INSERT INTO ${table} (${Object.keys(row).map(name => `"${name}"`).join(', ')}) VALUES (${Object.values(row).map(literal).join(', ')})`);
    }
  }
  // Only what requests add is compared.
  for (const table of RECORDED) await db.exec(`DELETE FROM ${table}`);
  const seen: Record<string, number> = {};
  let states: Any[] = [];

  // --- The upstream ---------------------------------------------------------
  let exchanges: { sent: Sent; answer: Answer }[] = [];
  /** An answer over HTTP as the messages of a WebSocket. */
  const framed = ({ status = 200, chunks, fails }: Answer): Answer => {
    const text = Buffer.concat((chunks ?? []).map(chunk => Buffer.from(chunk, 'base64'))).toString();
    const frames = status === 200 ? text.split('\n').filter(line => line.startsWith('data: ')).map(line => line.slice(6)).filter(line => line !== '[DONE]') : [];
    if (status !== 200) {
      let error: Any = text;
      try { error = JSON.parse(text); } catch { /* It is told as it is. */ }
      frames.push(JSON.stringify({ type: 'error', status, ...typeof error?.error === 'object' ? error : { error: { message: text } } }));
    }
    const { type } = (() => { try { return JSON.parse(frames.at(-1) ?? '{}') ?? {}; } catch { return {}; } })();
    const isOver = type === 'error' || /^response\.(completed|incomplete|failed)$/.test(type);
    if (fails === undefined && isOver) return { frames };
    // Without its end nobody would know that no more is to come.
    return { frames, closes: fails === undefined ? { code: 1000, reason: '' } : { code: 1012, reason: 'restart' } };
  };
  /** An upstream's end of a WebSocket, as Workers have it. */
  const upgradeFetch = async (input: Any, init: Any = {}): Promise<Any> => {
    const url = String(input);
    const refused = oneOf(['{"error":{"message":"rejected"}}', 'no', '']);
    const answer: Answer = chance(88) ? { status: 101, headers: suite.upgraded?.() ?? [] }
      : chance(30) ? { fails: 'fetch failed' }
      : { status: oneOf([400, 401, 426, 429, 503]), headers: [['content-length', String(refused.length)], ['content-type', 'application/json']], chunks: [base64(refused)] };
    exchanges.push({ sent: { url, method: 'UPGRADE', headers: [...new Headers(init.headers)].filter(([name]) => !['upgrade', 'connection'].includes(name)) as [string, string][], body: '' }, answer });
    const { status, headers, chunks = [], fails } = answer;
    if (fails !== undefined) throw new TypeError(fails);
    if (status !== 101) return new Response(Buffer.from(chunks[0]!, 'base64'), { status, headers });
    const heard: Record<string, (event: Any) => void> = {};
    const socket = {
      readyState: 1,
      accept: () => {},
      addEventListener: (name: string, listener: (event: Any) => void) => { heard[name] = listener; },
      removeEventListener: () => {},
      close: () => { socket.readyState = 3; },
      send: (text: string) => {
        const body = JSON.parse(text);
        const sent = { url, method: 'MESSAGE', headers: [], body: text } as Sent;
        const answer = framed(suite.answer({ ...sent, method: 'POST' }, body));
        exchanges.push({ sent, answer });
        for (const frame of answer.frames!) heard.message!({ data: frame });
        if (answer.closes !== undefined) {
          socket.readyState = 3;
          heard.close!({ ...answer.closes, wasClean: true });
        }
      },
    };
    return { status: 101, statusText: 'Switching Protocols', headers: new Headers(headers), webSocket: socket, body: null };
  };
  const answerFetch = async (input: Any, init: Any = {}) => {
    const bytes = isReplayableBody(init.body) ? await readReplayableBody(init.body) : new Uint8Array(await new Response(init.body).arrayBuffer());
    const sent: Sent = { url: String(input), method: init.method ?? 'GET', headers: [...new Headers(init.headers)] as [string, string][], body: new TextDecoder().decode(bytes) };
    let body: unknown;
    try { body = JSON.parse(sent.body); } catch { body = undefined; }
    const answer = suite.answer(sent, body);
    exchanges.push({ sent, answer });
    const { status = 200, headers = [], chunks, fails } = answer;
    if (chunks === undefined && fails !== undefined) throw new TypeError(fails);
    const queue = (chunks ?? []).map(chunk => new Uint8Array(Buffer.from(chunk, 'base64')));
    const stream = new ReadableStream<Uint8Array>({
      pull(controller) {
        const next = queue.shift();
        if (next !== undefined) controller.enqueue(next);
        else if (fails !== undefined) controller.error(new HttpTransportError(new TypeError(fails)));
        else controller.close();
      },
    });
    return new Response(status === 204 || status === 304 ? null : stream, { status, headers });
  };
  platform.initFetch(answerFetch, { decoders: nodeHttpContentDecoders, webSocketFetch: upgradeFetch });
  // Of web search, which has no proxies.
  globalThis.fetch = answerFetch as typeof fetch;

  // --- Requests -------------------------------------------------------------
  const credentials = (): [string, string][] => {
    if (chance(4)) return [];
    const key = chance(88) ? oneOf(['sk-admin', 'sk-user', 'sk-user', 'sk-dump', 'sk-dump', 'sk-one']) : oneOf(['sk-off', 'sk-nobody', 'sk-disabled', 'gone', '']);
    return [oneOf<[string, string]>([['authorization', `Bearer ${key}`], ['x-api-key', key], ['x-goog-api-key', key]])];
  };
  const CLIENT: [string, string][] = [
    ['user-agent', 'client/1'], ['x-forwarded-for', '10.0.0.1, 10.0.0.2'], ['cf-connecting-ip', '::ffff:192.0.2.1'], ['x-real-ip', ' '], ['x-thing', 'plain'],
    ['cookie', 'a=b'], ['accept', '*/*'], ['x-floway-session', ''],
  ];
  /** The connections that are open, by the credentials of their clients. */
  const sockets = new Map<string, { id: number; events: Any; frames: string[]; socket: Any }>();
  let opened = 0;
  let upgrade: { events: Any; headers: [string, string][] } | null = null;
  initWebSocketUpgradeResolver((_: Any, events: Any, headers: Any = []) => {
    upgrade = { events, headers: [...headers] };
    return new Response(null);
  });
  const isLast = (frame: string) => {
    const { type, status } = JSON.parse(frame);
    return /^response\.(completed|incomplete|failed)$/.test(type) || type === 'error' && status !== undefined;
  };
  if (suite.isSocket) {
    const { writeCaptured } = DumpAccumulator.prototype;
    DumpAccumulator.prototype.writeCaptured = function (this: Any, ...args: Any[]) {
      const written = writeCaptured.apply(this, args);
      trackBackground(written);
      return written;
    };
  }
  /** What was written down once nothing more is. */
  const settled = async () => {
    const changes = async () => (await db.prepare('SELECT total_changes() AS n').all()).results[0].n;
    for (let known = -1, quiet = 0; quiet < 20;) {
      await new Promise(resolve => setTimeout(resolve, 1));
      await flushBackground();
      const now = await changes();
      quiet = now === known ? quiet + 1 : 0;
      known = now;
    }
  };
  /** Sends a message, on a connection that is opened for it if need be. */
  const say = async (path: string, headers: [string, string][], own: [string, string][], body: Any) => {
    const client = JSON.stringify(own);
    const open = sockets.get(client);
    const isBinary = chance(10);
    if (open === undefined || chance(12)) {
      open?.events.onClose({}, open.socket);
      sockets.delete(client);
      upgrade = null;
      headers.push(['host', 'floway.example'], ['connection', 'upgrade'], ['sec-websocket-version', '13'], ['sec-websocket-key', 'dGhlIHNhbXBsZSBub25jZQ==']);
      if (chance(97)) headers.push(['upgrade', oneOf(['websocket', 'WebSocket'])]);
      const response: Response = await app.request(path, { method: 'GET', headers });
      opened += 1;
      const request = { path, method: 'GET', headers, body: base64(body), connection: opened, isBinary };
      if (upgrade === null) return { request, status: response.status, headers: [...response.headers], text: await response.text() };
      const { events, headers: answered }: Any = upgrade;
      const frames: string[] = [];
      const socket = { readyState: 1, send: (text: string) => { frames.push(text); }, close: () => { throw new Error('the server closed the connection'); } };
      events.onOpen({}, socket);
      sockets.set(client, { id: opened, events, frames, socket });
      return { request, status: 101, headers: answered, text: await heard(client, body, isBinary) };
    }
    return { request: { path, method: 'WS', headers: [], body: base64(body), connection: open.id, isBinary }, status: 101, headers: [], text: await heard(client, body, isBinary) };
  };
  const heard = async (client: string, body: Any, isBinary: boolean) => {
    const { events, frames, socket } = sockets.get(client)!;
    events.onMessage({ data: isBinary ? new Uint8Array(Buffer.from(body)) : Buffer.from(body).toString() }, socket);
    for (let since = performance.now(), known = 0; frames.length === 0 || !isLast(frames.at(-1)!);) {
      if (frames.length !== known) [since, known] = [performance.now(), frames.length];
      const waited = performance.now() - since;
      // After an error there may be more, or nothing.
      if (waited > 100 && frames.some(frame => JSON.parse(frame).type === 'error')) break;
      if (waited > 10_000) throw new Error(`no end of the answer to ${body}: ${frames.join('\n')} after ${JSON.stringify(exchanges)}`);
      await new Promise(resolve => setTimeout(resolve, 1));
    }
    return frames.splice(0).map(frame => `data: ${frame}\n\n`).join('');
  };
  const writtenDown = async () => {
    const [record] = await rows('dump_records');
    const wire = record === undefined ? null : await new Response(await dumps.openWireStream(record.key_id, record.id)).text();
    const recorded: Record<string, Any[]> = {};
    for (const table of RECORDED) {
      recorded[table] = await rows(table);
      await db.exec(`DELETE FROM ${table}`);
    }
    for (const [table, columns] of Object.entries(KEPT)) {
      const added = (await db.prepare(`SELECT rowid AS at, ${columns} FROM ${table} WHERE rowid > ? ORDER BY rowid`).bind(seen[table] ?? 0).all()).results;
      recorded[table] = added.map(({ at, ...row }: Any) => { seen[table] = at; return row; });
    }
    // What vendors keep of their upstreams, if it changed.
    const now = (await db.prepare('SELECT id, state_json FROM upstreams WHERE state_json IS NOT NULL ORDER BY id').all()).results;
    if (JSON.stringify(now) !== JSON.stringify(states)) recorded.upstream_states = states = now;
    return { recorded: Object.fromEntries(Object.entries(recorded).filter(([, found]) => found.length > 0)), wire };
  };
  const run = async () => {
    // How long an upstream's WebSockets are let be is not told by this clock everywhere.
    clock += oneOf(suite.isSocket && suite.registrations !== undefined ? [0, 1, 900] : [0, 1, 900, 61_000, 3_600_000]);
    const before = chance(12) ? [`INSERT OR REPLACE INTO site_settings (id, updated_at, request_log_enabled, request_log_record_ip) VALUES (1, 'x', ${pick(2)}, ${pick(2)})`] : [];
    before.push(...suite.before?.() ?? []);
    for (const sql of before) await db.exec(sql);
    const { path, body, method = 'POST', credentials: known, headers: more = [] } = suite.request();
    const text = typeof body === 'string' || body instanceof Uint8Array ? body : body === undefined ? '' : realize(body);
    const own = known ?? credentials();
    const headers = [
      ...own, ...(chance(92) ? [['content-type', chance(90) ? 'application/json' : 'text/plain']] : []).filter(() => !more.some(([name]) => name === 'content-type')), ...CLIENT.filter(([name]) => chance(15) && !more.some(([other]) => other === name)), ...more,
      ...(chance(1) ? [['x-floway-session', 's']] : []), ...(chance(1) ? [['x-floway-admin-key', 's']] : []),
    ] as [string, string][];
    exchanges = [];
    if (suite.isSocket) {
      const { request, text: answer, ...response } = await say(path, headers, own, text);
      if (response.status === 101) suite.received?.({ status: 200, text: answer, credentials: own });
      await settled();
      return { at: clock, before, request, exchanges, response: { ...response, body: base64(answer), failed: null }, ...await writtenDown() };
    }
    const request = { path, method, headers, body: base64(text) };
    const host = headers.find(([name]) => name === 'host')?.[1] ?? 'localhost';
    const response: Response = await app.request(`http://${host}${path}`, { method, headers, ...method === 'GET' ? {} : { body: Buffer.from(text as string) } });
    const received: Buffer[] = [];
    let failed: string | null = null;
    try {
      for await (const chunk of (response.body ?? []) as Any) received.push(Buffer.from(chunk));
    } catch (error: Any) {
      failed = error.message;
    }
    if (failed === null) suite.received?.({ status: response.status, text: Buffer.concat(received).toString(), credentials: own });
    await flushBackground();
    await new Promise(resolve => setTimeout(resolve, 0));
    await flushBackground();
    // Every encoder writes bytes of its own.
    const coding = response.headers.get('content-encoding');
    const answered = coding === null ? Buffer.concat(received) : DECODERS[coding](Buffer.concat(received));
    return {
      at: clock, before, request, exchanges,
      // How long it is the host adds elsewhere.
      response: { status: response.status, headers: [...response.headers].filter(([name]) => name !== 'content-length'), body: base64(suite.digests ? digested(answered.toString()) : answered), failed },
      ...await writtenDown(),
    };
  };
  return { setup, run, close: () => rmSync(directory, { recursive: true, force: true }) };
};

export { chance, many, oneOf, pick, prose, some, word };
