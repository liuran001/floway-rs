#!/usr/bin/env node
// Opens every page of the dashboard in a real browser, once served by the
// TypeScript server and once by the Rust binary, over copies of one database,
// and compares what the pages say. Both serve the same dashboard bundle
// (`web/dist`), so a difference comes from the server.
//
//   node parity/pages.mjs [--rust-bin path] [--only part-of-a-path] [--shots dir] [--serve] [--lang zh-CN]
//
// `--serve` leaves both servers running for looking around by hand.
// BROWSER names a Chromium; by default Edge or Chrome is looked for.

import { spawn } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { applyMigrations } from './lib/db.mjs';
import { adminClient, bearer, chatCompletionStream, createApiKey, createCustomUpstream, modelList } from './lib/fixtures.mjs';
import { startMockUpstream } from './lib/mock-upstream.mjs';
import { ADMIN_KEY, startTarget } from './lib/targets.mjs';
import { flowayDir, migrationsDir } from '../scripts/floway.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const { values: args } = parseArgs({
  options: {
    'rust-bin': { type: 'string', default: join(repoRoot, `target/release/floway${process.platform === 'win32' ? '.exe' : ''}`) },
    only: { type: 'string' },
    shots: { type: 'string' },
    serve: { type: 'boolean', default: false },
    lang: { type: 'string', default: 'en-US' },
  },
});
const bundle = join(repoRoot, 'web/dist/client');
const config = {
  nodeExe: process.execPath,
  flowayTsDir: flowayDir,
  migrationsDir,
  rustBin: resolve(args['rust-bin']),
  production: true,
};
const sleep = ms => new Promise(done => setTimeout(done, ms));
const work = mkdtempSync(join(tmpdir(), 'floway-pages-'));
const [NODE_PORT, RUST_PORT, MOCK_PORT] = [18941, 18942, 18943];

// --- What the pages show -----------------------------------------------------

const MODELS = ['mock-model', 'mock-model-mini', 'mock-embedding'];
const mock = await startMockUpstream({
  port: MOCK_PORT,
  handler: req => {
    if (req.path === '/v1/models') return modelList(...MODELS);
    if (JSON.stringify(req.body)?.includes('fail please')) return { status: 429, headers: { 'retry-after': '7' }, json: { error: { message: 'Slow down.', type: 'rate_limit' } } };
    if (req.path === '/v1/chat/completions') {
      return chatCompletionStream({ model: req.body.model, text: 'Hello **from** the mock.', usage: { prompt_tokens: 1234, completion_tokens: 56, total_tokens: 1290 } });
    }
    return undefined;
  },
});

const seed = async dir => {
  applyMigrations(join(dir, 'floway.db'), config.migrationsDir);
  const target = await startTarget({ kind: 'node-bundled', dataDir: dir, port: NODE_PORT, config });
  const ids = {};
  try {
    const admin = adminClient(target.baseUrl, ADMIN_KEY);
    const custom = await createCustomUpstream(admin, mock.url, { config: { ingressHeadersRules: [{ key: 'x-team', value: 'floway' }] } });
    ids.upstream = custom.id ?? custom.upstream?.id;
    await admin.post('/api/upstreams', { kind: 'azure', name: 'Of azure', hue: 40, config: { endpoint: 'https://parity.openai.azure.com', apiKey: 'key' }, enabled: false, manual_models: [{ upstreamModelId: 'own', kind: 'generation', publicModelId: 'azure-own', endpoints: { openaiChatCompletions: {} }, pricing: { entries: [{ rates: { input_tokens: '1.5', output_tokens: '12' } }] } }], option_overrides: {}, proxy_fallback_list: [] });
    await admin.post('/api/upstreams', { kind: 'ollama', name: 'Of ollama', hue: 80, config: { baseUrl: mock.url, apiKey: 'key', cloudUsage: false }, option_overrides: {}, proxy_fallback_list: [], enabled: false });
    await admin.post('/api/users', { username: 'alice', password: 'pw', isAdmin: false });
    await admin.post('/api/users', { username: 'bob', password: 'pw', isAdmin: true, enabled: false });
    const { users } = { users: (await admin.get('/api/users')) };
    const list = Array.isArray(users) ? users : users.users;
    const alice = list.find(user => user.username === 'alice').id;
    await admin.post('/api/groups', { name: 'Team', hue: 200, memberIds: [alice] });
    await admin.post('/api/access-records', { principal: { kind: 'user', id: alice }, scope: { kind: 'upstream', upstreamId: ids.upstream }, sortOrder: 0, values: { 'Upstream.View': true, 'Upstream.Edit': 'models' } });
    await admin.post('/api/proxies', { name: 'Plain', url: 'http://proxy.example:8080' });
    await admin.post('/api/proxies', { name: 'Socks', url: 'socks5://someone:secret@proxy.example:1080', dial_timeout_seconds: 5 });
    await admin.post('/api/aliases', { name: 'smart', kind: 'generation', selection: 'first-available', display_name: 'Smart', visible_in_models_list: true, targets: [{ target_model_id: MODELS[0], rules: { verbosity: 'low' } }, { target_model_id: MODELS[1], rules: {} }], announced_metadata: null });
    await admin.put('/api/site-settings/request-logs', { enabled: true, retention_days: 30, record_ip: true, user_max_range_days: 30, user_export_enabled: true });
    const key = await createApiKey(admin, { dump_retention_seconds: 86_400 });
    ids.key = key.id ?? key.key?.id;
    await createApiKey(admin, { name: 'second', custom_key: 'sk-parity-second' });
    const ask = async (model, content, more = {}) => {
      const response = await fetch(`${target.baseUrl}/v1/chat/completions`, { method: 'POST', headers: { ...bearer(), 'content-type': 'application/json' }, body: JSON.stringify({ model, messages: [{ role: 'user', content }], ...more }) });
      await response.arrayBuffer();
    };
    for (let i = 0; i < 12; i++) await ask(MODELS[i % 2], `question ${i}`, { stream: i % 3 > 0 });
    await ask(MODELS[0], 'fail please');
    await ask('no-such-model', 'hello');
    await sleep(1500);
    ids.backup = join(work, 'backup.json');
    writeFileSync(ids.backup, JSON.stringify(await admin.get('/api/export?include_performance=1')));
  } finally {
    await target.stop();
  }
  const db = new DatabaseSync(join(dir, 'floway.db'));
  // An upstream of a kind that is not served any more.
  const columns = db.prepare('PRAGMA table_info(upstreams)').all().map(({ name }) => `"${name}"`);
  const values = columns.map(name => ({ '"id"': "'up-gone'", '"kind"': "'gone-plugin'", '"name"': "'Of gone-plugin'", '"config_json"': "'{\"own\":1}'", '"sort_order"': '99' })[name] ?? name);
  db.exec(`INSERT INTO upstreams (${columns.join(', ')}) SELECT ${values.join(', ')} FROM upstreams WHERE id = '${ids.upstream}'`);
  // The same requests, spread over the last days.
  const logs = db.prepare('PRAGMA table_info(request_logs)').all().map(({ name }) => `"${name}"`);
  for (let day = 1; day < 9; day++) {
    const copy = logs.map(name => name === '"id"' ? `substr(id, 1, 20) || printf('%06d', ${day})` : ['"started_at"', '"created_at"'].includes(name) ? `${name} - ${day * 50_000_000}` : name === '"has_dump"' ? '0' : name);
    db.exec(`INSERT INTO request_logs (${logs.join(', ')}) SELECT ${copy.join(', ')} FROM request_logs WHERE id NOT LIKE '%00000_'`);
  }
  ids.log = db.prepare("SELECT id FROM request_logs WHERE has_dump = 1 AND status = 200 ORDER BY id DESC").get().id;
  ids.failed = db.prepare("SELECT id FROM request_logs WHERE has_dump = 1 AND status = 429").get().id;
  db.close();
  return ids;
};

// --- The browser -------------------------------------------------------------

const openBrowser = async () => {
  const known = [process.env.BROWSER, 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe', 'C:/Program Files/Google/Chrome/Application/chrome.exe', '/usr/bin/chromium', '/usr/bin/google-chrome'];
  const path = known.find(path => path && existsSync(path));
  if (!path) throw new Error('no browser found; set BROWSER');
  const profile = join(work, 'profile');
  const child = spawn(path, ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run', '--disable-extensions', `--lang=${args.lang}`, `--accept-lang=${args.lang}`, '--window-size=1440,1000', 'about:blank'], { stdio: 'ignore' });
  const portFile = join(profile, 'DevToolsActivePort');
  for (let i = 0; !existsSync(portFile) || !readFileSync(portFile, 'utf8').includes('\n'); i++) {
    if (i > 100) throw new Error('the browser did not start');
    await sleep(100);
  }
  const [port, endpoint] = readFileSync(portFile, 'utf8').split('\n');
  const socket = new WebSocket(`ws://127.0.0.1:${port}${endpoint.trim()}`);
  await new Promise((done, fail) => { socket.onopen = done; socket.onerror = fail; });
  const [waiting, listeners] = [new Map(), new Map()];
  let last = 0;
  socket.onmessage = ({ data }) => {
    const { id, result, error, method, params, sessionId } = JSON.parse(data);
    if (id === undefined) return listeners.get(sessionId)?.(method, params);
    const { done, fail } = waiting.get(id);
    waiting.delete(id);
    if (error) fail(new Error(error.message)); else done(result);
  };
  const send = (method, params = {}, sessionId = undefined) => new Promise((done, fail) => {
    waiting.set(++last, { done, fail });
    socket.send(JSON.stringify({ id: last, method, params, sessionId }));
  });
  return {
    send,
    listeners,
    close: async () => {
      const gone = new Promise(done => child.once('exit', done));
      await send('Browser.close').catch(() => {});
      await gone;
    },
  };
};

const IDLE_MS = 900;
// What only the Rust server answers, as it does when nothing was set. For the
// TypeScript one, which says 404, the browser gives these answers: a page of
// which something failed is loaded again and again, with all it asks for.
const OWN = {
  '/api/registration': { enabled: true, invitationRequired: true },
  '/api/registration/access': { access: null, defaultGroupId: null },
  '/api/invitation-codes': [],
};
const isOwn = url => new URL(url).pathname in OWN;
const openTab = async (browser, { name, target: { baseUrl } }, token) => {
  const { browserContextId } = await browser.send('Target.createBrowserContext');
  const { targetId } = await browser.send('Target.createTarget', { url: 'about:blank', browserContextId, width: 1440, height: 1000 });
  const { sessionId } = await browser.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (method, params) => browser.send(method, params, sessionId);
  let page;
  browser.listeners.set(sessionId, (method, params) => {
    page.at = Date.now();
    if (method === 'Fetch.requestPaused') {
      const answer = OWN[new URL(params.request.url).pathname];
      void send('Fetch.fulfillRequest', { requestId: params.requestId, responseCode: 200, responseHeaders: [{ name: 'content-type', value: 'application/json' }], body: Buffer.from(JSON.stringify(answer)).toString('base64') });
    } else if (method === 'Network.requestWillBeSent') {
      const url = params.request.url;
      if (url.startsWith(baseUrl) && !url.includes('/assets/') && !isOwn(url)) page.asked.set(params.requestId, `${params.request.method} ${url.slice(baseUrl.length)}`);
      // A worker's own script never reports that it is loaded.
      if (!/\.worker-/.test(url)) page.open.set(params.requestId, { url, document: params.loaderId });
    } else if (method === 'Network.responseReceived') {
      const asked = page.asked.get(params.requestId);
      if (asked) page.answers.push(`${asked} ${params.response.status}`);
      if (params.response.mimeType === 'text/event-stream') page.open.delete(params.requestId);
    } else if (['Network.loadingFinished', 'Network.loadingFailed'].includes(method)) {
      page.open.delete(params.requestId);
    } else if (method === 'Page.frameNavigated' && !params.frame.parentId) {
      // Nobody reports how the requests of the document before this one ended.
      for (const [id, { document }] of page.open) if (document !== params.frame.loaderId) page.open.delete(id);
    } else if (method === 'Runtime.exceptionThrown') {
      page.errors.push(params.exceptionDetails.exception?.description ?? params.exceptionDetails.text);
    } else if (method === 'Runtime.consoleAPICalled' && params.type === 'error') {
      page.errors.push(params.args.map(arg => arg.value ?? arg.description).join(' '));
    } else if (method === 'Log.entryAdded' && params.entry.level === 'error' && params.entry.url?.startsWith(baseUrl) && !isOwn(params.entry.url)) {
      page.errors.push(params.entry.text);
    }
  });
  const fresh = () => { page = { at: Date.now(), asked: new Map(), answers: [], errors: [], open: new Map() }; };
  fresh();
  for (const domain of ['Page', 'Network', 'Runtime', 'Log']) await send(`${domain}.enable`);
  if (name === 'node') await send('Fetch.enable', { patterns: Object.keys(OWN).map(path => ({ urlPattern: `${baseUrl}${path}` })) });
  // Fonts from elsewhere say nothing about the servers.
  await send('Network.setBlockedURLs', { urls: ['*docs.azure.cn*', '*learn.microsoft.com*'] });
  await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-reduced-motion', value: 'reduce' }] });
  if (token !== null) await send('Page.addScriptToEvaluateOnNewDocument', { source: `localStorage.setItem('floway-token', ${JSON.stringify(token)})` });
  const evaluate = async expression => (await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })).result.value;
  const settle = async () => {
    const until = Date.now() + 20_000;
    let [text, since] = [undefined, Date.now()];
    while (Date.now() < until) {
      await sleep(150);
      const now = await evaluate('document.body?.innerText');
      if (now !== text) [text, since] = [now, Date.now()];
      if (Date.now() - since > IDLE_MS && Date.now() - page.at > IDLE_MS && page.open.size === 0) return;
    }
    page.errors.push(`not at rest after 20 seconds: ${[...page.open.values()].map(({ url }) => url).join(', ') || 'nothing is loading'}; the page last changed ${Date.now() - since} ms ago, the last event came ${Date.now() - page.at} ms ago`);
  };
  const look = async () => {
      await settle();
      const toasts = await evaluate("[...document.querySelectorAll('.fui-Toaster')].flatMap(toaster => toaster.innerText.split('\\n').map(line => line.trim()))");
      return {
        at: await evaluate('location.pathname + location.search'),
        title: await evaluate('document.title'),
        lines: ((await evaluate('document.body.innerText')) ?? '').split('\n').map(line => line.trim()).filter(Boolean)
          // Messages that go away by themselves.
          .filter(line => !toasts.includes(line))
          // What the process says of itself, with its value in the next line.
          .filter((line, at, lines) => !['Uptime', 'Process memory', '运行时长', '进程内存'].some(name => name === line || name === lines[at - 1])),
        // Values and names a reader sees without their being text.
        controls: await evaluate(`[...document.querySelectorAll('input, textarea, select, [aria-label], [role=img], [aria-checked]')].map(e => [e.tagName, e.getAttribute('aria-label'), e.getAttribute('aria-checked'), e.type === 'checkbox' ? e.checked : e.value, e.disabled].join('|'))`),
        // How often is up to the timing of the browser, and so is whether
        // a new upstream has its models by the time the page asks.
        answers: [...new Set(page.answers)].filter(answer => !answer.endsWith('/list-models 200')).toSorted(),
        errors: page.errors,
      };
  };
  // Buttons, links and fields by the name a reader knows them by.
  const locate = name => `(() => {
    const plain = text => text?.replace(/\\s+/g, ' ').trim();
    const named = e => [e.getAttribute('aria-label'), ...(e.getAttribute('aria-labelledby') ?? '').split(' ').map(id => id && document.getElementById(id)?.innerText), ...[...e.labels ?? []].map(label => label.innerText), e.placeholder, e.innerText].map(plain);
    const dialog = [...document.querySelectorAll('[role=dialog], [role=alertdialog], .fui-PopoverSurface')].at(-1) ?? document;
    const found = [...dialog.querySelectorAll('button, a, input, textarea, [role=button], [role=option], [role=menuitem], [role=tab], [role=switch], [role=radio]')].filter(e => !e.disabled && (e.type === 'file' || e.checkVisibility()));
    return found.find(e => named(e).includes(${JSON.stringify(name)}));
  })()`;
  const element = async name => {
    for (let i = 0; i < 40; i++) {
      const { result } = await send('Runtime.evaluate', { expression: locate(name) });
      if (result.objectId) return result.objectId;
      await sleep(100);
    }
    throw new Error(`nothing is called "${name}" in: ${(await evaluate('document.body.innerText')).slice(-1500)}\n${await evaluate(`[...document.querySelectorAll('input, button')].map(e => e.outerHTML.slice(0, 200)).slice(-12).join('\\n')`)}`);
  };
  const on = async (name, functionDeclaration) => await send('Runtime.callFunctionOn', { objectId: await element(name), functionDeclaration, userGesture: true });
  const steps = {
    click: async name => { await on(name, 'function() { this.click(); }'); },
    fill: async (name, text) => {
      await on(name, 'function() { this.focus(); this.select?.(); }');
      await send('Input.insertText', { text });
    },
    reload: async () => { await send('Page.reload'); },
    attach: async file => {
      const { result } = await send('Runtime.evaluate', { expression: "document.querySelector('input[type=file]')" });
      await send('DOM.setFileInputFiles', { files: [file], objectId: result.objectId });
    },
  };
  return {
    evaluate,
    /** Does the steps one after another and tells what the page is like then. */
    follow: async (path, todo) => {
      fresh();
      await send('Page.navigate', { url: baseUrl + path });
      await settle();
      for (const [step, ...rest] of todo) {
        await steps[step](...rest);
        await settle();
      }
      return await look();
    },
    visit: async path => {
      fresh();
      await send('Page.navigate', { url: baseUrl + path });
      return await look();
    },
    shot: async file => {
      const { data } = await send('Page.captureScreenshot', { format: 'png' });
      writeFileSync(file, Buffer.from(data, 'base64'));
    },
  };
};

// --- What an administrator does ----------------------------------------------

const [KEYS, USERS, PROXIES, UPSTREAMS] = ['services/api-keys', 'admin/users', 'providers/proxy', 'providers/upstreams'].map(page => `/dashboard/${page}`);
const JOURNEYS = ids => [
  ['chat in the playground', 'administrator', '/dashboard/playground', ['fill', 'Write a message', 'Hello there'], ['click', 'Send']],
  ['create an API key', 'administrator', KEYS, ['click', 'New API key'], ['fill', 'Name', 'By hand'], ['click', 'Create and return']],
  ['disable an API key', 'administrator', KEYS, ['click', 'Enable second']],
  ['create an upstream', 'administrator', `${UPSTREAMS}/new/custom`, ['fill', 'Upstream name', 'By hand'], ['fill', 'Base URL', mock.url], ['fill', 'API key', 'sk-hand'], ['click', 'Save changes'], ['reload']],
  ['change an upstream', 'administrator', `${UPSTREAMS}/${ids.upstream}`, ['fill', 'Upstream name', 'Renamed'], ['fill', 'Model name prefix', 'mock/'], ['click', 'Save changes'], ['click', 'Refresh models']],
  ['copy an upstream', 'administrator', `${UPSTREAMS}/${ids.upstream}/copy`, ['click', 'Save changes']],
  ['create a user', 'administrator', USERS, ['click', 'New user'], ['fill', 'Username', 'carol'], ['fill', 'Initial password', 'pw'], ['click', 'New user']],
  ['delete a user', 'administrator', USERS, ['click', 'Delete user bob'], ['click', 'Delete user']],
  ['create a proxy', 'administrator', PROXIES, ['click', 'New proxy'], ['fill', 'Name', 'By hand'], ['fill', 'Host', 'other.example'], ['click', 'Save proxy']],
  ['delete a proxy', 'administrator', PROXIES, ['click', 'Delete proxy Plain'], ['click', 'Delete']],
  ['create an alias', 'administrator', '/dashboard/providers/model-aliases', ['click', 'New alias'], ['fill', 'Alias ID', 'by-hand'], ['fill', 'Target model ID', 'mock-model'], ['click', 'Save']],
  ['delete an alias', 'administrator', '/dashboard/providers/model-aliases', ['click', 'Delete alias smart'], ['click', 'Delete']],
  ['name the site', 'administrator', '/dashboard/admin/site-settings', ['fill', 'Site name', 'Our gateway'], ['fill', 'Site announcement', '**Hello** all'], ['click', 'Save'], ['reload']],
  ['set up request logs', 'administrator', '/dashboard/admin/site-settings', ['fill', 'Automatic retention (days)', '60'], ['click', 'Record client IP'], ['click', 'Save request log settings'], ['reload']],
  ['read the announcement', 'alice', '/dashboard'],
  ['delete a rule', 'administrator', '/dashboard/admin/permissions', ['click', 'Delete rule'], ['click', 'Delete rule']],
  ['save preferences', 'alice', '/dashboard/settings', ['click', 'UI text editor'], ['click', 'Password']],
  ['filter the requests', 'administrator', '/dashboard/monitor/requests', ['click', 'Failures only'], ['click', 'Only me']],
  ['restore a backup', 'administrator', '/dashboard/admin/backup-restore', ['click', 'Export backup'], ['attach', ids.backup], ['click', 'Replace existing data'], ['click', 'Import backup'], ['click', 'Import backup']],
  ['sign in', 'nobody', '/', ['fill', 'Password', ADMIN_KEY], ['click', 'Sign in']],
];

// --- Comparing ---------------------------------------------------------------

// What belongs to the running process or to the moment of looking.
const settled = (page, port) => JSON.parse(JSON.stringify(page)
  .replaceAll(String(port), 'PORT')
  .replace(/\bup_[0-9a-f]{24}\b/g, 'UPSTREAM')
  .replace(/(api\/setup\/)[\w-]{43}/g, '$1TOKEN')
  .replace(/\b(just now|now|\d+ ?(seconds?|minutes?|sec\.?|min\.?|[smh]) ago|in \d+ (seconds?|minutes?))\b/gi, 'AGO')
  .replace(/\b\d+(\.\d+)? (B|kB|KB|MB|byte)\b/g, 'SIZE')
  // The chat of the first action, among the recent requests.
  .replace(/(1\.2K \/ 56\\t)\d+ms/g, '$1TIME')
  .replace(/([?&](start|end|start_ms|end_ms|from|to)=)[^&" ]+/g, '$1AT'));

const differences = (left, right) => {
  const found = [];
  for (const part of ['at', 'title', 'lines', 'controls', 'answers', 'errors']) {
    const [a, b] = [left[part], right[part]].map(value => Array.isArray(value) ? value : [value]);
    for (let i = 0, shown = 0; i < Math.max(a.length, b.length) && shown < 6; i++) {
      if (a[i] === b[i]) continue;
      shown++;
      found.push(`${part}[${i}]\n      node: ${JSON.stringify(a[i])?.slice(0, 300)}\n      rust: ${JSON.stringify(b[i])?.slice(0, 300)}`);
    }
  }
  return found;
};

const signIn = async ({ name, target }, username, password) => {
  const login = await fetch(`${target.baseUrl}/auth/login`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ username, password }) });
  const answer = await login.json();
  if (!answer.token) throw new Error(`${name} did not let ${username || 'the administrator'} in: ${JSON.stringify(answer)}`);
  return answer.token;
};

const dirs = { node: join(work, 'node'), rust: join(work, 'rust') };
mkdirSync(dirs.node);
const started = [];
let browser;
try {
  const ids = await seed(dirs.node);
  cpSync(dirs.node, dirs.rust, { recursive: true });
  const extraEnv = { FLOWAY_WEB_DIST_DIR: bundle };
  const sides = [];
  for (const [name, kind, port] of [['node', 'node-bundled', NODE_PORT], ['rust', 'rust', RUST_PORT]]) {
    const target = await startTarget({ kind, dataDir: dirs[name], port, config: { ...config, extraEnv: name === 'node' ? extraEnv : {} } });
    started.push(target);
    sides.push({ name, port, target, token: await signIn({ name, target }, '', ADMIN_KEY) });
  }
  if (args.serve) {
    for (const { name, target } of sides) console.log(`${name}: ${target.baseUrl} (administrator, password ${ADMIN_KEY})`);
    console.log(`data: ${work}`);
    await new Promise(() => {});
  }

  const kinds = ['custom', 'azure', 'cloudflare', 'vertex', 'copilot', 'chatgpt', 'kimi-code', 'ollama'];
  const pages = [
    '/dashboard', '/dashboard/playground', '/dashboard/providers/upstreams', ...kinds.map(kind => `/dashboard/providers/upstreams/new/${kind}`),
    `/dashboard/providers/upstreams/${ids.upstream}`, `/dashboard/providers/upstreams/${ids.upstream}/copy`, '/dashboard/providers/upstreams/up-gone',
    '/dashboard/providers/search', '/dashboard/providers/proxy', '/dashboard/providers/model-aliases', '/dashboard/services/api-keys', `/dashboard/services/api-keys/${ids.key}`,
    '/dashboard/services/api-docs', '/dashboard/monitor/requests', '/dashboard/monitor/requests?failures=true&range=7d', `/dashboard/monitor/requests?record=${ids.log}`, `/dashboard/monitor/requests?record=${ids.log}&tab=payload`, `/dashboard/monitor/requests?record=${ids.failed}`, `/dashboard/monitor/requests?record=${ids.failed}&tab=payload`, '/dashboard/monitor/usage', '/dashboard/monitor/performance',
    '/dashboard/admin/users', '/dashboard/admin/permissions', '/dashboard/admin/plugins', '/dashboard/admin/backup-restore', '/dashboard/admin/site-settings', '/dashboard/settings', '/dashboard/nowhere',
  ].filter(path => !args.only || path.includes(args.only));
  if (args.shots) mkdirSync(args.shots, { recursive: true });

  browser = await openBrowser();
  for (const side of sides) {
    side.administrator = await openTab(browser, side, side.token);
    side.alice = await openTab(browser, side, await signIn(side, 'alice', 'pw'));
    side.nobody = await openTab(browser, side, null);
  }
  const visits = [
    ...pages.map(path => ['administrator', path]),
    ...pages.filter(path => !path.includes('/new/')).map(path => ['alice', path]),
    ['nobody', '/'], ['nobody', '/dashboard'], ['nobody', '/oauth/github?code=x&state=y'],
  ];
  let different = 0;
  const compare = async (what, act) => {
    const seen = await Promise.all(sides.map(async side => {
      const page = await act(side);
      if (args.shots) {
        const file = join(args.shots, `${what.replaceAll(/[^\w]+/g, '-')}.${side.name}`);
        await side.tab.shot(`${file}.png`);
        writeFileSync(`${file}.json`, JSON.stringify(page, null, 1));
      }
      return settled(page, side.port);
    }));
    const found = differences(...seen);
    if (found.length > 0) different++;
    console.log(`${found.length === 0 ? 'SAME' : 'DIFF'}  ${what}  (${seen[1].lines.length} lines, ${seen[1].answers.length} requests${seen[1].errors.length ? `, errors: ${seen[1].errors.join(' / ').slice(0, 300)}` : ''})`);
    for (const line of found) console.log(`    ${line}`);
  };
  const journeys = JOURNEYS(ids).filter(([name]) => !args.only || name.includes(args.only));
  for (const [who, path] of visits) await compare(`${who} ${path}`, side => (side.tab = side[who]).visit(path));
  // One after another, since each sees what the ones before it did.
  for (const [name, who, path, ...todo] of journeys) await compare(name, side => (side.tab = side[who]).follow(path, todo));
  console.log(`\n${visits.length + journeys.length - different}/${visits.length + journeys.length} pages are the same`);
  if (different > 0) process.exitCode = 1;
} finally {
  await browser?.close();
  for (const target of started) await target.stop();
  await mock.close();
  // On Windows a helper of the browser may hold its files a little longer.
  try {
    rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  } catch (error) {
    console.error(`${work} is left behind: ${error.message}`);
  }
}
