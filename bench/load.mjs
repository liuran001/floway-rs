// Closed-loop load generator for the chat completions path.
// Usage: node bench/load.mjs --url http://127.0.0.1:18790 --model bench-20x0
//          --concurrency 32 --requests 3000 [--stream] [--key sk-...] [--pid <gateway pid>]
// Prints one JSON line: latency percentiles, throughput, and (with --pid) the
// gateway process's CPU time spent during the run and its peak working set.

import { parseArgs } from 'node:util';

import { processStats as statsOf } from './proc-stats.mjs';

const { values: a } = parseArgs({
  options: {
    url: { type: 'string' },
    model: { type: 'string', default: 'bench-20x0' },
    concurrency: { type: 'string', default: '32' },
    requests: { type: 'string', default: '1000' },
    stream: { type: 'boolean', default: false },
    key: { type: 'string', default: 'sk-bench-key' },
    pid: { type: 'string' },
    label: { type: 'string', default: '' },
  },
});

const processStats = pid => (pid ? statsOf(pid) : null);

const percentile = (sorted, p) => sorted[Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))];

const one = async () => {
  const started = performance.now();
  const res = await fetch(`${a.url}/v1/chat/completions`, {
    method: 'POST',
    headers: { authorization: `Bearer ${a.key}`, 'content-type': 'application/json' },
    body: JSON.stringify({ model: a.model, stream: a.stream, messages: [{ role: 'user', content: 'Benchmark prompt with a few words in it.' }] }),
  });
  let ttft = null;
  const reader = res.body.getReader();
  let bytes = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    if (ttft === null) ttft = performance.now() - started;
    bytes += value.byteLength;
  }
  if (res.status !== 200) throw new Error(`status ${res.status}`);
  return { total: performance.now() - started, ttft, bytes };
};

const before = processStats(a.pid);
const total = Number(a.requests);
let next = 0;
const results = [];
let errors = 0;
let firstError;
const t0 = performance.now();
await Promise.all(Array.from({ length: Number(a.concurrency) }, async () => {
  while (next < total) {
    next++;
    try { results.push(await one()); } catch (error) { errors++; firstError ??= String(error); }
  }
}));
const wall = performance.now() - t0;
const after = processStats(a.pid);

const totals = results.map(r => r.total).sort((x, y) => x - y);
const ttfts = results.map(r => r.ttft).sort((x, y) => x - y);
console.log(JSON.stringify({
  label: a.label,
  model: a.model,
  stream: a.stream,
  concurrency: Number(a.concurrency),
  ok: results.length,
  errors,
  firstError,
  rps: +(results.length / (wall / 1000)).toFixed(1),
  p50: +percentile(totals, 50).toFixed(1),
  p99: +percentile(totals, 99).toFixed(1),
  ttftP50: +percentile(ttfts, 50).toFixed(1),
  ttftP99: +percentile(ttfts, 99).toFixed(1),
  ...(before && after ? {
    gatewayCpuMs: Math.round(after.cpuMs - before.cpuMs),
    cpuMsPerRequest: +((after.cpuMs - before.cpuMs) / Math.max(1, results.length)).toFixed(3),
    workingSetMB: +(after.ws / 2 ** 20).toFixed(1),
    peakWorkingSetMB: +(after.peak / 2 ** 20).toFixed(1),
  } : {}),
}));
