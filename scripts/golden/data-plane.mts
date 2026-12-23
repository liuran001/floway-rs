// Generates crates/gateway/data-plane/tests/<suite>.generated.json: requests of
// clients, the answers of a scripted upstream, and what the data plane of the
// TypeScript server makes of them and writes down.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/data-plane.mts <suite> [requests] [seed] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { connected, generation } from './data-plane/chat.mts';
import { audio, decision, rerank } from './data-plane/dialects.mts';
import { dumps } from './data-plane/dumps.mts';
import { createHarness, type Suite } from './data-plane/harness.mts';
import { images } from './data-plane/images.mts';
import { models } from './data-plane/models.mts';
import { search } from './data-plane/search.mts';
import { text } from './data-plane/text.mts';
import { connectedVendor, vendor, vendors } from './data-plane/vendors.mts';
import { reseed } from './translate/random.mts';
import { repoRoot } from './translate/setup.mts';

const SUITES: Record<string, Suite> = { text, models, search, images, audio, rerank, decision, chat: generation('openaiChatCompletions'), messages: generation('anthropicMessages'), gemini: generation('geminiGenerateContent'), responses: generation('openaiResponses'), websocket: connected(), ...Object.fromEntries(vendors.flatMap(name => [[name, vendor(name)], [`${name}-websocket`, connectedVendor(name)]])) };

const [name = '', count = '200', seed = '7', file = join(repoRoot, `crates/gateway/data-plane/tests/${name}.generated.json`)] = process.argv.slice(2);
const { FLOWAY_DUMPS } = process.env;
if (name === 'dumps' && (FLOWAY_DUMPS === undefined || process.argv[5] === undefined)) throw new Error('dumps are private: name their file in FLOWAY_DUMPS, and a file for the vectors');
const suite = name === 'dumps' ? dumps(FLOWAY_DUMPS!) : SUITES[name];
if (suite === undefined) throw new Error(`no such suite: ${name}; there are ${Object.keys(SUITES).join(', ')}`);
reseed(Number(seed));
const { setup, run, close } = await createHarness(suite);
const cases = [];
const statuses: Record<string, number> = {};
for (let at = 0; at < Number(count); at++) {
  const made = await run();
  cases.push(made);
  statuses[made.response.status] = (statuses[made.response.status] ?? 0) + 1;
}
close();
const json = `{${suite.digests ? '"digests":true,\n' : ''}${suite.registrations ? '"vendors":true,\n' : ''}"setup":${JSON.stringify(setup)},\n"cases":[\n${cases.map(made => JSON.stringify(made)).join(',\n')}\n]}\n`;
writeFileSync(file, json);
console.log(`wrote ${cases.length} requests to ${file} (${json.length} bytes)`, statuses);
