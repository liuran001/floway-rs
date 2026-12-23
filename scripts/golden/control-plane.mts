// Generates crates/gateway/app/tests/control_plane/<suite>.generated.json:
// requests of the dashboard, what the TypeScript server answers them, whom it
// asks for that and which rows of the database change.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/control-plane.mts <suite> [requests] [seed] [file]

import { createHash } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { createHarness, type Suite } from './control-plane/harness.mts';
import { monitoring } from './control-plane/monitoring.mts';
import { people, signIn } from './control-plane/people.mts';
import { proxies } from './control-plane/proxies.mts';
import { oauth, settings } from './control-plane/settings.mts';
import { tools } from './control-plane/tools.mts';
import { transfer } from './control-plane/transfer.mts';
import { actions, upstreams } from './control-plane/upstreams.mts';
import { reseed } from './translate/random.mts';
import { repoRoot } from './translate/setup.mts';

const { log } = console;
const SUITES: Record<string, Suite> = { 'sign-in': signIn, people, settings, oauth, proxies, monitoring, tools, upstreams, 'upstream-actions': actions, transfer };
const [name = '', count = '120', seed = '7', file = join(repoRoot, `crates/gateway/app/tests/control_plane/${name}.generated.json`)] = process.argv.slice(2);
const suite = SUITES[name];
if (suite === undefined) throw new Error(`no such suite: ${name}; there are ${Object.keys(SUITES).join(', ')}`);
reseed(Number(seed));
const { setup, files, tables, run, close } = await createHarness(suite);
// The members of what is told of an upstream are in the order of each implementation.
const sorted = (value: any): any => Array.isArray(value) ? value.map(sorted) : value === null || typeof value !== 'object' ? value : Object.fromEntries(Object.keys(value).sort().map(key => [key, sorted(value[key])]));
const cases = [];
const statuses: Record<string, number> = {};
for (let at = 0; at < Number(count); at++) {
  const made = await run();
  // The files in the repository name long bodies by their hash.
  if (process.argv[5] === undefined && made.response.body.length > 30_000) {
    const body = Buffer.from(made.response.body, 'base64');
    const told = /^\/api\/(upstreams|export)/.test(made.request.path) ? JSON.stringify(sorted(JSON.parse(body.toString()))) : body;
    made.response.body = `sha256:${createHash('sha256').update(told).digest('hex')}`;
  }
  cases.push(made);
  statuses[made.response.status] = (statuses[made.response.status] ?? 0) + 1;
}
close();
const json = `{"setup":${JSON.stringify(setup)},\n"files":${JSON.stringify(files)},\n"tables":${JSON.stringify(tables)},\n"cases":[\n${cases.map(made => JSON.stringify(made)).join(',\n')}\n]}\n`;
writeFileSync(file, json);
log(`wrote ${cases.length} requests to ${file} (${json.length} bytes)`, statuses);
process.exit(0);
