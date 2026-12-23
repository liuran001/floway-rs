// Generates crates/gateway/scheduled/tests/scheduled.generated.json: databases
// with rows to expire, and what is left after each run of gateway/scheduled
// `runScheduledMaintenance`.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/scheduled.mts [databases] [seed] [file]

import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chance, many, oneOf, pick, reseed } from './translate/random.mts';
import { repoRoot, ts } from './translate/setup.mts';
import { migrationsDir } from '../floway.mjs';

type Any = any;
const { createNodeSqliteDatabase } = await ts('../platforms/node/src/node-sqlite-database.ts');
const { SqliteImageCacheStore } = await ts('../platforms/node/src/sqlite-image-cache-store.ts');
const { applyMigrations } = await ts('../platforms/node/src/migrate.ts');
const { SqlRepo } = await ts('../gateway/repo/src/sql.ts');
const { initRepo } = await ts('../gateway/repo/src/index.ts');
const { FileDumpStore, initDumpStore } = await ts('../gateway/dump/src/index.ts');
const { runScheduledMaintenance } = await ts('../gateway/scheduled/src/index.ts');
const { IMAGE_CACHE_POLICY, initFileStore, initImageCacheStore } = await ts('platform/src/index.ts');

const DATABASES = Number(process.argv[2] ?? 12);
reseed(Number(process.argv[3] ?? 5));
const DAY = 86_400_000;
const HOUR = 3_600_000;
const START_MS = Date.UTC(2026, 0, 2, 3, 59, 59, 0);
const TODAY = START_MS - START_MS % DAY;
let clock = START_MS;
Date.now = () => clock;

const KEYS = ['k1', 'k2', 'k3', 'gone'];
const rows = (count: number, insert: string, columns: string) =>
  `WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < ${count - 1}) INSERT INTO ${insert} SELECT ${columns} FROM n`;
const text = (value: string) => `'${value}'`;
const setting = (scope: string, id: string) => {
  const seconds = oneOf([0, 3_600, 86_400, 86_400 * 3, 86_400 * 40]);
  return `INSERT INTO client_settings (scope, scope_id, settings_json, updated_at) VALUES ('${scope}', '${id}', '{"openaiResponsesRetentionSeconds":${seconds}}', 'x')`;
};
const fault = (table: string) => `CREATE TRIGGER fault BEFORE DELETE ON ${table} BEGIN SELECT RAISE(ABORT, 'fault'); END`;

// Each statement leaves rows whose ids the loop counter names.
const setup = (): string[] => {
  const retention = () => oneOf(['NULL', '1', '3600', '86400']);
  const sql = [
    `INSERT INTO users (id, username, created_at) VALUES (7, 'seven', 'x')`,
    `INSERT INTO api_keys (id, user_id, name, key, created_at, deleted_at, server_secret, dump_retention_seconds) VALUES ${KEYS.slice(0, 3).map((id, at) =>
      `('${id}', ${oneOf([1, 7])}, '${id}', 'sk-${id}', 'x', ${chance(20) ? `'x'` : 'NULL'}, '${`0${at}`.repeat(32)}', ${retention()})`).join(', ')}`,
  ];
  if (chance(50)) sql.push(setting('global', 'global'));
  if (chance(40)) sql.push(setting('user', '7'));
  for (const key of KEYS.slice(0, 3)) if (chance(40)) sql.push(setting('key', key));
  if (chance(80)) sql.push(`UPDATE site_settings SET request_log_retention_days = ${oneOf([1, 3, 30])}`, `INSERT OR IGNORE INTO site_settings (id, updated_at, request_log_retention_days) VALUES (1, 'x', ${oneOf([1, 3, 30])})`);
  for (const key of KEYS) {
    if (chance(60)) sql.push(rows(oneOf([1, 30, 99, 100, 230]), 'responses_items (id, api_key_id, payload_json, item_hash, payload_hash, refreshed_at)',
      `'i' || i, ${text(key)}, '{}', 'h' || i, 'p' || i, ${TODAY} - (i % ${oneOf([1, 5, 50])}) * ${DAY}`));
    if (chance(50)) sql.push(rows(oneOf([1, 30, 100, 170]), 'responses_snapshots (id, api_key_id, item_ids_json, refreshed_at)',
      `'s' || i, ${text(key)}, '[]', ${TODAY} - (i % ${oneOf([1, 5, 50])}) * ${DAY}`));
    if (chance(60)) {
      const created = `${START_MS} - (i % 7) * ${oneOf([1_000, HOUR, DAY])}`;
      const file = `'dumps/v1/${key}/' || strftime('%Y%m%d%H', (${created}) / 1000, 'unixepoch') || '/d' || i || '.req.gz'`;
      sql.push(rows(oneOf([1, 20, 50, 120]), 'dump_records (key_id, id, created_at, meta_json, request_headers_json, request_body_descriptor)',
        `${text(key)}, 'd' || i, ${created}, '{}', '[]', CASE WHEN i % 3 = 0 THEN NULL ELSE json_object('key', ${file}) END`));
    }
  }
  sql.push(rows(oneOf([40, 700, 2_300]), 'request_logs (id, started_at, created_at, user_id, key_id, method, path, operation, outcome)',
    `'r' || i, ${START_MS} - (i % 60) * ${HOUR * 5}, ${START_MS} - (i % 60) * ${HOUR * 5}, 1, 'k1', 'POST', '/', 'x', 'ok'`));
  sql.push(rows(oneOf([40, 700, 11_000]), 'upstream_responses_state (upstream_id, api_key_id, prefix_hash, response_id, expires_at)',
    `'u', 'k1', 'p' || i, 'r', ${START_MS} + (i % 11 - ${oneOf([5, 11])}) * ${HOUR}`));
  sql.push(rows(oneOf([10, 450, 900]), 'spilled_files (file_key, owner_kind, owner_key, state, collect_after)',
    `'files/' || i, 'item', 'x', CASE WHEN i % 4 = 0 THEN 'staged' ELSE 'retired' END, CASE WHEN i % 4 = 0 THEN ${START_MS} + (i % 9 - 4) * 60000 ELSE 0 END`));
  sql.push(rows(20, 'image_cache (key, value, expires_at)', `'i' || i, x'00', ${START_MS} + (i % 9 - 4) * ${HOUR}`));
  if (chance(40)) {
    sql.push(
      'DROP TRIGGER expiration_sweeps_reject_nonempty_delete',
      'DELETE FROM expiration_sweeps',
      'UPDATE cleanup_backfills SET next_rowid = 0, complete = 0',
    );
  }
  return sql;
};

const before = (): string[] => oneOf([
  () => [],
  () => [],
  () => [],
  () => ['DROP TRIGGER IF EXISTS fault', fault(oneOf(['request_logs', 'responses_snapshots', 'responses_items', 'dump_records', 'spilled_files', 'image_cache', 'upstream_responses_state', 'expiration_sweeps']))],
  () => ['DROP TRIGGER IF EXISTS fault'],
  // Another run takes the lease over.
  () => ['DROP TRIGGER IF EXISTS fault', `CREATE TRIGGER fault AFTER DELETE ON ${oneOf(['request_logs', 'image_cache', 'responses_items', 'upstream_responses_state'])} BEGIN UPDATE scheduled_maintenance SET claim_token = 'thief'; END`],
  () => [`UPDATE scheduled_maintenance SET claim_token = 'other', claimed_at = ${clock} - ${oneOf([60_000, 299_999, 300_000, 300_001])}`],
  () => ['UPDATE scheduled_maintenance SET claim_token = NULL, claimed_at = NULL'],
  () => [`UPDATE expiration_sweeps SET claim_token = 'x' || key_id || domain, claimed_at = ${clock} - ${oneOf([HOUR - 1, HOUR, HOUR + 1])}`],
])();

const TABLES: Record<string, string> = {
  items: `SELECT api_key_id || id FROM responses_items ORDER BY 1`,
  snapshots: `SELECT api_key_id || id FROM responses_snapshots ORDER BY 1`,
  dumps: `SELECT key_id || id FROM dump_records ORDER BY 1`,
  logs: `SELECT id FROM request_logs ORDER BY 1`,
  states: `SELECT prefix_hash FROM upstream_responses_state ORDER BY 1`,
  spilled: `SELECT file_key || state || (claim_token IS NOT NULL) FROM spilled_files ORDER BY 1`,
  images: `SELECT key FROM image_cache ORDER BY 1`,
  sweeps: `SELECT domain || ' ' || key_id || ' ' || due_at || ' ' || revision || ' ' || (claim_token IS NOT NULL) FROM expiration_sweeps ORDER BY 1`,
  backfills: `SELECT source || ' ' || next_rowid || ' ' || complete FROM cleanup_backfills ORDER BY 1`,
  maintenance: `SELECT claim_token IS NOT NULL FROM scheduled_maintenance`,
};
const brief = (values: unknown[]) => values.length <= 10
  ? values.map(String)
  : [String(values.length), createHash('sha256').update(values.join('\n')).digest('hex')];

console.error = () => undefined;
const databases = [];
for (let index = 0; index < DATABASES; index += 1) {
  clock = START_MS;
  const db = createNodeSqliteDatabase(':memory:') as Any;
  await applyMigrations(db, migrationsDir);
  const sql = setup();
  for (const statement of sql) await db.exec(statement);
  const files = new Set(Array.from({ length: 30 }, (_, at) => `files/${at * 17}`));
  const store = { deleteKeys: async (keys: string[]) => keys.forEach(key => files.delete(key)) };
  initFileStore(store);
  const dumps = new FileDumpStore(db, store);
  initDumpStore(dumps);
  initRepo(new SqlRepo(db, dumps));
  initImageCacheStore(new SqliteImageCacheStore(db, IMAGE_CACHE_POLICY));
  const runs = [];
  for (const _ of many(4 + pick(4), () => 0)) {
    const statements = before();
    for (const statement of statements) await db.exec(statement);
    let failed = false;
    await runScheduledMaintenance('LOCAL', () => undefined).catch(() => { failed = true; });
    const left: Record<string, string[]> = {};
    for (const [name, query] of Object.entries(TABLES)) {
      const { results } = await db.prepare(query).all();
      left[name] = brief(results.map((row: Any) => Object.values(row)[0]));
    }
    runs.push({ at: clock, before: statements, failed, left, files: brief([...files].sort()) });
    clock += oneOf([1, 60_000, 60_000, HOUR, DAY, DAY * 3, DAY * 45]);
  }
  databases.push({ setup: sql, runs });
}

const file = process.argv[4] ?? 'crates/gateway/scheduled/tests/scheduled.generated.json';
writeFileSync(file, `${JSON.stringify({ tables: TABLES, databases })}\n`);
const all = databases.flatMap(({ runs }) => runs);
console.log(`${databases.length} databases, ${all.length} runs, ${all.filter(run => run.failed).length} failed -> ${file}`);
