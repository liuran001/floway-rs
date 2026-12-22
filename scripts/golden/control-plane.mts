// Generates crates/gateway/app/tests/control_plane/<suite>.generated.json:
// requests of the dashboard, what the TypeScript server answers them, whom it
// asks for that and which rows of the database change.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/control-plane.mts <suite> [requests] [seed] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { createHarness, type Suite } from './control-plane/harness.mts';
import { monitoring } from './control-plane/monitoring.mts';
import { people, signIn } from './control-plane/people.mts';
import { proxies } from './control-plane/proxies.mts';
import { oauth, settings } from './control-plane/settings.mts';
import { reseed } from './translate/random.mts';
import { repoRoot } from './translate/setup.mts';

const { log } = console;
const SUITES: Record<string, Suite> = { 'sign-in': signIn, people, settings, oauth, proxies, monitoring };
const [name = '', count = '120', seed = '7', file = join(repoRoot, `crates/gateway/app/tests/control_plane/${name}.generated.json`)] = process.argv.slice(2);
const suite = SUITES[name];
if (suite === undefined) throw new Error(`no such suite: ${name}; there are ${Object.keys(SUITES).join(', ')}`);
reseed(Number(seed));
const { setup, tables, run, close } = await createHarness(suite);
const cases = [];
const statuses: Record<string, number> = {};
for (let at = 0; at < Number(count); at++) {
  const made = await run();
  cases.push(made);
  statuses[made.response.status] = (statuses[made.response.status] ?? 0) + 1;
}
close();
const json = `{"setup":${JSON.stringify(setup)},\n"tables":${JSON.stringify(tables)},\n"cases":[\n${cases.map(made => JSON.stringify(made)).join(',\n')}\n]}\n`;
writeFileSync(file, json);
log(`wrote ${cases.length} requests to ${file} (${json.length} bytes)`, statuses);
process.exit(0);
