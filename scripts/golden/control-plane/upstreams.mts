// Upstreams of every vendor, and what vendors add to them: signing in, reading
// a quota, redeeming a reset.

import { many, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { azure } from '../upstreams/azure.mts';
import * as chatgpt from '../upstreams/chatgpt.mts';
import { cloudflare } from '../upstreams/cloudflare.mts';
import * as copilot from '../upstreams/copilot.mts';
import { custom } from '../upstreams/custom.mts';
import * as kimi from '../upstreams/kimi-code.mts';
import { mutated } from '../upstreams/mutate.mts';
import * as ollama from '../upstreams/ollama.mts';
import { ENDPOINTS, type VendorCases } from '../upstreams/vendor.mts';
import { credentials, vertex } from '../upstreams/vertex.mts';
import { type Answer, type Ask, chance, model, oneOf, pick, type Sent, SESSIONS, type Suite, type World } from './harness.mts';
import { spoiled, weighted } from './people.mts';

type Any = any;
const { UPSTREAM_OPTION_SPECS, resolveEffectiveOptions } = await ts('../upstreams/core/shared/src/options.ts');
const { upstreamRegistry } = await ts('../upstreams/core/runtime/src/registry.ts');
const VENDORS: Record<string, VendorCases> = { copilot: copilot.copilot, custom, azure, cloudflare, vertex, chatgpt: chatgpt.chatgpt, 'kimi-code': kimi.kimiCode, ollama: ollama.ollama };

// --- What the outside answers --------------------------------------------------
const json = (status: number, body: unknown): Answer => ({ status, headers: [['content-type', 'application/json']], body: typeof body === 'string' ? body : JSON.stringify(body) });
/** An answer in the shape of the harness of the data plane. */
const joined = (answer: Any, isBase64 = false): Answer | undefined => answer === undefined ? undefined : answer.fails !== undefined ? { fails: answer.fails } : {
  status: answer.status, headers: answer.headers ?? [], body: (answer.chunks ?? []).map((chunk: string) => isBase64 ? Buffer.from(chunk, 'base64').toString() : chunk).join(''),
};
const failed = (): Answer => oneOf<Answer>([{ fails: 'fetch failed' }, json(401, { error: { message: 'Bad key' } }), { status: 500, headers: [['content-type', 'text/html'], ['x-request-id', 'r'], ['retry-after', '7']], body: '<html>é</html>' }, json(429, ''), json(200, 'nope'), json(200, '[]')]);
const often = (made: () => unknown) => chance(88) ? made() : mutated(made());

const code = () => ({ device_code: 'device-1', user_code: 'ABCD-1234', verification_uri: 'https://github.com/login/device', expires_in: 900, ...some({ interval: [80, () => 5], verification_uri_complete: [20, () => 'https://github.com/login/device?user_code=ABCD-1234'] }) });
const granted = () => chance(65) ? { access_token: 'ghu-new', token_type: 'bearer', scope: 'read:user' } : oneOf<unknown>([
  { error: 'authorization_pending', error_description: 'wait' }, { error: 'slow_down', interval: 10 }, { error: 'expired_token', error_description: 'It expired.' }, { error: 'access_denied' }, { access_token: 'ghu-new' }, {},
]);
const account = () => ({ login: 'ann', avatar_url: 'https://a.example/a.png', name: oneOf([null, 'Ann']), id: chance(75) ? 7 : 8, ...some({ plan: [40, () => ({ name: 'free' })], email: [40, () => null] }) });
const github = ({ url }: Sent): Answer | undefined => {
  if (url.endsWith('/login/device/code')) return chance(80) ? json(200, often(code)) : failed();
  if (url.endsWith('/login/oauth/access_token')) return chance(92) ? json(chance(90) ? 200 : 400, often(granted)) : failed();
  return url.endsWith('/user') && !url.endsWith('/copilot_internal/user') ? chance(90) ? json(200, often(account)) : failed() : undefined;
};

const segment = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url');
/** A token of OpenAI, which nobody signed. */
const jwt = (id: string) => `${segment({ alg: 'none' })}.${segment(often(() => some({
  'https://api.openai.com/auth': [90, () => some({ chatgpt_account_id: [85, () => id], chatgpt_user_id: [70, () => 'user-1'], user_id: [30, () => 'user-2'], chatgpt_plan_type: [80, () => oneOf(['plus', 'Pro', ''])] })],
  'https://api.openai.com/profile': [40, () => ({ email: 'profile@example.com' })], email: [60, () => 'a@example.com'], exp: [70, () => oneOf([1_768_000_000, 1_767_000_000, 1_768_000_000.5])],
})))}.s`;
const token = (id = chance(90) ? 'acc-1' : 'acc-2') => chance(75) ? jwt(id) : oneOf(['opaque', 'x.y.z', ' padded ', 'a.bnVsbA.c']);
const credit = () => ({
  id: 'credit-1', reset_type: oneOf(['weekly', 'x']), status: 'available', granted_at: '2026-01-01T00:00:00Z', expires_at: oneOf([null, '2026-02-01T00:00:00Z', 'soon']), title: oneOf([null, 'A reset']), description: null, more: 1,
});
const resets = ({ url }: Sent): Answer | undefined => {
  if (url.endsWith('/consume')) return chance(75) ? json(200, often(() => ({ code: oneOf(['reset', 'already_redeemed', 'nothing_to_reset']), windows_reset: 1 }))) : oneOf([json(401, { detail: 'expired' }), failed()]);
  return url.includes('reset') && url.includes('credits') ? chance(75) ? json(200, often(() => ({ available_count: pick(3), credits: many(pick(3), credit) }))) : oneOf([json(401, { detail: 'expired' }), failed()]) : undefined;
};

let isRefusing = false;
/** Of the usage and the balance of Ollama only the first may fail, as either error would do. */
let readings = 0;
const answered = (sent: Sent): Answer => {
  const { url } = sent;
  // Requests go out at the same time, so that nobody can tell which connection was for which.
  if (sent.method === 'CONNECT') return url.endsWith(':1080') || isRefusing ? { fails: 'refused' } : {};
  const plain = ollama.plainAnswer(sent);
  if (plain !== undefined && ++readings % 2 === 0) return json(200, plain);
  const known = github(sent) ?? resets(sent) ?? (url.includes('kimi') ? joined(kimi.accountAnswer(sent), true) : undefined) ?? joined(ollama.accountAnswer(sent), true) ?? joined(copilot.copilot.whole!(sent)) ?? joined(chatgpt.told(sent));
  if (known !== undefined) return known;
  if (chance(12)) return failed();
  const vendor = url.includes('kimi') ? 'kimi-code' : url.includes('/api/tags') || url.includes('/api/show') ? 'ollama' : url.includes('/codex/') ? 'chatgpt' : url.includes('up.example') ? 'custom' : 'copilot';
  return json(200, VENDORS[vendor]!.answer!(sent));
};

// --- What the dashboard sends ---------------------------------------------------
const CREATED = '2026-01-01T00:00:00.000Z';
const CONFIGS: Record<string, () => Any> = {
  copilot: () => copilot.config(),
  chatgpt: () => chatgpt.config('acc-1'),
  'kimi-code': () => ({ region: oneOf(['china', 'overseas']), apiKey: 'key' }),
  ollama: () => ({ baseUrl: oneOf(['https://ollama.com', 'https://o.example/base']), apiKey: 'key', cloudUsage: true }),
  azure: () => ({ endpoint: 'https://a.openai.azure.com', apiKey: 'key' }),
  vertex: () => ({ location: 'global', credentials: JSON.stringify(credentials('u1')), projectId: 'project-1' }),
  cloudflare: () => ({ accountId: 'abc', apiKey: 'key' }),
  custom: () => ({ baseUrl: 'https://up.example', apiKey: 'key', authStyle: 'bearer', endpoints: { openaiChatCompletions: {} }, ingressHeadersRules: [{ key: 'x-a', value: 'b' }], modelsFetch: { enabled: true, authStyle: 'bearer' } }),
  'some-plugin': () => ({ own: { b: 1, a: [2] } }),
};
const STATES: Record<string, () => Any> = { copilot: () => copilot.state(), chatgpt: () => chatgpt.state('', 90, 'acc-1'), 'kimi-code': () => kimi.state(), ollama: () => ollama.ollama.state!(), 'some-plugin': () => ({ secret: 1 }) };
const KINDS = Object.keys(CONFIGS);

const manualModel = () => {
  const names = ENDPOINTS.filter(name => name !== 'rerank' && name !== 'decision' && chance(20));
  return {
    upstreamModelId: oneOf(['gpt-5', 'gpt-5-mini', 'own', 'gpt-image-1', 'm', ' spaced ']), endpoints: Object.fromEntries((names.length === 0 ? ['openaiChatCompletions'] : names).map(name => [name, {}])),
    ...some({
      kind: [80, () => oneOf(['generation', 'generation', 'embedding'])], publicModelId: [30, () => oneOf(['public', 'gpt-5', ''])], display_name: [40, () => 'Own'], limits: [40, () => ({ max_output_tokens: 1000 })],
      pricing: [30, () => ({ entries: [{ rates: { input_tokens: '1.50', output_tokens: '2' } }] })], optionOverrides: [30, () => ({ instructionRole: 'system' })], opaqueBlobCompatibilityScope: [20, () => ({ bindToUpstream: false, key: 'k' })],
      generation: [20, () => ({ modalities: { input: ['text'], output: ['text'] } })],
    }),
  };
};
const manualModels = () => {
  const models = many(oneOf([0, 1, 1, 2]), manualModel);
  return chance(85) ? models : mutated(models);
};
const overrides = () => Object.fromEntries(Object.entries(UPSTREAM_OPTION_SPECS as Record<string, Any>).filter(() => chance(8)).map(([name, spec]) => [name, spec.kind === 'boolean' ? chance(50) : spec.values === undefined ? 5 : oneOf(spec.values)]));
const proxyList = () => oneOf<unknown>([[], [{ id: 'direct_fetch' }], [{ id: 'p-1', colos: ['hkg', 'HKG'] }, { id: 'direct_fetch' }], [{ id: 'p-3' }], [{ id: 'p-3', colos: [] }, { id: 'direct_fetch' }], [{ id: 'gone' }], [{ id: 'p-1', colos: ['LAX'] }, { id: 'p-1' }, { id: 'direct_fetch' }]]);
const prefix = () => oneOf<unknown>([null, { prefix: 'a/', addressable: ['prefixed', 'unprefixed'], listed: ['prefixed'] }, { prefix: 'b/c/', addressable: ['prefixed'], listed: ['prefixed'] }, { prefix: 'a/', addressable: ['prefixed'], listed: ['unprefixed'] }, { prefix: 'x', addressable: ['prefixed'], listed: [] }]);
const FIELDS: Record<string, () => unknown> = {
  name: () => oneOf(['New', ' Größe ']), enabled: () => chance(60), usage_refresh_interval_minutes: () => oneOf([0, 5, 60]), option_overrides: overrides, disabled_public_model_ids: () => oneOf([[], ['gpt-5'], ['gpt-5', ' own ', 'gpt-5', '']]),
  proxy_fallback_list: proxyList, model_prefix: prefix, hue: () => oneOf([0, 120, 359]),
};
const fields = (percent: number) => Object.fromEntries(Object.entries(FIELDS).filter(() => chance(percent)).map(([name, make]) => [name, make()]));
const configOf = (kind: string) => chance(75) || VENDORS[kind] === undefined ? CONFIGS[kind]!() : VENDORS[kind]!.config();

const creation = () => {
  const kind = oneOf(KINDS.slice(0, 8));
  return { kind, name: 'New', hue: 40, config: configOf(kind), ...fields(35), ...some({ manual_models: [['custom', 'ollama'].includes(kind) ? 60 : ['azure', 'cloudflare', 'vertex'].includes(kind) ? 95 : 3, manualModels], state: [kind in STATES ? 60 : 3, STATES[kind] ?? (() => ({ a: 1 }))] }) };
};
const edit = (kind: string) => {
  const config = Object.entries(configOf(kind) ?? {});
  return { ...fields(chance(50) ? 0 : 25), ...some({
    config: [40, () => Object.fromEntries(chance(50) ? config : [...config.filter(() => chance(50)), ...chance(20) ? [['more', 1]] : []])], manual_models: [['copilot', 'chatgpt', 'kimi-code', 'some-plugin'].includes(kind) ? 5 : 45, manualModels], kind: [6, () => oneOf([kind, 'custom', 'A'])], sort_order: [2, () => 5],
  }) };
};

const kindOf = async (world: World, id: string) => (await world.rows(`SELECT kind FROM upstreams WHERE id = '${id}'`))[0]?.kind ?? 'custom';
const oneUpstream = (world: World) => world.one('SELECT id FROM upstreams', ['x']);
const someone = () => oneOf([SESSIONS.admin!, SESSIONS.admin!, SESSIONS.user!, SESSIONS.user!, SESSIONS.nobody!, SESSIONS.apiKey!, SESSIONS.careful!]);
const editor = () => oneOf([SESSIONS.admin!, SESSIONS.admin!, SESSIONS.admin!, SESSIONS.user!, SESSIONS.apiKey!]);

const prepare = async (repo: Any, db: Any) => {
  await repo.proxies.insert({ id: 'p-3', name: 'Plain', url: 'http://proxy3.example:8080', dialTimeoutSeconds: null });
  const config = JSON.stringify(CONFIGS.custom!()).replaceAll("'", "''");
  await db.exec(`UPDATE upstreams SET config_json = '${config}'`);
  const entries = (source: string, ...ids: string[]) => ids.map(id => ({ source, model: model(id, chance(50) ? { display_name: id.toUpperCase(), limits: { max_output_tokens: 5 }, pricing: { entries: [{ rates: { input_tokens: '1' } }] }, optionOverrides: {} } : {}) }));
  for (const [at, kind] of [...KINDS, 'ollama', 'custom', 'chatgpt'].entries()) {
    const [id, isPlain] = [`up-${at + 4}`, ['azure', 'cloudflare', 'vertex'].includes(kind)];
    const state = STATES[kind]?.() ?? null;
    await repo.upstreams.insert({
      upstream: {
        id, kind, name: `Of ${kind}`, enabled: chance(85), usageRefreshIntervalMinutes: 0, sortOrder: at + 3, createdAt: CREATED, updatedAt: CREATED, state, optionOverrides: {}, disabledPublicModelIds: [], config: CONFIGS[kind]!(),
        proxyFallbackList: at % 3 === 0 ? [{ id: 'p-3' }, { id: 'direct_fetch' }] : [{ id: 'direct_fetch' }], modelPrefix: at % 4 === 1 ? { prefix: 'v/', addressable: ['prefixed', 'unprefixed'], listed: ['prefixed'] } : null, hue: at * 20,
      },
      ...(kind in STATES && kind !== 'ollama' ? {} : { manualModels: [{ upstreamModelId: 'own', kind: 'generation', endpoints: { openaiChatCompletions: {} } }] }),
      modelsWrite: { models: [...entries(isPlain ? 'manual' : 'auto', 'gpt-5', 'gpt-5-mini'), ...kind === 'custom' ? entries('manual', 'own') : []], cacheAction: oneOf([{ kind: 'preserve' }, { kind: 'set-fresh', revision: 44, fetchedAt: Date.UTC(2026, 0, 2, 3) }]) },
    });
  }
  for (const kind of KINDS.filter(kind => upstreamRegistry.find(kind) !== undefined)) {
    const options = JSON.stringify(resolveEffectiveOptions(upstreamRegistry.get(kind).defaultOptions, []));
    await db.exec(`UPDATE upstream_models SET model_json = json_set(model_json, '$.options', json('${options}')) WHERE upstream_id IN (SELECT id FROM upstreams WHERE kind = '${kind}')`);
  }
  await db.exec("UPDATE upstreams SET proxy_fallback_list_json = '[{\"id\":\"deleted\"},{\"id\":\"direct_fetch\"}]' WHERE id = 'up-13'").catch(() => {});
  for (const [at, upstreamId] of ['up-5', 'up-7', 'up-4'].entries()) await repo.accessRecords.save({ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstream', upstreamId }, sortOrder: at + 1, values: { 'Upstream.Edit': at === 2 ? 'models' : 'full', 'Upstream.View': at !== 1 } });
};

const asked = (make: () => Promise<Ask> | Ask) => {
  [isRefusing, readings] = [chance(8), 0];
  return make();
};

export const upstreams: Suite = {
  answer: answered,
  prepare,
  request: async world => await asked(weighted<() => Promise<Ask> | Ask>([
    [10, () => ({ path: '/api/upstreams', as: someone() })],
    [14, async () => ({ path: `/api/upstreams/${await oneUpstream(world)}`, as: someone() })],
    [22, () => ({ method: 'POST', path: '/api/upstreams', body: spoiled(creation()) })],
    [34, async () => {
      const id = await oneUpstream(world);
      return { method: 'PATCH', path: `/api/upstreams/${id}`, body: spoiled(edit(await kindOf(world, id))), as: editor() };
    }],
    [4, async () => ({ method: 'DELETE', path: `/api/upstreams/${await oneUpstream(world)}` })],
    [12, async () => {
      const ids = (await world.rows('SELECT id FROM upstreams ORDER BY sort_order, created_at, id')).map(({ id }) => id as string);
      const as = editor();
      const start = as === SESSIONS.admin && chance(85) ? 0 : pick(ids.length - 1);
      const expectedIds = start === 0 ? ids : ids.slice(start, start + 2);
      const moved = [...expectedIds];
      moved.splice(pick(moved.length), 0, moved.pop()!);
      return { method: 'POST', path: '/api/upstreams/reorder', body: spoiled({ expectedIds, ids: moved }), as };
    }],
    [8, () => ({ path: `/api/upstream-options${oneOf(['', '', '?view=key', '?view=view', '?view=all', '?view=x'])}`, as: someone() })],
    [5, () => ({ path: `/api/upstreams/blueprint${chance(90) ? `?kind=${oneOf([...KINDS, 'x', ''])}` : ''}` })],
    [22, async () => ({ method: 'POST', path: `/api/upstreams/${await oneUpstream(world)}/list-models`, as: editor() })],
  ])),
};

/** An upstream as the form of the dashboard has it: as it is stored or edited since, or yet to be created. */
const drafted = async (world: World, kind: string) => {
  const rows = await world.rows(`SELECT id, config_json, state_json FROM upstreams WHERE kind = '${kind}'`);
  const row = rows.length === 0 || chance(25) ? undefined : oneOf(rows);
  const list = proxyList();
  const record = row === undefined
    ? { id: chance(90) ? '' : 'up-gone', kind, config: configOf(kind), state: chance(50) ? null : STATES[kind]?.() }
    : { id: row.id, kind, config: chance(85) ? JSON.parse(row.config_json) : configOf(kind), state: chance(85) ? JSON.parse(row.state_json) : STATES[kind]?.() };
  return { ...record, kind: chance(96) ? kind : oneOf(KINDS), ...chance(40) ? { proxy_fallback_list: list } : {}, ...some({ name: [50, () => 'Draft'], modelsCache: [50, () => null] }) };
};

const exported = () => {
  const own = () => often(() => ({
    ...some({ name: [80, () => oneOf<unknown>(['One', '', 5])], platform: [50, () => oneOf<unknown>(['openai', 'OpenAI', 'claude', null])], type: [50, () => oneOf<unknown>(['oauth', 'OAuth', 'apikey', 7])] }),
    credentials: { access_token: token(), ...some({ refresh_token: [80, () => 'refresh-2'], id_token: [70, () => jwt('acc-1')], chatgpt_account_id: [50, () => oneOf<unknown>(['acc-1', '', null, ' acc-3 '])], account_id: [20, () => 'acc-4'], email: [40, () => 'typed@example.com'], chatgpt_user_id: [30, () => 'user-9'], plan_type: [40, () => oneOf(['Team', ''])], expires_at: [70, () => oneOf<unknown>([1_768_000_000, '1768000000', '2026-02-01T00:00:00Z', 'soon', 0, '0', '', null, -1, 'x', 1.5, true])] }) },
  }));
  return weighted<() => unknown>([
    [4, () => often(() => ({ tokens: { access_token: token(), refresh_token: 'refresh-2', ...some({ id_token: [80, () => jwt('acc-1')], account_id: [60, () => 'acc-1'], expires_at: [30, () => 1_768_000_000] }) }, ...some({ account_id: [30, () => 'acc-5'], OPENAI_API_KEY: [50, () => null] }) }))],
    [2, own], [4, () => ({ accounts: many(pick(4), own), ...some({ version: [50, () => 1] }) })], [2, () => ({ data: { accounts: many(2, own) } })], [1, () => ({ accounts: [], tokens: {} })], [1, () => oneOf<unknown>([{}, [], 5, null, { accounts: 5 }, { accounts: [1] }, { tokens: null }])],
  ])();
};
const pasted = () => chance(94) ? JSON.stringify(exported()) : oneOf(['', '{', 'x']);
const typed = () => ({ access_token: token(), ...some({ refresh_token: [60, () => oneOf([null, 'refresh-3', ' r '])], id_token: [50, () => oneOf([null, jwt('acc-1'), jwt('acc-2'), 'x'])], account_id: [50, () => oneOf([null, 'acc-1', '', ' acc-6 '])], email: [40, () => oneOf([null, 'typed@example.com'])], plan_type: [40, () => oneOf([null, 'Plus'])], expires_at: [50, () => oneOf([null, 1_768_000_000, '1768000000', '2026-02-01', 'x', 0])] }) });

/** What a vendor adds to `/api/upstreams`. */
export const actions: Suite = {
  answer: answered,
  prepare,
  request: async world => {
    const post = (kind: string, path: string, body: (record: Any) => unknown) => async () => ({ method: 'POST', path: `/api/upstreams/${kind}${path}`, body: spoiled(body(await drafted(world, kind))), as: editor() });
    const only = (record: Any) => ({ record });
    return await asked(weighted<() => Promise<Ask> | Ask>([
      [8, post('copilot', '/oauth/device-login/start', only)],
      [16, post('copilot', '/oauth/device-login/poll', record => ({ record, deviceCode: oneOf(['device-1', 'device-1', '']) }))],
      [14, post('copilot', '/quota', only)],
      [14, post('ollama', '/usage', only)],
      [14, post('kimi-code', '/usage', only)],
      [10, () => ({ method: 'POST', path: '/api/upstreams/chatgpt/import/preview', body: spoiled({ raw_json: pasted() }), as: someone() })],
      [20, post('chatgpt', '/import/exchange', record => ({
        record, ...oneOf([() => ({ json: { raw_json: pasted(), source_index: oneOf([0, 0, 0, 1, 5]) } }), () => ({ manual: typed() }), () => ({ callback: { code: 'code-1', verifier: 'verifier-1' } }), () => chance(80) ? ({ callback: { code: 'code-1', verifier: 'verifier-1' } }) : ({ manual: typed(), callback: { code: 'c', verifier: 'v' } })])(),
      }))],
      [4, post('chatgpt', '/oauth/authorize-url', record => ({ record, challenge: 'challenge', state: oneOf(['state', 'a b&c']) }))],
      [14, post('chatgpt', '/oauth/refresh', only)],
      [10, post('chatgpt', '/reset-credits', only)],
      [14, post('chatgpt', '/reset-credits/consume', record => ({ record, credit_id: 'credit-1', idempotency_key: 'once' }))],
      [3, () => ({ method: oneOf(['GET', 'PUT', 'POST']), path: `/api/upstreams/${oneOf(['chatgpt/oauth/refresh', 'azure/usage', 'copilot', 'copilot/quota/more'])}`, as: editor() })],
      [4, async () => ({ path: `/api/upstreams/${await oneUpstream(world)}`, as: someone() })],
      [3, async () => ({ method: 'DELETE', path: `/api/upstreams/${await oneUpstream(world)}` })],
    ]));
  },
};
