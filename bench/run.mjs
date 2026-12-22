#!/usr/bin/env node
// Node target vs Rust binary under identical load on identical data.
//
//   node bench/run.mjs [--targets direct,node,rust] [--rust-bin path] [--rust-args "serve"]
//
// Each (target, profile) pair runs on a fresh process and a fresh copy of the
// same seeded data directory, so peak memory and CPU belong to that profile.

import { spawn } from 'node:child_process';
import { cpSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { execFile, execFileSync } from 'node:child_process';
import { DatabaseSync } from 'node:sqlite';

import { applyMigrations } from '../parity/lib/db.mjs';
import { adminClient } from '../parity/lib/fixtures.mjs';
import { ADMIN_KEY, startTarget } from '../parity/lib/targets.mjs';
import { processStats } from './proc-stats.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '..');
const MOCK_PORT = 18899;
const TARGET_PORT = 18890;
const KEY = 'sk-bench-key';

const { values: a } = parseArgs({
  options: {
    targets: { type: 'string', default: 'direct,node-bundled,rust' },
    'rust-bin': { type: 'string', default: join(repoRoot, 'target/release/floway.exe') },
    'rust-args': { type: 'string', default: 'serve' },
    profiles: { type: 'string' },
    // Fraction of each profile's requests to send.
    scale: { type: 'string', default: '1' },
  },
});

const PROFILES = [
  { name: 'one-client', model: 'bench-20x0', concurrency: 1, requests: 300, stream: true },
  { name: 'short-nonstream', model: 'bench-20x0', concurrency: 32, requests: 3000, stream: false },
  { name: 'short-stream', model: 'bench-20x0', concurrency: 32, requests: 3000, stream: true },
  { name: 'long-streams-500', model: 'bench-50x40', concurrency: 500, requests: 2000, stream: true },
].filter(p => !a.profiles || a.profiles.split(',').includes(p.name))
  .map(p => ({ ...p, requests: Math.round(p.requests * Number(a.scale)) }));

const config = {
  nodeExe: process.execPath,
  flowayTsDir: resolve(process.env.FLOWAY_TS_DIR ?? join(repoRoot, 'floway')),
  migrationsDir: join(repoRoot, 'floway/gateway/repo/migrations'),
  rustBin: resolve(a['rust-bin']),
  rustArgs: a['rust-args'].split(' ').filter(Boolean),
  production: true,
  // Bench-only: SQL run right after the targets open SQLite (journal mode, synchronous level).
  extraEnv: process.env.BENCH_SQLITE_PRAGMAS ? { BENCH_SQLITE_PRAGMAS: process.env.BENCH_SQLITE_PRAGMAS } : {},
};

const settle = ms => new Promise(r => setTimeout(r, ms));

const startMock = async () => {
  const child = spawn(process.execPath, [join(here, 'mock-upstream.mjs'), String(MOCK_PORT)], { stdio: ['ignore', 'pipe', 'inherit'] });
  await new Promise(r => child.stdout.once('data', r));
  return child;
};

const load = (url, profile, pid, label) => {
  const args = [join(here, 'load.mjs'), '--url', url, '--model', profile.model, '--concurrency', String(profile.concurrency), '--requests', String(profile.requests), '--key', KEY, '--label', label];
  if (profile.stream) args.push('--stream');
  if (pid) args.push('--pid', String(pid));
  // Asynchronous on purpose: a synchronous child would stop this process from
  // draining the target's stdout/stderr pipes, and a full pipe stalls the target.
  return new Promise((resolve, reject) => {
    execFile(process.execPath, args, { encoding: 'utf8', maxBuffer: 1 << 20 }, (error, stdout, stderr) => {
      if (error) return reject(new Error(`load failed: ${stderr || error.message}`));
      resolve(JSON.parse(stdout.trim().split('\n').at(-1)));
    });
  });
};

const workingSetMB = pid => processStats(pid).ws / 2 ** 20;

const seedTemplate = async () => {
  const dir = mkdtempSync(join(tmpdir(), 'floway-bench-seed-'));
  applyMigrations(join(dir, 'floway.db'), config.migrationsDir);
  // The bundled entry needs only production dependencies, so it also seeds on Linux.
  const target = await startTarget({ kind: 'node-bundled', dataDir: dir, port: TARGET_PORT, config });
  try {
    const admin = adminClient(target.baseUrl, ADMIN_KEY);
    await admin.post('/api/upstreams', {
      kind: 'custom', name: 'Bench mock', hue: 210,
      config: { baseUrl: `http://127.0.0.1:${MOCK_PORT}`, apiKey: 'sk-upstream', endpoints: { openaiChatCompletions: {} }, ingressHeadersRules: [], modelsFetch: { enabled: true, authStyle: 'bearer', endpoint: '/v1/models' } },
      option_overrides: {}, proxy_fallback_list: [],
    });
    await admin.post('/api/keys', { name: 'bench', key_source: 'custom', custom_key: KEY });
    await settle(1500);
  } finally {
    await target.stop();
  }
  return dir;
};

const mock = await startMock();
const results = [];
try {
  const template = a.targets.split(',').some(t => t !== 'direct') ? await seedTemplate() : null;
  for (const kind of a.targets.split(',')) {
    for (const profile of PROFILES) {
      if (kind === 'direct') {
        results.push({ target: 'direct', profile: profile.name, ...(await load(`http://127.0.0.1:${MOCK_PORT}`, profile, null, 'direct')) });
        console.error(JSON.stringify(results.at(-1)));
        continue;
      }
      const dir = mkdtempSync(join(tmpdir(), `floway-bench-${kind}-`));
      cpSync(template, dir, { recursive: true });
      const target = await startTarget({ kind, dataDir: dir, port: TARGET_PORT, config });
      try {
        await settle(1000);
        const startupMB = workingSetMB(target.pid);
        console.error(`[bench] ${kind} ${profile.name} warmup`);
        await load(target.baseUrl, { ...profile, requests: 200, concurrency: Math.min(profile.concurrency, 32) }, null, 'warmup');
        await settle(500);
        const idleMB = workingSetMB(target.pid);
        console.error(`[bench] ${kind} ${profile.name} measure`);
        const r = await load(target.baseUrl, profile, target.pid, kind);
        await settle(1500);
        // Every measured request must have been recorded, or the comparison is unfair.
        const db = new DatabaseSync(join(dir, 'floway.db'), { readOnly: true, timeout: 120_000 });
        const recorded = {
          requestLogs: Number(db.prepare('SELECT count(*) AS n FROM request_logs').get().n),
          usageRequests: Number(db.prepare('SELECT coalesce(sum(requests), 0) AS n FROM usage_requests').get().n),
          perfRequests: Number(db.prepare('SELECT coalesce(sum(requests), 0) AS n FROM performance_summary').get().n),
        };
        db.close();
        results.push({ target: kind, profile: profile.name, startupMB: +startupMB.toFixed(1), idleAfterWarmupMB: +idleMB.toFixed(1), ...r, recorded });
        console.error(JSON.stringify(results.at(-1)));
      } finally {
        await target.stop();
        rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
      }
    }
  }
  if (template) rmSync(template, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
} finally {
  mock.kill();
}
console.log(JSON.stringify(results, null, 1));
