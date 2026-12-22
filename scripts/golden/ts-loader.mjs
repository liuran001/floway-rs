// `node --import ./scripts/golden/ts-loader.mjs <script>.mts`: compiles
// Floway's TypeScript with the esbuild in the Floway checkout, for sources
// Node's type stripping rejects (parameter properties, enums). Needs
// FLOWAY_TS_DIR.
import { readdirSync, readFileSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { departed } from './departures.mjs';

const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const pnpmDir = join(tsDir, 'node_modules/.pnpm');
const entry = readdirSync(pnpmDir).find(name => name.startsWith('esbuild@'));
if (!entry) throw new Error(`no esbuild under ${pnpmDir}`);
const esbuild = createRequire(join(tsDir, 'package.json'))(join(pnpmDir, entry, 'node_modules/esbuild'));

registerHooks({
  load(url, context, nextLoad) {
    if (!url.startsWith('file:') || !/\.(c|m)?ts$/.test(url) || url.includes('/node_modules/')) return nextLoad(url, context);
    const path = fileURLToPath(url);
    const { code } = esbuild.transformSync(departed(path, readFileSync(path, 'utf8')), { loader: 'ts', format: 'esm', target: 'esnext', sourcefile: path });
    return { format: 'module', source: code, shortCircuit: true };
  },
});
