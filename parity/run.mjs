#!/usr/bin/env node
// Floway parity harness.
//
//   node parity/run.mjs record [--only <name>]   record goldens from the TypeScript Node target
//   node parity/run.mjs check  [--only <name>] [--target rust|node] [--rust-bin <path>] [--gate]
//
// `record` needs the Floway TypeScript tree (FLOWAY_TS_DIR, default:
// .tools/floway) at the commit in FLOWAY_COMMIT with its dependencies installed.
// `check` needs only a target and the goldens. With --gate, only the
// scenarios listed in parity/expected-pass.txt decide the exit status.

import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { gunzipSync } from 'node:zlib';
import { createHash } from 'node:crypto';

import { applyMigrations, exportRows, importRows } from './lib/db.mjs';
import { diff } from './lib/diff.mjs';
import { adminClient } from './lib/fixtures.mjs';
import { sendStep } from './lib/http.mjs';
import { startMockUpstream } from './lib/mock-upstream.mjs';
import { createNormalizer, pathMatcher } from './lib/normalize.mjs';
import { ADMIN_KEY, startTarget } from './lib/targets.mjs';
import { flowayCommit, flowayDir, migrationsDir } from '../scripts/floway.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '..');
const goldenDir = join(here, 'golden');
const TARGET_PORT = 18790;
const MOCK_PORT = 18799;

// Tables whose rows record when background maintenance last ran; their
// contents depend on wall-clock scheduling, not on the requests under test.
const GLOBAL_IGNORED_TABLES = ['scheduled_maintenance', 'expiration_sweeps', 'sqlite_stat1'];

// Values every scenario treats as volatile:
// - measured latencies and the histogram buckets they land in;
// - opaque blobs sealed with a fresh random nonce per request, whose
//   round-trip compatibility scenarios check by sending them back instead.
const GLOBAL_VOLATILE = [
  'db.request_logs.*.duration_ms',
  'db.request_logs.*.ttft_ms',
  'db.request_logs.*.tpot_us',
  'db.performance_summary.*.ttft_ms_sum',
  'db.performance_summary.*.tpot_us_sum',
  '**.reasoning_opaque',
  '**.encrypted_content',
  '**.thoughtSignature',
  '**.content.*.data',
  '**.content_block.data',
];

// Latency histograms: which bucket a sample lands in depends on measured
// time, so compare how many samples each series recorded, not their buckets.
const GLOBAL_TABLE_TRANSFORMS = {
  performance_buckets: rows => {
    const totals = new Map();
    for (const { lower, upper, count, ...series } of rows) {
      void lower; void upper;
      const key = JSON.stringify(series);
      totals.set(key, (totals.get(key) ?? 0) + Number(count));
    }
    return [...totals].map(([key, count]) => ({ ...JSON.parse(key), count }));
  },
};

// What only the Node target writes down: requests that an upstream refused as
// the client's mistake count as errors of its there, and for nothing in Rust.
const NODE_TABLE_TRANSFORMS = {
  performance_summary: rows => rows.filter(row => row.model !== 'err-400-json'),
};

// What only the Rust server tells: the kinds of upstreams, where a request
// names none of them, are one more there.
const RUST_KINDS = ['cloudflare, aistudio, vertex', 'cloudflare, vertex'];

// Identifiers the gateway generates per request (`chatcmpl-<hex>`,
// `up_<hex>`, ...): numbered by first appearance, so reuse stays checked.
const GLOBAL_ID_PATTERNS = [
  { name: 'id', pattern: /^[A-Za-z]+[-_][0-9a-f]{24,}$/ },
];

const { positionals, values: args } = parseArgs({
  allowPositionals: true,
  options: {
    only: { type: 'string' },
    target: { type: 'string', default: 'rust' },
    'rust-bin': { type: 'string' },
    gate: { type: 'boolean', default: false },
    'keep-dirs': { type: 'boolean', default: false },
    scenarios: { type: 'string' },
  },
});
const mode = positionals[0];
if (mode !== 'record' && mode !== 'check') {
  console.error('usage: node parity/run.mjs record|check [--only name] [--target rust|node] [--rust-bin path] [--gate]');
  process.exit(2);
}

const [major, minor] = process.versions.node.split('.').map(Number);
if (major < 26 || (major === 26 && minor < 13)) {
  throw new Error(`parity harness needs Node.js >= 26.13 (the Floway server image runs 26.15.1); this is ${process.version}`);
}

const git = (cwd, ...gitArgs) => execFileSync('git', ['-C', cwd, ...gitArgs], { encoding: 'utf8' }).trim();
const exe = process.platform === 'win32' ? '.exe' : '';
const config = {
  nodeExe: process.execPath,
  flowayTsDir: flowayDir,
  migrationsDir,
  rustBin: resolve(args['rust-bin'] ?? join(repoRoot, `target/release/floway${exe}`)),
};

const loadScenarios = async () => {
  const dirs = [join(here, 'scenarios'), ...(args.scenarios ? [resolve(args.scenarios)] : [])];
  const scenarios = [];
  for (const dir of dirs) {
    if (!existsSync(dir)) continue;
    for (const file of readdirSync(dir).filter(f => f.endsWith('.mjs')).sort()) {
      const mod = await import(pathToFileURL(join(dir, file)).href);
      const list = Array.isArray(mod.default) ? mod.default : [mod.default];
      scenarios.push(...list);
    }
  }
  const names = new Set();
  for (const s of scenarios) {
    if (names.has(s.name)) throw new Error(`duplicate scenario name ${s.name}`);
    names.add(s.name);
  }
  return args.only ? scenarios.filter(s => s.name === args.only || s.name.startsWith(`${args.only}/`)) : scenarios;
};

const exportFiles = root => {
  const out = {};
  if (!existsSync(root)) return out;
  const walk = dir => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory()) walk(path);
      else out[relative(root, path).split('\\').join('/')] = readFileSync(path).toString('base64');
    }
  };
  walk(root);
  return out;
};

const writeFiles = (root, files) => {
  for (const [rel, b64] of Object.entries(files)) {
    const path = join(root, rel);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, Buffer.from(b64, 'base64'));
  }
};

// Gzip framing (mtime, OS byte, compression level) differs between zlib
// builds without any semantic difference, so compressed files compare by
// their decompressed content.
const fileFingerprint = b64 => {
  const bytes = Buffer.from(b64, 'base64');
  let content = bytes;
  if (bytes[0] === 0x1f && bytes[1] === 0x8b) {
    try { content = gunzipSync(bytes); } catch { content = bytes; }
  }
  return { bytes: content.length, sha256: createHash('sha256').update(content).digest('hex') };
};

const settle = ms => new Promise(resolve => setTimeout(resolve, ms));

const freshDir = name => {
  const dir = mkdtempSync(join(tmpdir(), `floway-parity-${name.replaceAll('/', '_')}-`));
  mkdirSync(join(dir, 'files'), { recursive: true });
  return dir;
};

/** Produces the seed state by running the scenario's seed against the Node target. */
const recordSeed = async scenario => {
  const dir = freshDir(`${scenario.name}-seed`);
  applyMigrations(join(dir, 'floway.db'), config.migrationsDir);
  const mock = await startMockUpstream({ port: MOCK_PORT, handler: req => scenario.upstream(req) });
  const target = await startTarget({ kind: 'node', dataDir: dir, port: TARGET_PORT, config });
  try {
    const ctx = { mockUrl: mock.url };
    await scenario.seed?.(adminClient(target.baseUrl, ADMIN_KEY), ctx);
    await settle(scenario.seedSettleMs ?? 1500);
  } finally {
    await target.stop();
    await mock.close();
  }
  const seed = { rows: exportRows(join(dir, 'floway.db')), files: exportFiles(join(dir, 'files')) };
  if (!args['keep-dirs']) rmSync(dir, { recursive: true, force: true });
  return seed;
};

/** Runs the scenario's steps on a target that starts from `seed`. */
const runScenario = async (scenario, kind, seed) => {
  const dir = freshDir(`${scenario.name}-${kind}`);
  applyMigrations(join(dir, 'floway.db'), config.migrationsDir);
  importRows(join(dir, 'floway.db'), seed.rows);
  writeFiles(join(dir, 'files'), seed.files);

  const mock = await startMockUpstream({ port: MOCK_PORT, handler: req => scenario.upstream(req) });
  const startedAt = Date.now();
  let target;
  const steps = [];
  let startup = [];
  try {
    target = await startTarget({ kind, dataDir: dir, port: TARGET_PORT, config });
    await settle(scenario.startSettleMs ?? 500);
    startup = mock.received.map(cleanUpstreamRequest);
    const stepList = typeof scenario.steps === 'function' ? scenario.steps({ mockUrl: mock.url }) : scenario.steps;
    const raw = [];
    for (const entry of stepList) {
      // A step may be built from earlier responses (e.g. to send back an
      // opaque blob), so round-trip compatibility is checked, not just shape.
      const step = typeof entry === 'function' ? entry({ responses: raw }) : entry;
      const before = mock.received.length;
      const response = await sendStep(target.baseUrl, step);
      raw.push(response);
      await settle(step.settleMs ?? scenario.stepSettleMs ?? 300);
      steps.push({ name: step.name, response, upstream: mock.received.slice(before).map(cleanUpstreamRequest) });
    }
  } finally {
    await target?.stop();
    await mock.close();
  }

  const ignored = new Set([...GLOBAL_IGNORED_TABLES, ...(scenario.ignoreTables ?? [])]);
  const db = Object.fromEntries(
    Object.entries(exportRows(join(dir, 'floway.db')))
      .filter(([table]) => !ignored.has(table))
      .map(([table, rows]) => [table, (kind === 'node' && NODE_TABLE_TRANSFORMS[table]?.(rows)) || rows])
      .map(([table, rows]) => [table, GLOBAL_TABLE_TRANSFORMS[table]?.(rows) ?? rows]),
  );
  const files = Object.fromEntries(Object.entries(exportFiles(join(dir, 'files'))).map(([k, v]) => [k, fileFingerprint(v)]));
  if (!args['keep-dirs']) rmSync(dir, { recursive: true, force: true });

  const { normalize } = createNormalizer({ now: startedAt, idPatterns: [...GLOBAL_ID_PATTERNS, ...(scenario.idPatterns ?? [])] });
  const volatile = pathMatcher([...GLOBAL_VOLATILE, ...(scenario.volatile ?? [])]);
  const result = normalize({ startup, steps, db, files }, volatile);
  // Row order within a table is an implementation detail of insertion order;
  // compare rows as a sorted multiset.
  for (const table of Object.keys(result.db)) {
    result.db[table] = result.db[table].map(row => JSON.stringify(row)).sort().map(row => JSON.parse(row));
  }
  return result;
};

// Transport-level request headers the gateway does not choose.
const UPSTREAM_TRANSPORT_HEADERS = new Set(['host', 'connection', 'content-length', 'transfer-encoding', 'keep-alive']);
const cleanUpstreamRequest = req => ({
  method: req.method,
  path: req.path,
  query: req.query,
  headers: Object.fromEntries(Object.entries(req.headers).filter(([k]) => !UPSTREAM_TRANSPORT_HEADERS.has(k)).sort(([a], [b]) => a.localeCompare(b))),
  body: req.body,
});

const goldenPath = name => join(goldenDir, `${name.replaceAll('/', '__')}.generated.json`);

const record = async scenarios => {
  const tsCommit = git(config.flowayTsDir, 'rev-parse', 'HEAD');
  if (tsCommit !== flowayCommit) {
    throw new Error(`FLOWAY_TS_DIR (${config.flowayTsDir}) is at ${tsCommit}, but FLOWAY_COMMIT is ${flowayCommit}; record from the pinned commit`);
  }
  mkdirSync(goldenDir, { recursive: true });
  for (const scenario of scenarios) {
    process.stdout.write(`record ${scenario.name} ... `);
    const seed = await recordSeed(scenario);
    const result = await runScenario(scenario, 'node', seed);
    const golden = { scenario: scenario.name, flowayCommit, mockPort: MOCK_PORT, seed, result };
    writeFileSync(goldenPath(scenario.name), `${JSON.stringify(golden, null, 1)}\n`);
    console.log('ok');
  }
};

const check = async scenarios => {
  const gated = new Set(
    existsSync(join(here, 'expected-pass.txt'))
      ? readFileSync(join(here, 'expected-pass.txt'), 'utf8').split('\n').map(l => l.trim()).filter(l => l && !l.startsWith('#'))
      : [],
  );
  const report = [];
  for (const scenario of scenarios) {
    const path = goldenPath(scenario.name);
    if (!existsSync(path)) {
      report.push({ name: scenario.name, status: 'no-golden' });
      console.log(`MISSING ${scenario.name} (no golden; run record)`);
      continue;
    }
    const golden = JSON.parse(readFileSync(path, 'utf8'));
    if (golden.flowayCommit !== flowayCommit) {
      report.push({ name: scenario.name, status: 'stale-golden' });
      console.log(`STALE   ${scenario.name} (golden from ${golden.flowayCommit.slice(0, 7)}, FLOWAY_COMMIT is ${flowayCommit.slice(0, 7)})`);
      continue;
    }
    let differences;
    try {
      let actual = await runScenario(scenario, args.target, golden.seed);
      if (args.target === 'rust') actual = JSON.parse(JSON.stringify(actual).replaceAll(...RUST_KINDS));
      differences = diff(golden.result, actual);
    } catch (error) {
      differences = [{ path: '/', expected: 'scenario to run', actual: String(error.stack ?? error) }];
    }
    const status = differences.length === 0 ? 'pass' : 'fail';
    report.push({ name: scenario.name, status, gated: gated.has(scenario.name), differences });
    console.log(`${status === 'pass' ? 'PASS' : 'FAIL'}    ${scenario.name}${gated.has(scenario.name) ? ' [gated]' : ''}`);
    for (const d of differences.slice(0, 8)) {
      console.log(`        ${d.path}\n          expected: ${JSON.stringify(d.expected)?.slice(0, 300)}\n          actual:   ${JSON.stringify(d.actual)?.slice(0, 300)}`);
    }
    if (differences.length > 8) console.log(`        … ${differences.length - 8} more`);
  }
  const outDir = join(here, 'out');
  mkdirSync(outDir, { recursive: true });
  writeFileSync(join(outDir, `report-${args.target}.json`), `${JSON.stringify(report, null, 1)}\n`);
  const passed = report.filter(r => r.status === 'pass').length;
  console.log(`\n${passed}/${report.length} scenarios match (${args.target}); report: ${relative(process.cwd(), join(outDir, `report-${args.target}.json`))}`);
  const failing = report.filter(r => r.status !== 'pass' && (!args.gate || gated.has(r.name)));
  for (const name of gated) {
    if (!report.some(r => r.name === name) && !args.only) {
      console.log(`gated scenario ${name} does not exist`);
      process.exitCode = 1;
    }
  }
  if (failing.length > 0) process.exitCode = 1;
};

const scenarios = await loadScenarios();
if (scenarios.length === 0) throw new Error('no scenarios selected');
if (mode === 'record') await record(scenarios);
else await check(scenarios);
