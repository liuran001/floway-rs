// The stored Responses items of a growing conversation: every turn looks all
// earlier items up, stores five more and refreshes the earlier ones. Writes
// the items for crates/gateway/repo/examples/responses_store.rs to read.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs bench/micro/responses-store.mts <dir>
//   cargo run --release -p floway-gateway-repo --example responses_store -- <dir>

import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const TURNS = 20;
const PER_TURN = 5;
const RUNS = 5;

const dir = process.argv[2]!;
mkdirSync(dir, { recursive: true });
const tsDir = process.env.FLOWAY_TS_DIR!;
const load = (path: string) => import(pathToFileURL(join(tsDir, path)).href);

let seed = 1;
const next = () => (seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0) >>> 16;
const words = (n: number) => {
  let text = '';
  while (text.length < n) text += `${(next() % 4000).toString(36)}${next() % 12 === 0 ? '\n' : ' '}`;
  return text;
};
const base64 = (n: number) => Buffer.from(Uint8Array.from({ length: n }, () => next() & 0xff)).toString('base64');
const contents = Array.from({ length: TURNS * PER_TURN }, (_, i) => {
  if (i % 25 === 0) return { type: 'message', role: 'user', content: [{ type: 'input_text', text: words(300) }, { type: 'input_image', image_url: `data:image/png;base64,${base64(220_000)}` }] };
  if (i % 4 === 0) return { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: words(2000), annotations: [] }] };
  if (i % 4 === 1) return { type: 'function_call', call_id: `call_${i}`, name: 'shell', arguments: JSON.stringify({ command: words(400) }) };
  if (i % 4 === 2) return { type: 'function_call_output', call_id: `call_${i - 1}`, output: words(i % 8 === 2 ? 40_000 : 6000) };
  return { type: 'reasoning', summary: [], encrypted_content: base64(3000) };
});
const text = JSON.stringify(contents);
writeFileSync(join(dir, 'items.json'), text);

const { createNodeSqliteDatabase } = await load('platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await load('platforms/node/src/migrate.ts');
const { FsFileStore } = await load('platforms/node/src/fs-file-store.ts');
const { SqlRepo } = await load('gateway/repo/src/sql.ts');
const { parseJSONWithRawNumbers, encodeJsonBody } = await load('libs/json/shared/src/index.ts');

const median = (values: number[]) => values.toSorted((a, b) => a - b)[values.length >> 1]!;
const conversation: number[] = [];
const cpu: number[] = [];
for (let run = 0; run < RUNS; run++) {
  const root = mkdtempSync(join(dir, 'node-'));
  const db = createNodeSqliteDatabase(join(root, 'db.sqlite'));
  await applyMigrations(db, join(tsDir, 'gateway/repo/migrations'));
  await db.exec(`INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret) VALUES ('k', 1, 'k', 'sk', '2026', '${'01'.repeat(32)}')`);
  const repo = new SqlRepo(db, new FsFileStore(join(root, 'files')));
  const items = contents.map((item, i) => ({ id: `item_${i}`, apiKeyId: 'k', payload: { item }, itemHash: `h${i}`, refreshedAt: 0 }));
  const before = process.cpuUsage();
  const start = performance.now();
  for (let turn = 0; turn < TURNS; turn++) {
    const ids = items.slice(0, turn * PER_TURN).map(item => item.id);
    const earlier = await repo.openaiResponsesItems.lookupMany('k', ids, 0);
    await repo.openaiResponsesItems.insertMany(items.slice(ids.length, ids.length + PER_TURN), 0);
    await repo.openaiResponsesItems.refreshMany(earlier, 0, 0);
  }
  conversation.push(performance.now() - start);
  const used = process.cpuUsage(before);
  cpu.push((used.user + used.system) / 1000);
}
console.log(`node conversation: ${median(conversation).toFixed(1)} ms, CPU ${median(cpu).toFixed(1)} ms`);

const parse: number[] = [];
const write: number[] = [];
for (let run = 0; run < 30; run++) {
  const start = performance.now();
  const value = parseJSONWithRawNumbers(text);
  const middle = performance.now();
  encodeJsonBody(value);
  parse.push(middle - start);
  write.push(performance.now() - middle);
}
console.log(`node JSON (${(text.length / 1e6).toFixed(2)} MB): parse ${median(parse).toFixed(2)} ms, write ${median(write).toFixed(2)} ms`);
