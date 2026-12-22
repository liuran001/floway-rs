// API keys, aliases, settings of the site and of clients, web search, and
// signing in with other services.

import { type Answer, type Ask, chance, oneOf, pick, type Sent, SESSIONS, type Suite } from './harness.mts';
import { spoiled, weighted } from './people.mts';

const everyone = () => oneOf([SESSIONS.user!, SESSIONS.user!, SESSIONS.user!, SESSIONS.admin!, SESSIONS.nobody!, SESSIONS.apiKey!, SESSIONS.key!]);
const some = <T,>(values: T[], percent = 40) => values.filter(() => chance(percent));
const part = (value: object, percent = 40) => Object.fromEntries(Object.entries(value).filter(() => chance(percent)));

const clientSettings = () => part({
  randomizeUpstreams: chance(50), openaiResponsesRetentionSeconds: oneOf([86_400, 172_800, 5]), earlyStreamResponse: oneOf([{ mode: 'all', value: true }, { mode: 'per-protocol', protocols: { anthropicMessages: true, openaiResponses: false } }, { mode: 'per-protocol', protocols: {} }]),
  streamItemSerialization: oneOf(['auto', 'always']), openaiResponsesPingKeepAlive: false, anthropicMessagesCacheTtl: oneOf(['off', '5m', '1h']), codexAutoApprovalModels: oneOf([['a.*', 'codex-auto-review'], [], ['(']]),
});
const chosenKey = () => oneOf<() => object>([
  () => ({}), () => ({}), () => ({ key_source: 'generate' }), () => ({ key_source: 'custom', custom_key: oneOf([' my key ', 'my key', 'sk-user', 'sk-deleted', '', ' ', 'x'.repeat(4097)]) }), () => ({ custom_key: 'x' }), () => ({ key_source: 'custom' }),
])();
const keyBody = () => ({
  ...(chance(60) ? { name: oneOf(['Key', 'ä', 'k', '']) } : {}), ...(chance(30) ? { enabled: chance(60) } : {}), ...(chance(40) ? { upstream_ids: oneOf([null, [], ['up-2', 'up-1'], ['up-1'], ['up-gone', 'x']]) } : {}),
  ...(chance(40) ? { dump_retention_seconds: oneOf([null, null, 3600, 86_400, 5]) } : {}), ...(chance(30) ? { client_settings: clientSettings() } : {}),
});
const aliasBody = () => ({
  name: oneOf(['fast', 'smart', 'new', 'a/b', '', 'x y']), kind: oneOf(['generation', 'generation', 'generation', 'embedding']), selection: oneOf(['random', 'first-available']), display_name: oneOf([null, 'Näme']), visible_in_models_list: chance(50),
  targets: oneOf([[{ target_model_id: 'gpt-5', rules: { reasoning: { effort: 'low', summary: 'auto' }, verbosity: 'low', serviceTier: 'x' } }, { target_model_id: 'b', rules: {} }], [{ target_model_id: 'gpt-5', rules: {} }], []]),
  announced_metadata: oneOf([null, null, { limits: { max_output_tokens: 5 } }]), ...(chance(40) ? { sort_order: pick(10) } : {}),
});
const searchConfig = () => ({
  backend: oneOf(['disabled', 'tavily', 'tavily', 'jina', 'microsoft-web-iq', 'other']), tavily: { apiKey: oneOf(['', ' key ']) }, microsoftWebIq: { apiKey: oneOf(['', 'key']) }, jina: { apiKey: oneOf(['', 'key']) },
  passthroughOpenAiSearch: oneOf([{ enabled: false, upstreamId: '', model: '' }, { enabled: true, upstreamId: ' up-1 ', model: 'gpt-5' }, { enabled: true, upstreamId: ' ', model: 'm' }]),
});
const RESULTS = [{ title: 'React', url: 'https://react.dev/', content: 'The library'.repeat(40), description: 'x', score: 0.9 }, { title: 'B', url: 'https://b.example/', content: '', description: 'y' }];
const searched = ({ url }: Sent): Answer => chance(15) ? oneOf<Answer>([{ fails: 'fetch failed' }, { status: 401, body: '{"detail":{"error":"bad key"}}' }, { status: 500, body: 'oops' }, { status: 200, body: 'nothing' }])
  : { headers: [['content-type', 'application/json']], body: JSON.stringify(url.includes('jina') ? { code: 200, data: RESULTS } : { query: 'q', results: RESULTS, value: RESULTS }) };

export const settings: Suite = {
  answer: searched,
  request: async world => {
    const keyId = () => world.one("SELECT id FROM api_keys WHERE user_id = 2 ORDER BY id != 'k-dump'", ['k-admin', 'x']);
    const aliasId = () => world.one('SELECT id FROM model_aliases', ['x']);
    return await weighted<() => Promise<Ask> | Ask>([
      [5, () => ({ path: '/api/keys', as: everyone() })],
      [12, () => ({ method: 'POST', path: '/api/keys', body: spoiled({ name: 'New', ...keyBody(), ...chosenKey() }), as: everyone() })],
      [16, async () => ({ method: 'PATCH', path: `/api/keys/${await keyId()}`, body: spoiled(keyBody()), as: chance(85) ? SESSIONS.user! : everyone() })],
      [8, async () => ({ method: 'POST', path: `/api/keys/${await keyId()}/rotate`, body: spoiled(chosenKey()), as: chance(85) ? SESSIONS.user! : everyone() })],
      [3, async () => ({ method: 'DELETE', path: `/api/keys/${await keyId()}`, as: SESSIONS.user! })],
      [3, () => ({ path: '/api/aliases' })],
      [8, () => ({ method: 'POST', path: '/api/aliases', body: spoiled(aliasBody()) })],
      [6, async () => ({ method: 'PUT', path: `/api/aliases/${await aliasId()}`, body: spoiled(aliasBody()) })],
      [2, async () => ({ method: 'DELETE', path: `/api/aliases/${await aliasId()}` })],
      [3, () => ({ path: '/api/site-settings', as: oneOf([[], SESSIONS.user!]) })],
      [5, () => ({ method: 'PUT', path: '/api/site-settings', body: spoiled(part({ site_name: oneOf([' Name ', null, ' ', 'x'.repeat(65)]), announcement: oneOf([' hi ', null, '']) }, 70)) })],
      [2, () => ({ path: '/api/site-settings/request-logs' })],
      [4, () => ({ method: 'PUT', path: '/api/site-settings/request-logs', body: spoiled({ enabled: chance(50), retention_days: oneOf([null, 30, 0]), record_ip: chance(50), user_max_range_days: oneOf([1, 90]), user_export_enabled: chance(50) }) })],
      [3, () => ({ path: '/api/system/status' })],
      [3, () => ({ path: '/api/client-settings', as: everyone() })],
      [5, () => ({ method: 'PUT', path: '/api/users/me/client-settings', body: spoiled(clientSettings()), as: everyone() })],
      [4, () => ({ method: 'PUT', path: '/api/client-settings/global', body: spoiled(clientSettings()) })],
      [2, () => ({ path: '/api/search-config' })],
      [5, () => ({ method: 'PUT', path: '/api/search-config', body: spoiled(searchConfig()) })],
      [6, () => ({ method: 'POST', path: '/api/search-config/test', body: spoiled(searchConfig()) })],
      [1, () => ({ path: '/api/runtime-info', as: everyone() })],
    ])();
  },
};

// --- Signing in with other services -------------------------------------------------
const PROVIDERS = ['github', 'linuxdo'];
const json = (body: unknown, status = 200): Answer => ({ status, headers: [['content-type', 'application/json']], body: typeof body === 'string' ? body : JSON.stringify(body) });
const FAILURES: Answer[] = [
  { fails: 'fetch failed' }, json('', 500), json('nope', 502), json({ error: 'bad_code', error_description: ' It is bad ' }, 400), json({ error: 'same', message: 'same' }, 401), json({ message: { error: 'deep' } }, 403), json({ error: { message: 'nested' } }, 400),
  json({ error: 'bad_verification_code', error_description: 'gone' }), json('null'), json([]), json('"x"'), json({}), json({ access_token: ' ' }), json([{ error: 'x' }], 404),
];
const profile = () => ({
  id: oneOf<unknown>([77, 77, 44, 55, 55, 66, 5, 1234, '88', ' ', null, 1e21, 1.5]), login: oneOf(['octo', 'Neu', 'a b!', '--x--', '北京', '', 'user', 'y'.repeat(80)]), username: oneOf(['user', 'linus', ' ', 'z.z']), name: oneOf([null, 'Name']),
});
export const oauth: Suite = {
  env: () => ({
    ...(chance(92) ? { GITHUB_OAUTH_CLIENT_ID: ' gh id ', GITHUB_OAUTH_CLIENT_SECRET: 's&cret' } : {}), ...(chance(92) ? { LINUXDO_OAUTH_CLIENT_ID: 'ld', LINUXDO_OAUTH_CLIENT_SECRET: 'ü:x' } : {}),
    ...(chance(25) ? { OAUTH_ALLOW_SIGNUP: oneOf(['false', ' No ', '0', 'yes', '']) } : {}), ...(chance(50) ? { OAUTH_DEFAULT_GROUP: oneOf(['1', ' Empty ', 'old', '3', '0', '99', 'nothing', '12345678901234567890']) } : {}),
    ...(chance(25) ? { OAUTH_SITE_URL: oneOf(['https://site.example/base//', 'https://site.example/']) } : {}), ...(chance(20) ? { GITHUB_OAUTH_REDIRECT_URI: 'https://r.example/cb?x=1', LINUXDO_OAUTH_REDIRECT_URI: 'https://r.example/cb' } : {}),
    ...(chance(15) ? { GITHUB_OAUTH_AUTHORIZE_URL: 'https://gh.example/auth?state=1&a=b&state=2&scope=x y', LINUXDO_OAUTH_USER_URL: 'https://ld.example/me' } : {}),
  }),
  answer: ({ method }) => chance(12) ? oneOf(FAILURES) : json(method === 'POST' ? { access_token: ' tök ', token_type: 'bearer' } : profile()),
  request: async world => {
    const [state] = await world.rows('SELECT state, provider FROM oauth_states ORDER BY rowid DESC LIMIT 1');
    return await weighted<() => Ask>([
      [1, () => ({ path: '/api/oauth/providers', as: [] })],
      [10, () => ({ path: `/api/oauth/${chance(95) ? oneOf(PROVIDERS) : 'other'}/start`, as: [], ...(chance(20) ? { headers: [['host', 'other.example:8788']] } : {}) })],
      [14, () => {
        const query = new URLSearchParams();
        if (chance(95)) query.append('code', oneOf(['c/ode', 'c/ode', 'c/ode', '']));
        if (chance(96)) query.append('state', state === undefined || chance(4) ? 'x' : state.state);
        if (chance(6)) query.append('error', oneOf(['denied', '']));
        if (chance(6)) query.append('error_description', oneOf(['It is denied & so', '']));
        if (chance(2)) query.append('code', 'again');
        return { path: `/api/oauth/${state === undefined || chance(5) ? oneOf([...PROVIDERS, 'other']) : state.provider}?${query}`, as: [], headers: chance(12) ? [['accept', 'Text/HTML,*/*']] : [] };
      }],
    ])();
  },
};
