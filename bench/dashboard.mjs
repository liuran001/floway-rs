#!/usr/bin/env node
// What the dashboard asks for, of the Node target and the Rust binary, over the
// same database of about the size of a busy deployment.
//
//   node bench/dashboard.mjs [--targets node-bundled,rust] [--rust-bin path] [--logs 1000000] [--seconds 2]
//
// Every page is asked for by one client for `--seconds`, then the pages are
// asked for by eight clients at once.

import { mkdtempSync, rmSync, statSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { applyMigrations } from '../parity/lib/db.mjs';
import { adminClient } from '../parity/lib/fixtures.mjs';
import { ADMIN_KEY, startTarget } from '../parity/lib/targets.mjs';
import { processStats } from './proc-stats.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const { values: a } = parseArgs({
  options: {
    targets: { type: 'string', default: 'node-bundled,rust' },
    'rust-bin': { type: 'string', default: join(repoRoot, 'target/release/floway.exe') },
    logs: { type: 'string', default: '1000000' },
    seconds: { type: 'string', default: '2' },
  },
});
const config = {
  nodeExe: process.execPath,
  flowayTsDir: resolve(process.env.FLOWAY_TS_DIR ?? join(repoRoot, 'floway')),
  migrationsDir: join(repoRoot, 'floway/gateway/repo/migrations'),
  rustBin: resolve(a['rust-bin']),
  rustArgs: ['serve'],
  production: true,
};
const PORT = 18891;
const HOUR = 3_600_000;
const now = Date.now();
const hour = at => new Date(at).toISOString().slice(0, 13);

const dir = mkdtempSync(join(tmpdir(), 'floway-dashboard-'));
const seed = async () => {
  applyMigrations(join(dir, 'floway.db'), config.migrationsDir);
  const target = await startTarget({ kind: 'node-bundled', dataDir: dir, port: PORT, config });
  try {
    const admin = adminClient(target.baseUrl, ADMIN_KEY);
    await admin.post('/api/upstreams', {
      kind: 'custom', name: 'Bench', hue: 210,
      config: { baseUrl: 'http://127.0.0.1:9', apiKey: 'sk-upstream', endpoints: { openaiChatCompletions: {} }, ingressHeadersRules: [], modelsFetch: { enabled: false, authStyle: 'bearer', endpoint: '/v1/models' } },
      option_overrides: {}, proxy_fallback_list: [],
    });
    await admin.post('/api/keys', { name: 'bench', key_source: 'custom', custom_key: 'sk-bench-key' });
  } finally {
    await target.stop();
  }
  const db = new DatabaseSync(join(dir, 'floway.db'), { timeout: 60_000 });
  db.exec('PRAGMA synchronous = OFF; PRAGMA foreign_keys = OFF; PRAGMA cache_size = -400000');
  // Triggers, if any, are for changes by the server.
  const columns = db.prepare('PRAGMA table_info(api_keys)').all().map(({ name }) => name);
  const copied = columns.map(name => name === 'id' ? "'k-' || n" : name === 'key' ? "'sk-bench-' || n" : name === 'name' ? "'Key ' || n" : name === 'server_secret' ? 'lower(hex(randomblob(32)))' : `"${name}"`);
  db.exec(`WITH RECURSIVE c(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM c WHERE n < 249)
    INSERT INTO api_keys (${columns.map(name => `"${name}"`).join(', ')}) SELECT ${copied.join(', ')} FROM c, (SELECT * FROM api_keys LIMIT 1)`);
  const [{ id: upstream }] = db.prepare('SELECT id FROM upstreams').all();
  const count = Number(a.logs);
  // The numbers are spread by multiplying with primes, the same on every run.
  db.exec('BEGIN');
  db.exec(`WITH RECURSIVE c(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM c WHERE n < ${count - 1})
    INSERT INTO request_logs (id, started_at, created_at, user_id, key_id, upstream_id, method, path, operation, requested_model, model, target_api, is_stream, status, outcome, duration_ms, ttft_ms, tpot_us, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_1h_tokens, cost_nanodollars, cost_usd, usage_detail_json, error_summary, admin_meta_json, has_dump)
    SELECT printf('%026d', n), at, at + 900, 1, 'k-' || ((n * 7919) % 250), '${upstream}', 'POST', '/v1/chat/completions', 'chat', model, model, 'openaiChatCompletions', n % 3 > 0,
      CASE WHEN n % 37 = 0 THEN 500 ELSE 200 END, CASE WHEN n % 37 = 0 THEN 'error' ELSE 'ok' END, 400 + (n * 31) % 30000, 100 + (n * 17) % 5000, 5000 + (n * 13) % 40000,
      (n * 101) % 90000, (n * 53) % 4000, (n * 71) % 50000, 0, 0, 12345678, '0.012345678',
      '{"metrics":[{"metric":"input_tokens","quantity":"5","unitPrice":"0.000001","cost":"0.000005"},{"metric":"output_tokens","quantity":"9","unitPrice":"0.000005","cost":"0.000045"}]}',
      CASE WHEN n % 37 = 0 THEN 'upstream said no' END, '{"clientIp":"1.2.3.4","runtimeLocation":"LOCAL","requestBytes":5120,"responseBytes":6200,"failoverAttempts":[]}', 0
    FROM (SELECT n, ${now} - CAST((${count} - n) * ${(20 * 24 * HOUR / count).toFixed(3)} AS INTEGER) AS at, 'model-' || ((n * 31) % 60) AS model FROM c)`);
  const usage = db.prepare(`INSERT INTO usage (key_id, model, upstream, hour, pricing_selector, metric, quantity, unit_price) VALUES (?, ?, '${upstream}', ?, '{}', ?, ?, '0.000001')`);
  const requests = db.prepare(`INSERT INTO usage_requests (key_id, model, upstream, hour, pricing_selector, requests) VALUES (?, ?, '${upstream}', ?, '{}', ?)`);
  const summary = db.prepare(`INSERT INTO performance_summary (hour, key_id, model, upstream, operation, runtime_location, requests, ttft_samples_ok, errors_with_output, errors_no_output, neutral, tpot_samples, ttft_ms_sum, tpot_us_sum) VALUES (?, ?, ?, '${upstream}', 'chat', 'LOCAL', 10, 10, 0, 0, 0, 10, 12000, 90000)`);
  const buckets = db.prepare(`INSERT INTO performance_buckets (hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count) VALUES (?, ?, ?, '${upstream}', 'chat', 'LOCAL', ?, ?, ?, 10)`);
  for (let at = 0; at < 24 * 28; at++) {
    const when = hour(now - at * HOUR);
    for (let i = 0; i < 50; i++) {
      const [key, model] = [`k-${(at * 7 + i * 5) % 250}`, `model-${(at + i) % 60}`];
      for (const metric of ['input_tokens', 'output_tokens', 'input_cache_read_tokens']) usage.run(key, model, when, metric, String(1000 + at * i));
      requests.run(key, model, when, 10);
      summary.run(when, key, model);
      buckets.run(when, key, model, 'ttft_ms', 1000, 1500);
      buckets.run(when, key, model, 'tpot_us', 8000, 10000);
    }
  }
  db.exec('COMMIT');
  db.close();
};

const [start, week, month, end] = [hour(now - 24 * HOUR), hour(now - 7 * 24 * HOUR), hour(now - 27 * 24 * HOUR), hour(now + HOUR)];
const PAGES = {
  'signed-in user': '/auth/me',
  'API keys': '/api/keys',
  models: '/api/models',
  'request logs, first page': '/api/request-logs?limit=50&include_facets=true',
  'request logs, one key': '/api/request-logs?limit=50&key_id=k-7',
  'request logs, text': '/api/request-logs?limit=50&q=said%20no',
  'request statistics, day': `/api/request-logs/stats?start_ms=${now - 24 * HOUR}&end_ms=${now}`,
  'usage, day': `/api/token-usage/overview?format=fixed-buckets&start=${start}&end=${end}&bucket=hour&group_by=model`,
  'usage, four weeks': `/api/token-usage/overview?format=fixed-buckets&start=${month}&end=${end}&bucket=1d&group_by=keyId`,
  'performance, week': `/api/performance/overview?start=${week}&end=${end}&bucket=6h&group_by=model`,
  'performance, four weeks': `/api/performance/overview?start=${month}&end=${end}&bucket=1d&group_by=model`,
  export: '/api/export?include_performance=1',
};
const headers = { 'x-floway-admin-key': ADMIN_KEY };
const percentile = (sorted, p) => +sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))].toFixed(2);

const measure = async kind => {
  const target = await startTarget({ kind, dataDir: dir, port: PORT, config });
  try {
    const ask = async path => {
      const at = performance.now();
      const response = await fetch(target.baseUrl + path, { headers });
      const { byteLength } = await response.arrayBuffer();
      return { status: response.status, bytes: byteLength, ms: performance.now() - at };
    };
    const pages = {};
    for (const [name, path] of Object.entries(PAGES)) {
      const first = await ask(path);
      const times = [];
      const until = performance.now() + Number(a.seconds) * 1000;
      const cpu = processStats(target.pid).cpuMs;
      do times.push((await ask(path)).ms); while (performance.now() < until || times.length < 3);
      const spent = processStats(target.pid).cpuMs - cpu;
      times.sort((x, y) => x - y);
      pages[name] = { status: first.status, bytes: first.bytes, first: +first.ms.toFixed(1), n: times.length, p50: percentile(times, 0.5), p99: percentile(times, 0.99), cpu: +(spent / times.length).toFixed(2) };
      console.error(kind, name, JSON.stringify(pages[name]));
    }
    // What a dashboard of several people asks at once, the export left out.
    const paths = Object.entries(PAGES).filter(([name]) => name !== 'export').map(([, path]) => path);
    const times = [];
    const until = performance.now() + 5 * Number(a.seconds) * 1000;
    let at = 0;
    await Promise.all(Array.from({ length: 8 }, async () => {
      while (performance.now() < until) times.push((await ask(paths[at++ % paths.length])).ms);
    }));
    times.sort((x, y) => x - y);
    const stats = processStats(target.pid);
    const together = { perSecond: +(times.length / 5 / Number(a.seconds)).toFixed(1), p50: percentile(times, 0.5), p99: percentile(times, 0.99), peakMB: Math.round((stats.peak ?? stats.ws) / 2 ** 20) };
    console.error(kind, 'eight at once', JSON.stringify(together));
    return { pages, together };
  } finally {
    await target.stop();
  }
};

try {
  const at = performance.now();
  await seed();
  console.error(`seeded ${a.logs} logs, ${Math.round(statSync(join(dir, 'floway.db')).size / 2 ** 20)} MB, in ${Math.round((performance.now() - at) / 1000)} s`);
  const results = {};
  for (const kind of a.targets.split(',')) results[kind] = await measure(kind);
  console.log(JSON.stringify(results, null, 1));
} finally {
  rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
}
