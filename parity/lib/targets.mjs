// Launches a Floway server (the TypeScript Node target or the Rust binary)
// on a prepared data directory and stops it again.

import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { join } from 'node:path';

export const ADMIN_KEY = 'parity-admin';

// Only what a process needs to start; nothing from the operator's shell may
// change gateway behavior between a recording and a check.
const baseEnv = () => {
  const keep = ['PATH', 'Path', 'SystemRoot', 'SYSTEMROOT', 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'COMSPEC', 'PATHEXT', 'WINDIR'];
  return Object.fromEntries(keep.filter(k => process.env[k] !== undefined).map(k => [k, process.env[k]]));
};

const waitForListening = (child, logs, timeoutMs) => new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error(`target did not report listening within ${timeoutMs} ms\n${logs.join('')}`)), timeoutMs);
  const onData = chunk => {
    logs.push(chunk.toString());
    if (/listening on http:\/\/localhost:\d+/.test(logs.join(''))) {
      clearTimeout(timer);
      resolve();
    }
  };
  child.stdout.on('data', onData);
  child.stderr.on('data', chunk => logs.push(chunk.toString()));
  child.once('exit', code => {
    clearTimeout(timer);
    reject(new Error(`target exited with ${code} before listening\n${logs.join('')}`));
  });
});

/**
 * @param {object} options
 * @param {'node' | 'rust'} options.kind
 * @param {string} options.dataDir     holds floway.db and files/
 * @param {number} options.port
 * @param {object} options.config      parity config (see config.mjs)
 */
export const startTarget = async ({ kind, dataDir, port, config }) => {
  const env = {
    ...baseEnv(),
    FLOWAY_DB_PATH: join(dataDir, 'floway.db'),
    FLOWAY_FILES_DIR: join(dataDir, 'files'),
    PORT: String(port),
    HOST: '127.0.0.1',
    ADMIN_KEY,
    RUNTIME_LOCATION: 'LOCAL',
    ...config.extraEnv,
  };
  let command;
  let args;
  let cwd;
  if (kind === 'node' || kind === 'node-bundled') {
    cwd = join(config.flowayTsDir, 'platforms/node');
    command = config.nodeExe;
    // `node-bundled` runs dist/entry.mjs exactly as the server image does
    // (`pnpm --filter @floway-dev/platform-node run build` first).
    args = kind === 'node-bundled' ? [join(cwd, 'dist/entry.mjs')] : [join(cwd, 'node_modules/tsx/dist/cli.mjs'), 'entry.ts'];
    env.FLOWAY_MIGRATIONS_DIR = config.migrationsDir;
    if (config.production) env.NODE_ENV = 'production';
  } else {
    // For a check or a benchmark of the binary's own journal mode.
    env.FLOWAY_SQLITE_JOURNAL_MODE = process.env.FLOWAY_SQLITE_JOURNAL_MODE ?? '';
    if (config.production) env.NODE_ENV = 'production';
    if (!existsSync(config.rustBin)) throw new Error(`Rust binary not found at ${config.rustBin}; build it or pass --rust-bin`);
    cwd = dataDir;
    command = config.rustBin;
    args = config.rustArgs ?? ['serve'];
  }
  const child = spawn(command, args, { cwd, env, stdio: ['ignore', 'pipe', 'pipe'] });
  const logs = [];
  await waitForListening(child, logs, 60_000);
  return {
    kind,
    pid: child.pid,
    baseUrl: `http://127.0.0.1:${port}`,
    logs,
    stop: () => new Promise(resolve => {
      if (child.exitCode !== null) return resolve();
      child.once('exit', () => resolve());
      child.kill();
    }),
  };
};
