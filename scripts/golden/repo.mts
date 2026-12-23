// Generates crates/gateway/repo/tests/repo.generated.json: transcripts of
// gateway/repo `SqlRepo` calls against a freshly migrated node:sqlite
// database. The clock and the random source are deterministic and mirrored by
// the Rust test; each scenario records every call's result (or error
// message) and finally every non-empty table's rows as SQL `quote()`
// literals, so storage types are compared too.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/repo.mts

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { gunzipSync } from 'node:zlib';

import { scenarios, type Step } from './repo-scenarios.mts';
import { flowayCommit } from '../floway.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) {
  throw new Error(`FLOWAY_TS_DIR is at ${head(tsDir)}, FLOWAY_COMMIT is ${flowayCommit}`);
}

// Deterministic entropy, mirrored by the Rust test: byte i of a scenario's
// random stream is i & 0xff. The clock starts at START_MS for every scenario
// and moves only when a step sets `at`.
export const START_MS = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
let randomCounter = 0;
let clockMs = START_MS;
crypto.getRandomValues = (<T extends ArrayBufferView>(buf: T): T => {
  const bytes = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  for (let i = 0; i < bytes.length; i++) bytes[i] = randomCounter++ & 0xff;
  return buf;
}) as typeof crypto.getRandomValues;
const RealDate = Date;
class FrozenDate extends RealDate {
  constructor(...args: unknown[]) {
    if (args.length === 0) super(clockMs);
    else super(...(args as [number]));
  }
  static override now() { return clockMs; }
}
globalThis.Date = FrozenDate as DateConstructor;

// The repository collates in the host's default locale. Production runs
// en-US, which the Rust side pins, whatever machine generates this file.
const localeCompare = String.prototype.localeCompare;
String.prototype.localeCompare = function (that, locales = 'en', options) {
  return localeCompare.call(this, that, locales, options);
};

const load = (path: string) => import(pathToFileURL(join(tsDir, path)).href);
const { createNodeSqliteDatabase } = await load('platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await load('platforms/node/src/migrate.ts');
const { SqlRepo } = await load('gateway/repo/src/sql.ts');
const { concatTextValues } = await load('libs/json/shared/src/index.ts');

type SqlDb = {
  prepare(q: string): { bind(...v: unknown[]): { all<T>(): Promise<{ results: T[] }> }; all<T>(): Promise<{ results: T[] }> };
  exec(sql: string): Promise<unknown>;
};

const migrationsDir = join(tsDir, 'gateway/repo/migrations');

// Seed rows written by migrations carry the wall-clock time of the migration
// run. Both sides pin every ISO timestamp left by migrations to one value
// before a scenario starts, so the dumps compare.
const PINNED_SEED_TIME = '2026-01-01T00:00:00.000Z';
const baseline: string[] = [];
{
  const db = createNodeSqliteDatabase(':memory:') as SqlDb;
  await applyMigrations(db, migrationsDir);
  const { results: tables } = await db.prepare(
    `SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> '_migrations' ORDER BY name`,
  ).all<{ name: string }>();
  for (const { name } of tables) {
    const { results: cols } = await db.prepare(`SELECT name, type FROM pragma_table_info(?) ORDER BY cid`).bind(name).all<{ name: string; type: string }>();
    for (const col of cols) {
      if (col.type.toUpperCase() !== 'TEXT') continue;
      const { results } = await db.prepare(
        `SELECT count(*) AS n FROM "${name}" WHERE "${col.name}" GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T*Z'`,
      ).all<{ n: number }>();
      if (results[0]!.n > 0) {
        baseline.push(`UPDATE "${name}" SET "${col.name}" = '${PINNED_SEED_TIME}' WHERE "${col.name}" GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T*Z'`);
      }
    }
  }
}

// Columns the repository fills from SQLite's own clock (`strftime('now')`),
// which neither side can pin: their non-NULL values compare as a placeholder.
const VOLATILE: Record<string, string[]> = {
  client_settings: ['updated_at'],
  search_config: ['updated_at'],
  site_settings: ['updated_at'],
  user_preferences: ['updated_at'],
};

// Every table's rows as SQL literals, in a canonical order. The migration
// ledger is the same on both sides by construction and is left out;
// sqlite_sequence is kept because AUTOINCREMENT state is observable.
// Two zlib builds compress differently, so what a hash or a length of gzipped
// bytes decides is masked, and the bytes themselves compare unpacked.
const sha256 = (bytes: Uint8Array | string) => createHash('sha256').update(bytes).digest('hex');
const maskKeys = (text: string) => text.replace(/(\/objects\/[0-9a-f]{64}\/[0-9a-f]{64}\/)[0-9a-f]{64}-/g, '$1<gz>-');
// `payload_json` of a stored Responses item, as a SQL literal.
const unpackPayload = (literal: string) => {
  const packed = /"storage":"(\w+)","encoding":"gzip","sha256":"(\w+)",(?:"payload":"([\w+/=]+)"|"byteLength":\d+)\}'$/.exec(literal);
  if (packed === null) return literal;
  const [, storage, hash, payload] = packed;
  if (payload === undefined) return storage;
  const bytes = Buffer.from(payload, 'base64');
  return `${storage} ${sha256(bytes) === hash} ${gunzipSync(bytes).toString()}`;
};
const describeFile = (key: string, bytes: Uint8Array) => {
  if (!key.endsWith('.gz')) return `${bytes.length} ${sha256(bytes)}`;
  const skeleton = gunzipSync(bytes);
  return `${key.includes(`/${sha256(bytes)}-`)} ${skeleton.length} ${sha256(skeleton)}`;
};
const dumpFiles = (files: Map<string, Uint8Array>) =>
  Object.fromEntries([...files].map(([key, bytes]) => [maskKeys(key), describeFile(key, bytes)]).sort(([a], [b]) => (a! < b! ? -1 : 1)));

const dump = async (db: SqlDb) => {
  const { results: tables } = await db.prepare(
    `SELECT name FROM sqlite_schema WHERE type = 'table'
       AND (name NOT LIKE 'sqlite_%' OR name = 'sqlite_sequence') AND name <> '_migrations'
     ORDER BY name`,
  ).all<{ name: string }>();
  const out: Record<string, string[][]> = {};
  for (const { name } of tables) {
    const { results: cols } = await db.prepare(`SELECT name FROM pragma_table_info(?) ORDER BY cid`).bind(name).all<{ name: string }>();
    const volatile = VOLATILE[name] ?? [];
    const select = cols.map(c => volatile.includes(c.name)
      ? `CASE WHEN "${c.name}" IS NULL THEN 'NULL' ELSE '<volatile>' END`
      : `quote("${c.name}")`).join(', ');
    const order = cols.map((_, i) => i + 1).join(', ');
    const { results } = await db.prepare(`SELECT ${select} FROM "${name}" ORDER BY ${order}`).all<Record<string, string>>();
    if (results.length === 0) continue;
    out[name] = results.map(row => Object.entries(row).map(([, value], at) =>
      maskKeys(name === 'responses_items' && cols[at]!.name === 'payload_json' ? unpackPayload(String(value)) : String(value))));
  }
  return out;
};

// A value as JSON: Maps become [key, value] pair lists, Sets become lists,
// undefined becomes null at the top level and disappears inside objects.
const LONG_TEXT = 2000;
const normalize = (value: unknown): unknown => {
  if (typeof value === 'string' && value.length > LONG_TEXT) return { $sha256: sha256(value), length: value.length };
  if (value === undefined) return null;
  if (value instanceof Map) return [...value].map(([k, v]) => [normalize(k), normalize(v)]);
  if (value instanceof Set) return [...value].map(normalize);
  if (value instanceof Uint8Array) return { $bytes: Buffer.from(value).toString('hex') };
  if (Array.isArray(value)) return value.map(normalize);
  if (value !== null && typeof value === 'object') {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value)) if (v !== undefined) out[k] = normalize(v);
    return out;
  }
  return value;
};

const resolveCall = (repo: Record<string, unknown>, call: string) => {
  if (!call.includes('.')) {
    const method = repo[call] as ((...a: unknown[]) => unknown) | undefined;
    if (typeof method !== 'function') throw new Error(`unknown repo call ${call}`);
    return (args: unknown[]) => method.apply(repo, args);
  }
  const [domain, method] = call.split('.') as [string, string];
  const target = repo[domain] as Record<string, (...a: unknown[]) => unknown> | undefined;
  if (!target || typeof target[method] !== 'function') throw new Error(`unknown repo call ${call}`);
  return (args: unknown[]) => target[method]!(...args);
};

// Steps whose arguments JSON cannot express. The recorded args stay the
// scenario's own; the Rust dispatcher interprets them the same way.
type Any = Record<string, any>;
let files = new Map<string, Uint8Array>();
const special: Record<string, (db: SqlDb, repo: Any, ...args: any[]) => Promise<unknown>> = {
  // Changes the database behind the repository's back.
  $sql: (db, _repo, sql: string) => db.exec(sql),
  // A query's rows, each as a list of SQL-independent JSON values.
  $rows: async (db, _repo, sql: string) =>
    (await db.prepare(sql).all<Record<string, unknown>>()).results.map(row => Object.values(row)),
  // Changes every stored file whose key contains `part`.
  $files: async (_db, _repo, part: string, change: 'delete' | 'truncate' | 'corrupt') => {
    const keys = [...files.keys()].filter(key => key.includes(part));
    for (const key of keys) {
      const bytes = files.get(key)!;
      if (change === 'delete') files.delete(key);
      else if (change === 'truncate') files.set(key, bytes.slice(1));
      else files.set(key, bytes.with(20, bytes[20]! ^ 1));
    }
    return keys.length;
  },
  // `upstreams.replace` from the row as stored now: `patch` edits the new
  // record, `previousPatch` the one the caller believes is current.
  $replaceUpstream: async (_db, repo, id: string, patch: Any, { previousPatch, ...rest }: Any = {}) => {
    const previous = await repo.upstreams.getById(id);
    return await repo.upstreams.replace({ previous: { ...previous, ...previousPatch }, upstream: { ...previous, ...patch }, ...rest });
  },
  // `upstreams.saveState` with a mutator that returns `merge` over the
  // current state or `set`, first running `race` on the first `races` calls.
  // Returns what each call was given.
  $saveState: async (db, repo, id: string, op: Any) => {
    const seen: unknown[] = [];
    await repo.upstreams.saveState(id, (current: unknown, version: number) => {
      seen.push([current, version]);
      if (seen.length <= (op.races ?? 0)) void db.exec(String(op.race).replaceAll('$n', String(seen.length)));
      if (op.fail) throw new Error(op.fail);
      return 'merge' in op ? { ...(current as object), ...op.merge } : op.set;
    });
    return seen;
  },
  // `performance.queryOverview` with buckets keyed by the first `bucketPrefix`
  // characters of the hour.
  $performanceOverview: (_db, repo, { bucketPrefix, ...opts }: Any) =>
    repo.performance.queryOverview({ ...opts, bucketForHour: (hour: string) => hour.slice(0, bucketPrefix) }),
};

// Objects in an argument that stand for something else:
//   { $version: id }                      that upstream's row version
//   { $repeat: [text, n] }                text n times over
//   { $base64: n }                        n arbitrary bytes in Base64, others for each n
//   { $stored: [apiKeyId, id] }           the stored Responses item, texts still spilled
//   { $concat: [text, ...] }              one text, spilled if any part is
const resolveArgs = async (db: SqlDb, repo: Any, value: unknown): Promise<unknown> => {
  if (Array.isArray(value)) {
    const items = [];
    for (const item of value) items.push(await resolveArgs(db, repo, item));
    return items;
  }
  if (value === null || typeof value !== 'object') return value;
  if ('$repeat' in value) {
    const [text, n] = value.$repeat as [string, number];
    return text.repeat(n);
  }
  if ('$base64' in value) {
    let state = value.$base64 as number;
    return Buffer.from(Uint8Array.from({ length: value.$base64 as number }, () => {
      state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
      return state >>> 24;
    })).toString('base64');
  }
  if ('$stored' in value) {
    const [apiKeyId, id] = value.$stored as [string, string];
    return (await repo.openaiResponsesItems.lookupMany(apiKeyId, [id], 0))[0].payload.item;
  }
  if ('$concat' in value) return concatTextValues(...await resolveArgs(db, repo, value.$concat) as unknown[]);
  if ('$version' in value) {
    const { results } = await db.prepare('SELECT version FROM upstreams WHERE id = ?').bind(value.$version).all<{ version: number }>();
    return results[0]!.version;
  }
  const out: Any = {};
  for (const [k, v] of Object.entries(value)) out[k] = await resolveArgs(db, repo, v);
  return out;
};

const transcripts = [];
for (const scenario of scenarios) {
  const db = createNodeSqliteDatabase(':memory:') as SqlDb;
  await applyMigrations(db, migrationsDir);
  for (const sql of baseline) await db.exec(sql);
  files = new Map();
  const repo = new SqlRepo(db, {
    get: async (key: string) => files.get(key) ?? null,
    put: async (key: string, bytes: Uint8Array) => void files.set(key, bytes.slice()),
  }) as unknown as Record<string, unknown>;
  randomCounter = 0;
  clockMs = START_MS;
  for (const sql of scenario.setup ?? []) await db.exec(sql);
  const steps = [];
  for (const step of scenario.steps as Step[]) {
    if (step.at !== undefined) clockMs = step.at;
    const record: Record<string, unknown> = { call: step.call, args: step.args ?? [], at: clockMs };
    try {
      const args = await resolveArgs(db, repo, step.args ?? []) as unknown[];
      record.result = normalize(step.call in special
        ? await special[step.call]!(db, repo, ...args)
        : await resolveCall(repo, step.call)(args));
    } catch (error) {
      record.error = error instanceof Error ? error.message : String(error);
    }
    steps.push(record);
  }
  transcripts.push({ name: scenario.name, setup: scenario.setup ?? [], steps, tables: await dump(db), files: dumpFiles(files) });
}

const names = new Set<string>();
for (const t of transcripts) {
  if (names.has(t.name)) throw new Error(`duplicate scenario ${t.name}`);
  names.add(t.name);
}

const outFile = join(repoRoot, 'crates/gateway/repo/tests/repo.generated.json');
writeFileSync(outFile, `${JSON.stringify({ startMs: START_MS, baseline, volatile: VOLATILE, transcripts }, null, 1)}\n`);
console.log(`wrote ${transcripts.length} transcripts to ${outFile}`);
