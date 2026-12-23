// The whole TypeScript server on a database of its own, with a scripted
// outside: what the dashboard gets, what others are sent and which rows change.

import { createHash, pbkdf2Sync } from 'node:crypto';
import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join, relative } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, oneOf, pick, realize } from '../translate/random.mts';
import { repoRoot, ts } from '../translate/setup.mts';
import { migrationsDir } from '../../floway.mjs';

type Any = any;
export const required = createRequire(join(process.env.FLOWAY_TS_DIR!, 'gateway/control-plane/package.json'));
// The build that draws from the global `crypto`, as the Workers target has it.
const nanoid = pathToFileURL(join(dirname(required.resolve('nanoid')), 'index.browser.js')).href;
registerHooks({ resolve: (name, context, next) => name === 'nanoid' ? { url: nanoid, shortCircuit: true } : next(name, context) });

const { createNodeSqliteDatabase } = await ts('../platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await ts('../platforms/node/src/migrate.ts');
const { EventTargetChannelBroker } = await ts('../platforms/node/src/event-target-channel-broker.ts');
const { FsFileStore } = await ts('../platforms/node/src/fs-file-store.ts');
const { nodeHttpContentDecoders } = await ts('../platforms/node/src/http-content-decoders.ts');
const { nodeHttpContentEncoders } = await ts('../platforms/node/src/http-content-encoders.ts');
const { SqliteImageCacheStore } = await ts('../platforms/node/src/sqlite-image-cache-store.ts');
const { timingSafeEqual } = await ts('../platforms/node/src/timing-safe-equal.ts');
const { HttpTransportError } = await ts('http/src/index.ts');
const platform = await ts('platform/src/index.ts');
const { SqlRepo } = await ts('../gateway/repo/src/sql.ts');
const { initRepo } = await ts('../gateway/repo/src/index.ts');
const { dumpCodec, FileDumpStore, initDumpBroker, initDumpStore } = await ts('../gateway/dump/src/index.ts');
const { initBackgroundSchedulerResolver } = await ts('../gateway/runtime/src/background.ts');
const { initGatewayRuntimeBindingsResolver } = await ts('../gateway/runtime/src/bindings.ts');
const { flushBackground, trackBackground } = await ts('../gateway/runtime/__tests__/test-utils/background-tracker.ts');
const { createApp } = await ts('../gateway/app/src/app.ts');
const { dummyPasswordHash } = await ts('../gateway/control-plane/src/shared/passwords.ts');
// Draws a salt the first time.
await dummyPasswordHash();

/** A request to the outside, as it is sent. */
export interface Sent { url: string; method: string; headers: [string, string][]; body: string }
/** The connection fails with `fails` after `body`, or instead of it. */
export interface Answer { status?: number; headers?: [string, string][]; body?: string; fails?: string }
/** A request of the dashboard. */
export interface Ask {
  path: string;
  method?: string;
  body?: unknown;
  headers?: [string, string][];
  as?: [string, string][];
  /** What is recorded for API keys while the response is open, which ends it. */
  published?: Record<string, unknown[]>;
}
/** What a suite may know of the server that it asks. */
export interface World {
  now: number;
  rows: (sql: string) => Promise<Any[]>;
  /** One of the values of a column, or something else now and then. */
  one: (sql: string, other?: unknown[]) => Promise<Any>;
}
export interface Suite {
  /** The variables of the environment besides `ADMIN_KEY`. */
  env?: () => Record<string, string>;
  request: (world: World) => Promise<Ask>;
  answer?: (sent: Sent) => Answer;
  /** What a client learns from a response. */
  received?: (ask: Ask, status: number, body: Any) => void;
  /** Rows besides the usual ones. */
  prepare?: (repo: Any, db: Any, dumps: Any) => Promise<void>;
  /** What is forgotten when the database is set up again. */
  reset?: () => void;
}

// --- The clock and randomness, which the Rust server gets the same ones of ----
const START = Date.UTC(2026, 0, 2, 3, 59, 0);
let clock = START;
globalThis.Date = class extends Date {
  constructor(...args: Any[]) {
    super(...(args.length === 0 ? [clock] : args) as [Any]);
  }
  static override now() { return clock; }
} as Any;
let drawn = 0;
const fill = (bytes: Uint8Array) => {
  drawn += 1;
  const mixed = Math.imul(drawn, 0x9e37_79b1);
  bytes.forEach((_, index) => { bytes[index] = ((mixed >>> ((index & 3) * 8)) + index * 17) & 255; });
  return bytes;
};
const { subtle } = globalThis.crypto;
Object.defineProperty(globalThis, 'crypto', {
  value: {
    subtle,
    getRandomValues: fill,
    randomUUID: () => {
      const bytes = fill(new Uint8Array(16));
      bytes[6] = bytes[6]! & 0x0f | 0x40;
      bytes[8] = bytes[8]! & 0x3f | 0x80;
      return Buffer.from(bytes).toString('hex').replace(/^(.{8})(.{4})(.{4})(.{4})/, '$1-$2-$3-$4-');
    },
  },
});

// --- The database ---------------------------------------------------------------
const CREATED = '2026-01-01T00:00:00.000Z';
const pbkdf2 = (password: string) => {
  const salt = createHash('sha256').update(password).digest().subarray(0, 16);
  return `pbkdf2-sha256$1000$${salt.toString('base64')}$${pbkdf2Sync(password, salt, 1000, 32, 'sha256').toString('base64')}`;
};
const { hashSync } = await import(pathToFileURL(required.resolve('bcryptjs')).href).then(module => module.default ?? module);
const { argon2id } = await import(pathToFileURL(required.resolve('@noble/hashes/argon2.js')).href);
const argon2 = (password: string) => {
  const salt = Buffer.from('0123456789abcdef');
  const plain = (bytes: Uint8Array) => Buffer.from(bytes).toString('base64').replace(/=+$/, '');
  return `$argon2id$v=19$m=64,t=1,p=1$${plain(salt)}$${plain(argon2id(password, salt, { t: 1, m: 64, p: 1 }))}`;
};
export const PASSWORDS: Record<string, string> = { admin: 'admin-pw', user: 'user-pw', nobody: 'nobody-pw', disabled: 'disabled-pw', careful: 'careful-pw', gone: 'gone-pw' };
const USERS = [
  { id: 1, username: 'admin', isAdmin: true, passwordHash: pbkdf2(PASSWORDS.admin!) },
  { id: 2, username: 'user', passwordHash: hashSync(PASSWORDS.user, 4) },
  { id: 3, username: 'Nobody', passwordHash: argon2(PASSWORDS.nobody!) },
  { id: 4, username: 'disabled', enabled: false, passwordHash: pbkdf2(PASSWORDS.disabled!) },
  { id: 5, username: 'careful', passwordHash: pbkdf2(PASSWORDS.careful!) },
  { id: 6, username: 'gone', passwordHash: pbkdf2(PASSWORDS.gone!), deletedAt: '2026-01-01T12:00:00.000Z' },
  { id: 7, username: 'octo', passwordHash: null },
  { id: 8, username: 'second', isAdmin: true, passwordHash: null },
];
const KEYS = [
  { id: 'k-admin', userId: 1, key: 'sk-admin' },
  { id: 'k-user', userId: 2, key: 'sk-user', lastUsedAt: '2026-01-01T10:00:00.000Z' },
  { id: 'k-dump', userId: 2, key: 'sk-dump', dumpRetentionSeconds: 3600, name: 'Größe' },
  { id: 'k-one', userId: 2, key: 'sk-one', upstreamIds: ['up-2', 'up-gone'], name: 'one' },
  { id: 'k-off', userId: 2, key: 'sk-off', enabled: false },
  { id: 'k-nobody', userId: 3, key: 'sk-nobody', upstreamIds: [] },
  { id: 'k-disabled', userId: 4, key: 'sk-disabled' },
  { id: 'k-deleted', userId: 2, key: 'sk-deleted', deletedAt: '2026-01-01T12:00:00.000Z' },
];
export const TOTP_SECRET = 'JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP';
const upstream = (id: string, sortOrder: number, more: object = {}) => ({
  id, kind: 'custom', name: `Up ${id}`, enabled: true, usageRefreshIntervalMinutes: 0, sortOrder, createdAt: CREATED, updatedAt: CREATED,
  state: null, optionOverrides: {}, disabledPublicModelIds: [], config: { baseUrl: `https://${id}.example`, apiKey: `key-${id}`, authStyle: 'bearer', endpoints: ['openaiChatCompletions'], modelsFetch: { enabled: true, endpoint: null }, manualModels: [] },
  proxyFallbackList: [{ id: 'direct_fetch' }], modelPrefix: null, hue: sortOrder * 40, ...more,
});
export const model = (id: string, more: object = {}) => ({ id, upstreamModelId: id, kind: 'generation', endpoints: { openaiChatCompletions: {} }, limits: {}, opaqueBlobCompatibilityScope: { bindToUpstream: true }, ...more });

const seeded = async (repo: Any, db: Any) => {
  await db.exec('DELETE FROM users');
  for (const user of USERS) await repo.users.save({ isAdmin: false, createdAt: CREATED, deletedAt: null, ...user });
  for (const [at, key] of KEYS.entries()) {
    await repo.apiKeys.save({ name: key.id, serverSecret: `a${at}`.repeat(32), createdAt: CREATED, upstreamIds: null, enabled: true, deletedAt: null, dumpRetentionSeconds: null, ...key });
  }
  for (const { id, username } of USERS) await db.exec(`INSERT INTO sessions (id, user_id, created_at, last_seen_at) VALUES ('s-${username.toLowerCase()}', ${id}, '${CREATED}', '2026-01-02T00:00:00.000Z')`);
  await repo.groups.restore([
    { id: 1, name: 'Team', hue: 10, createdAt: CREATED, deletedAt: null, memberIds: [2, 3] },
    { id: 2, name: 'Empty', hue: 200, createdAt: CREATED, deletedAt: null, memberIds: [] },
    { id: 3, name: 'Old', hue: 5, createdAt: CREATED, deletedAt: CREATED, memberIds: [] },
    { id: 4, name: '北京', hue: 5, createdAt: CREATED, deletedAt: null, memberIds: [2, 5] },
  ]);
  await repo.userPreferences.save(2, { quotaDisplay: 'used', language: 'en', uiTextEditor: true, mergeModelVariants: false, foldSmallSeries: true });
  const rules: Any[] = [
    [{ kind: 'user', id: 2 }, { kind: 'upstreams' }, { 'Model.Use': true, 'Upstream.View': true }],
    [{ kind: 'user', id: 2 }, { kind: 'upstream', upstreamId: 'up-2' }, { 'Upstream.Edit': 'full' }],
    [{ kind: 'user', id: 2 }, { kind: 'user', userId: 3 }, { 'User.ViewStats': true, 'Permission.View': true }],
    [{ kind: 'group', id: 1 }, { kind: 'upstreamModel', upstreamId: 'up-1', model: { kind: 'exact', value: 'gpt-5' } }, { 'Model.Use': false }],
    [{ kind: 'group', id: 1 }, { kind: 'upstreamModel', upstreamId: 'up-1', model: { kind: 'regex', value: '^gpt' } }, { 'Model.Use': true }],
    [{ kind: 'group', id: 1 }, { kind: 'upstream', upstreamId: 'up-1' }, { 'Upstream.Edit': 'models' }],
    [{ kind: 'group', id: 4 }, { kind: 'groups' }, { 'Permission.View': true }],
    [{ kind: 'user', id: 5 }, { kind: 'users' }, { 'User.ViewStats': true }],
    [{ kind: 'user', id: 3 }, { kind: 'self' }, { 'Permission.View': true }],
  ];
  const orders: Record<string, number> = {};
  for (const [principal, scope, values] of rules) {
    const boundary = JSON.stringify([principal, scope.kind === 'upstreamModel' ? scope.upstreamId : scope.kind]);
    await repo.accessRecords.save({ principal, scope, sortOrder: orders[boundary] = (orders[boundary] ?? -1) + 1, values });
  }
  await repo.userTotp.save({ userId: 5, secret: TOTP_SECRET, confirmedAt: CREATED, lastUsedStep: 0, createdAt: CREATED });
  await repo.oauthIdentities.link({ userId: 7, provider: 'github', providerUserId: '77', createdAt: CREATED });
  await repo.oauthIdentities.link({ userId: 4, provider: 'github', providerUserId: '44', createdAt: CREATED });
  await repo.oauthIdentities.link({ userId: 6, provider: 'linuxdo', providerUserId: '66', createdAt: CREATED });
  await repo.oauthIdentities.link({ userId: 5, provider: 'linuxdo', providerUserId: '55', createdAt: CREATED });
  await repo.proxies.insert({ id: 'p-1', name: 'Proxy', url: 'socks5://a:b@proxy.example:1080', dialTimeoutSeconds: null });
  await repo.proxies.insert({ id: 'p-2', name: 'Unused', url: 'http://proxy2.example:8080', dialTimeoutSeconds: 5 });
  const models = (...ids: string[]) => ({ models: ids.map(id => ({ source: 'auto', model: model(id) })), cacheAction: { kind: 'set-fresh', revision: 44, fetchedAt: 1 } });
  await repo.upstreams.insert({ upstream: upstream('up-1', 0), modelsWrite: models('gpt-5', 'gpt-5-mini') });
  await repo.upstreams.insert({ upstream: upstream('up-2', 1, { proxyFallbackList: [{ id: 'p-1', colos: ['HKG'] }, { id: 'direct_fetch' }], disabledPublicModelIds: ['gpt-5-mini'] }), modelsWrite: models('gpt-5', 'gpt-5-mini', 'o4') });
  await repo.upstreams.insert({ upstream: upstream('up-3', 2, { enabled: false }), modelsWrite: models() });
  for (const [at, [name, target]] of [['fast', 'gpt-5-mini'], ['smart', 'gpt-5']].entries()) {
    await repo.modelAliases.insert({
      id: `alias-${at}`, name, kind: 'generation', selection: 'first-available', displayName: at === 0 ? null : 'Smart', visibleInModelsList: at === 0,
      targets: [{ target_model_id: target, rules: { reasoning: { effort: 'low' } } }], announcedMetadata: null, sortOrder: at, createdAt: CREATED, updatedAt: CREATED,
    });
  }
  await repo.clientSettings.save('global', 'global', { randomizeUpstreams: true });
  await repo.clientSettings.save('key', 'k-dump', { streamItemSerialization: 'always' });
};

const literal = (value: unknown) => value === null ? 'NULL'
  : typeof value === 'string' ? `'${value.replaceAll("'", "''")}'`
  : value instanceof Uint8Array ? `x'${Buffer.from(value).toString('hex')}'`
  : String(value);
const base64 = (bytes: Uint8Array | string) => Buffer.from(bytes as Any).toString('base64');
/** Some times are told by the clock of SQLite, which is that of the computer. */
const isNow = (value: unknown) => typeof value === 'string' && /^\d{4}-\d\d-\d\d[T ][\d:.]+Z?$/.test(value) && value > '2026-06';
/** A row as text, which is the same one if it is. Versions are drawn at random, in any order. */
const line = (row: object) => JSON.stringify(Object.entries(row).map(([name, value]) => name === 'version' ? name : value instanceof Uint8Array ? { hex: Buffer.from(value).toString('hex') } : isNow(value) ? 'now' : value));

/** Requests until the database is set up again. */
const EPISODE = 40;

export const createHarness = async (suite: Suite) => {
  const directory = mkdtempSync(join(tmpdir(), 'floway-golden-'));
  const files = new FsFileStore(directory);
  const db = createNodeSqliteDatabase(':memory:') as Any;
  await applyMigrations(db, migrationsDir);
  const dumps = new FileDumpStore(db, files);
  const repo = new SqlRepo(db, files);
  const broker = new EventTargetChannelBroker(dumpCodec);
  let env: Record<string, string> = {};
  let exchanges: { sent: Sent; answer: Answer }[] = [];
  const answerFetch = async (input: Any, init?: Any) => {
    const request = new Request(input, init);
    const sent = { url: request.url, method: request.method, headers: [...request.headers] as [string, string][], body: await request.text() };
    const answer = suite.answer?.(sent) ?? { status: 404, body: '' };
    exchanges.push({ sent, answer });
    if (answer.fails !== undefined) throw new HttpTransportError(new TypeError(answer.fails));
    // Of text a response states the type by itself.
    return new Response(answer.body === undefined ? null : Buffer.from(answer.body), { status: answer.status ?? 200, headers: answer.headers ?? [] });
  };
  /** What stands for the start of TLS. */
  const TLS = '\0';
  /** Upstreams and HTTP proxies, over connections that carry plain text: TLS adds nothing here. */
  const connect = async (host: string, port: number) => {
    const through = `${host}:${port}`;
    const refused = suite.answer?.({ url: through, method: 'CONNECT', headers: [], body: '' });
    if (refused === undefined || refused.fails !== undefined) {
      exchanges.push({ sent: { url: through, method: 'CONNECT', headers: [], body: '' }, answer: { fails: 'refused' } });
      throw new Error('refused');
    }
    let controller: ReadableStreamDefaultController<Uint8Array>;
    const readable = new ReadableStream<Uint8Array>({ start: made => { controller = made; } });
    const say = (text: string) => controller.enqueue(new Uint8Array(Buffer.from(text)));
    let [heard, target, scheme] = ['', through, 'http'];
    const listen = () => {
      if (heard.startsWith(TLS)) [heard, scheme] = [heard.slice(TLS.length), 'https'];
      const end = heard.indexOf('\r\n\r\n');
      if (end < 0) return;
      const [first, ...lines] = heard.slice(0, end).split('\r\n');
      const [method, path] = first!.split(' ');
      if (method === 'CONNECT') {
        heard = heard.slice(end + 4);
        [target, scheme] = [path!, 'http'];
        say('HTTP/1.1 200 OK\r\n\r\n');
        return listen();
      }
      const all = lines.map(text => [text.slice(0, text.indexOf(':')).toLowerCase(), text.slice(text.indexOf(':') + 1).trim()] as [string, string]);
      const body = heard.slice(end + 4);
      if (body.length < Number(all.find(([name]) => name === 'content-length')?.[1] ?? 0)) return;
      const headers = all.filter(([name]) => !['connection', 'content-length', 'host'].includes(name)).sort();
      const sent = { url: `${through} -> ${scheme}://${target}${path}`, method: method!, headers, body: Buffer.from(body, 'latin1').toString() };
      let answer = suite.answer!(sent);
      // Only whole answers come over these connections.
      if (answer.fails !== undefined) answer = { status: 502, headers: [['content-type', 'text/plain']], body: '' };
      exchanges.push({ sent, answer });
      const given = Buffer.from(answer.body ?? '');
      say(`HTTP/1.1 ${answer.status ?? 200} Any\r\n${(answer.headers ?? []).map(([name, value]) => `${name}: ${value}\r\n`).join('')}Content-Length: ${given.length}\r\n\r\n${given}`);
      controller.close();
      heard = '';
    };
    return { readable, writable: new WritableStream<Uint8Array>({ write: chunk => { heard += Buffer.from(chunk).toString('latin1'); listen(); } }), close: async () => {} };
  };
  platform.initSocketDial({ connect, startTls: async (transport: Any) => {
    const writer = transport.writable.getWriter();
    await writer.write(Buffer.from(TLS));
    writer.releaseLock();
    return transport;
  } });
  platform.initRuntimeKind('node');
  platform.initEnv((name: string) => env[name]);
  platform.initTimingSafeEqual(timingSafeEqual);
  platform.initExternalResourceFetcher(answerFetch);
  platform.initFetch(answerFetch, { decoders: nodeHttpContentDecoders });
  globalThis.fetch = answerFetch as typeof fetch;
  platform.initHttpContentEncoders(nodeHttpContentEncoders);
  platform.initFileStore(files);
  platform.initImageCacheStore(new SqliteImageCacheStore(db, platform.IMAGE_CACHE_POLICY));
  initRepo(repo);
  initDumpStore(dumps);
  initDumpBroker(broker);
  initGatewayRuntimeBindingsResolver(() => ({ repo, fileStore: files, imageProcessor: {}, dumpStore: dumps, dumpBroker: broker, externalResourceFetcher: answerFetch }));
  initBackgroundSchedulerResolver(() => trackBackground);
  // Errors are answered with as well.
  for (const level of ['log', 'info', 'warn', 'error'] as const) console[level] = () => {};
  const { app } = createApp();

  const rows = async (sql: string): Promise<Any[]> => (await db.prepare(sql).all()).results;
  const names = async () => (await rows("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%migrations' ORDER BY rowid")).map(({ name }) => name);
  await seeded(repo, db);
  await suite.prepare?.(repo, db, dumps);
  const kept = readdirSync(directory, { recursive: true, withFileTypes: true }).filter(entry => entry.isFile()).map(entry => join(entry.parentPath, entry.name)).sort();
  const stored = Object.fromEntries(kept.map(path => [relative(directory, path).replaceAll('\\', '/'), base64(readFileSync(path))]));
  const tables = await names();
  // The rows are put back as they were, without what triggers make of that.
  const triggers = await rows("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY rowid");
  const setup: string[] = triggers.map(({ name }) => `DROP TRIGGER ${name}`);
  setup.push(...[...tables].reverse().map(table => `DELETE FROM ${table}`));
  setup.push('DELETE FROM sqlite_sequence');
  for (const table of tables) {
    for (const row of await rows(`SELECT * FROM ${table}`)) {
      setup.push(`INSERT INTO ${table} (${Object.keys(row).map(name => `"${name}"`).join(', ')}) VALUES (${Object.values(row).map(literal).join(', ')})`);
    }
  }
  setup.push(...triggers.map(({ sql }) => sql));
  const contents = async () => Object.fromEntries(await Promise.all(tables.map(async table => [table, (await rows(`SELECT * FROM ${table}`)).map(line).sort()] as const)));
  let known: Record<string, string[]> = {};
  const without = (lines: string[], others: string[]) => {
    const left = new Map<string, number>();
    for (const other of others) left.set(other, (left.get(other) ?? 0) + 1);
    return lines.filter(text => {
      const count = left.get(text) ?? 0;
      if (count > 0) left.set(text, count - 1);
      return count === 0;
    });
  };
  const world: World = {
    get now() { return clock; },
    rows,
    one: async (sql, other = []) => {
      const found = (await rows(sql)).map(row => Object.values(row)[0]);
      return found.length === 0 || other.length > 0 && chance(10) ? oneOf(other.length > 0 ? other : [undefined]) : oneOf(found);
    },
  };

  let asked = 0;
  const run = async () => {
    const isReset = asked % EPISODE === 0;
    if (isReset) {
      for (const sql of setup) await db.exec(sql);
      known = await contents();
      suite.reset?.();
      clock += 10_000;
    }
    if (isReset || chance(10)) env = { ADMIN_KEY: 'admin-key', RUNTIME_LOCATION: 'hkg', ...suite.env?.() };
    asked += 1;
    drawn = asked * 1000;
    clock += oneOf([0, 1, 900, 5_000, 31_000, 61_000]);
    const ask = await suite.request(world);
    // Of the request alone, whatever was drawn to make it.
    drawn = asked * 1000;
    const { path, method = 'GET' } = ask;
    const hasBody = ask.body !== undefined;
    const text = !hasBody ? '' : typeof ask.body === 'string' ? ask.body : realize(ask.body);
    const headers: [string, string][] = [
      ...(chance(97) ? ask.as ?? SESSIONS.admin! : oneOf(Object.values(SESSIONS))),
      ...(hasBody && chance(98) ? [['content-type', chance(95) ? 'application/json' : oneOf(['text/plain', 'application/json; charset=utf-8', 'application/x+json', 'application/json, text/plain'])] as [string, string]] : []),
      ...ask.headers ?? [],
    ];
    if (!headers.some(([name]) => name === 'host')) headers.push(['host', 'floway.example']);
    exchanges = [];
    const host = headers.find(([name]) => name === 'host')![1];
    const response: Response = await app.request(`http://${host}${path}`, { method, headers, ...hasBody ? { body: Buffer.from(text) } : {} });
    for (const [key, dumps] of Object.entries(ask.published ?? {})) {
      for (const dump of dumps) await broker.publish(key, dump);
      await broker.closeChannel(key, '');
    }
    const body = Buffer.from(await response.arrayBuffer());
    await flushBackground();
    try {
      suite.received?.(ask, response.status, JSON.parse(body.toString()));
    } catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
    }
    const now = await contents();
    const changes = tables.flatMap(table => {
      const [gone, added] = [without(known[table]!, now[table]!), without(now[table]!, known[table]!)];
      return gone.length + added.length === 0 ? [] : [[table, gone, added]];
    });
    known = now;
    return {
      at: clock, drawn: asked * 1000, ...(isReset ? { reset: true } : {}), env,
      request: { path, method, headers, body: base64(text) }, ...(ask.published === undefined ? {} : { published: ask.published }), exchanges,
      response: { status: response.status, headers: [...response.headers].filter(([name]) => name !== 'content-length'), body: base64(body) },
      changes,
    };
  };
  return { setup, files: stored, tables, run, close: () => rmSync(directory, { recursive: true, force: true }) };
};

/** The credentials that there are at first. */
export const SESSIONS: Record<string, [string, string][]> = {
  admin: [['x-floway-session', 's-admin']],
  user: [['x-floway-session', 's-user']],
  nobody: [['x-floway-session', 's-nobody']],
  careful: [['x-floway-session', 's-careful']],
  disabled: [['x-floway-session', 's-disabled']],
  gone: [['x-floway-session', 's-gone']],
  unknown: [['x-floway-session', 's-unknown']],
  key: [['x-floway-admin-key', 'admin-key']],
  wrongKey: [['x-floway-admin-key', 'other']],
  apiKey: [['authorization', 'Bearer sk-user']],
  adminApiKey: [['x-api-key', 'sk-admin']],
  none: [],
};
/** Whoever signed in most often is an administrator, who may do anything. */
export const anyone = () => SESSIONS[oneOf(['admin', 'admin', 'admin', 'user', 'user', 'nobody', 'careful', 'key', 'apiKey', 'adminApiKey'])]!;

export { chance, oneOf, pick };
