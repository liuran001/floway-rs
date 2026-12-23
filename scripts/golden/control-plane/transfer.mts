// Backups: what is exported, and imports of that with parts left out, renamed or
// damaged.

import { mutated } from '../upstreams/mutate.mts';
import { ts } from '../translate/setup.mts';
import { type Answer, type Ask, chance, model, oneOf, pick, SESSIONS, type Suite } from './harness.mts';
import { spoiled, weighted } from './people.mts';
import { upstreams } from './upstreams.mts';

const { EXPORT_VERSION } = await ts('../gateway/control-plane/src/schemas.ts');

type Any = any;
const CREATED = '2026-01-01T00:00:00.000Z';
const HOURS = ['2026-01-01T05', '2026-01-02T03'];
const LISTS = ['users', 'oauthIdentities', 'userTotp', 'userRecoveryCodes', 'userPasskeys', 'userPreferences', 'groups', 'accessRecords', 'apiKeys', 'upstreams', 'proxies', 'usage', 'searchUsage', 'upstreamMetrics', 'clientSettings', 'performance'];

const prepare = async (repo: Any, db: Any, dumps: Any) => {
  await upstreams.prepare!(repo, db, dumps);
  for (const userId of [2, 2, 5, 6]) await repo.userRecoveryCodes.insert({ userId, codeHash: `hash-${userId}-${pick(1000)}`, usedAt: chance(50) ? null : CREATED, createdAt: CREATED });
  for (const [at, userId] of [2, 5, 1].entries()) {
    await repo.userPasskeys.upsert({ userId, credentialId: `credential-${at}`, publicKey: 'AQID', counter: at, transports: at === 0 ? null : '["usb"]', aaguid: null, name: `Key ${at}`, rpId: 'floway.example', createdAt: CREATED, ...(at === 2 ? { deletedAt: CREATED } : { lastUsedAt: CREATED }) });
  }
  for (const keyId of ['k-user', 'k-admin', 'k-deleted']) {
    for (const hour of HOURS) {
      const where = { keyId, model: oneOf(['gpt-5', 'o4']), upstream: oneOf(['up-1', 'up-gone', null]), hour };
      await repo.usage.record({
        ...where, pricingSelector: oneOf([{}, { serviceTier: 'flex' }, { inputTokens: { operator: 'gt', value: 200_000 } }]), requests: 1 + pick(9),
        metrics: [{ metric: 'output_tokens', quantity: String(pick(5000)), unitPrice: oneOf(['0.00001', null]) }, { metric: 'input_tokens', quantity: '7', unitPrice: '0.00000125' }],
      });
      await repo.webSearchUsage.record({ backend: oneOf(['tavily', 'jina', 'microsoft-web-iq']), keyId, action: oneOf(['search', 'fetch_page']), hour, requests: 1 + pick(5) });
      const dimensions = { ...where, upstream: 'up-1', operation: oneOf(['chat', 'embeddings']), runtimeLocation: 'HKG' };
      await repo.performance.recordNeutral(dimensions);
      await repo.performance.recordZeroOutputError(dimensions);
      for (let at = 0; at < 3; at++) await repo.performance.recordSample({ ...dimensions, ttftMs: pick(4000), ...(at > 0 ? { tpotUs: pick(60_000) } : {}), success: at === 1 });
    }
  }
  for (const [at, name] of ['remaining', 'used'].entries()) await repo.upstreamMetrics.set({ upstreamId: 'up-1', name, labels: at === 0 ? {} : { window: '5h', n: 1.5, b: true, z: null }, timestamp: Date.UTC(2026, 0, 2, 3), value: at + 0.25 });
};

/** The last backup, which the next imports begin with. */
let backup: Any;

const some = (records: Any[], most: number) => records.filter(() => chance(Math.min(100, 100 * most / Math.max(1, records.length))));
/** A few records of each kind that still belong together. */
const smaller = (data: Any): Any => {
  const users = data.users.filter((user: Any) => user.id === 1 || chance(45));
  const ids = new Set(users.map((user: Any) => user.id));
  const owned = (records: Any[] = []) => records.filter(record => ids.has(record.userId));
  const groups = some(data.groups, 2).map(group => ({ ...group, memberIds: group.memberIds.filter((id: number) => ids.has(id)) }));
  const apiKeys = some(owned(data.apiKeys), 4);
  const proxies = data.proxies.filter(() => chance(85));
  const known = new Set(['direct_fetch', 'direct_connect', ...proxies.map((proxy: Any) => proxy.id)]);
  return {
    ...data, users, groups, apiKeys, proxies,
    oauthIdentities: owned(data.oauthIdentities), userTotp: owned(data.userTotp), userRecoveryCodes: owned(data.userRecoveryCodes), userPasskeys: owned(data.userPasskeys), userPreferences: owned(data.userPreferences),
    accessRecords: some(data.accessRecords.filter(({ principal }: Any) => principal.kind === 'user' ? ids.has(principal.id) : groups.some(group => group.id === principal.id)), 3),
    clientSettings: data.clientSettings.filter(({ scope, scopeId }: Any) => scope === 'user' ? ids.has(Number(scopeId)) : scope === 'global' || apiKeys.some(key => key.id === scopeId)),
    upstreams: some(data.upstreams, 3).map(upstream => chance(95) ? { ...upstream, proxy_fallback_list: upstream.proxy_fallback_list.filter(({ id }: Any) => known.has(id)) } : upstream),
    usage: some(data.usage, 2), searchUsage: some(data.searchUsage, 2), upstreamMetrics: some(data.upstreamMetrics, 1), ...(data.performance === undefined ? {} : { performance: some(data.performance, 2) }),
  };
};
const changed = (name: string, change: (record: Any) => Any) => (data: Any) => ({ ...data, [name]: (data[name] ?? []).map((record: Any) => chance(50) ? change(record) : record) });
const oneMore = (name: string, make: () => Any) => (data: Any) => ({ ...data, [name]: [...data[name] ?? [], make()] });
const mutatedMember = (record: Any, name: string) => ({ ...record, [name]: (mutated({ value: record[name] ?? null }) as Any).value });

/** Changes that an import can take. */
const EDITS: ((data: Any) => Any)[] = [
  data => data,
  changed('users', user => user.id === 1 ? { ...user, passwordHash: null } : ({ ...user, username: `${user.username}-${pick(3)}`, isAdmin: chance(50), ...(chance(50) ? { enabled: chance(50) } : {}), ...(chance(50) ? { passwordChangeRequired: true } : {}), passwordHash: oneOf([null, user.passwordHash, '$2b$10$abc', '$argon2id$x']) })),
  changed('users', user => user.id === 1 ? user : ({ ...user, deletedAt: oneOf([null, CREATED]) })),
  oneMore('users', () => ({ id: 20 + pick(3), username: `new-${pick(3)}`, passwordHash: null, isAdmin: false, createdAt: CREATED, deletedAt: null })),
  changed('oauthIdentities', identity => ({ ...identity, userId: oneOf([1, 2, identity.userId]) })),
  oneMore('oauthIdentities', () => ({ userId: 1, provider: oneOf(['github', 'x-1', 'X']), providerUserId: String(pick(80)), createdAt: CREATED })),
  changed('userTotp', totp => ({ userId: totp.userId, secret: ' secret ', createdAt: CREATED, ...(chance(50) ? { lastUsedStep: null, confirmedAt: null } : {}) })),
  changed('userRecoveryCodes', code => ({ userId: code.userId, codeHash: code.codeHash, createdAt: CREATED })),
  changed('userPasskeys', passkey => ({ ...passkey, userId: oneOf([1, passkey.userId]), counter: oneOf([undefined, null, 7]) })),
  changed('userPreferences', stored => ({ ...stored, preferences: mutated(stored.preferences) })),
  changed('groups', group => ({ ...group, name: oneOf(['team', 'TEAM', 'Fresh', ' x ', 'Team\0x', 'É', 'é'.repeat(64), 'é'.repeat(65)]), deletedAt: oneOf([null, null, CREATED]) })),
  oneMore('groups', () => ({ id: 8 + pick(3), name: oneOf(['team', 'New', 'Old']), hue: 1, createdAt: CREATED, deletedAt: null, memberIds: oneOf([[], [1], [1, 1], [1, 99]]) })),
  changed('accessRecords', record => ({ ...record, sortOrder: pick(4), values: oneOf([record.values, { 'Model.Use': true }, {}]) })),
  changed('apiKeys', key => ({ ...key, dumpRetentionSeconds: oneOf([null, 3600, 0, 1.5, 1e12]), upstreamIds: oneOf([null, ['up-1', 'x'], [], ['a', 'a'], ['']]) })),
  changed('apiKeys', key => ({ ...key, id: oneOf([key.id, `${key.id}-2`]), key: oneOf([key.key, `${key.key}-2`]), serverSecret: oneOf([key.serverSecret, 'b7'.repeat(32), 'B7'.repeat(32)]) })),
  changed('upstreams', upstream => ({ ...upstream, sort_order: oneOf([0, 1.5, -3, 1e300]), enabled: chance(50), ...(chance(20) ? { id: `${upstream.id}-new` } : {}) })),
  changed('upstreams', upstream => ({ ...upstream, option_overrides: oneOf([{}, { instructionRole: 'system' }, { x: 1 }]), model_prefix: oneOf([null, undefined, { prefix: 'a/', addressable: ['prefixed'], listed: ['prefixed'] }, { prefix: '' }]), disabled_public_model_ids: oneOf([undefined, ['gpt-5'], ['b', 'a', 'a'], [1]]) })),
  changed('upstreams', upstream => ({ ...upstream, proxy_fallback_list: oneOf([undefined, [], [{ id: 'p-2', colos: ['hkg', ' '] }], [{ id: 'direct_fetch' }], [{ id: 'gone' }], [{ id: 1 }], [{ id: 'p-1', colos: 'x' }], [1]]) })),
  changed('upstreams', upstream => ({ ...upstream, kind: oneOf([upstream.kind, 'other-plugin', 'custom', 'A']), state: oneOf([upstream.state, null, undefined, { a: 1 }]) })),
  changed('upstreams', upstream => ({ ...upstream, manual_models: oneOf([undefined, null, [], [{ upstreamModelId: 'own', kind: 'generation', endpoints: { openaiChatCompletions: {} } }], [{ upstreamModelId: '' }]]) })),
  changed('proxies', proxy => ({ ...proxy, url: oneOf([proxy.url, 'http://new.example:1', 'x://y', 'nothing', 'socks5://a.example']), dial_timeout_seconds: oneOf([null, 5, 0, 1.5, '5', undefined]) })),
  oneMore('proxies', () => ({ id: oneOf(['p-9', 'direct_fetch', ' p-8 ']), name: 'More', url: 'http://more.example:80', dial_timeout_seconds: null })),
  changed('usage', record => ({ ...record, metrics: oneOf([[], record.metrics, [...record.metrics, record.metrics[0]], [{ metric: 'x' }], [{ metric: 'input_tokens', quantity: '-1', unitPrice: null }], [{ metric: 'input_tokens', quantity: '01.50', unitPrice: '2' }], [{ metric: 'input_tokens', quantity: 5, unitPrice: null }], [{ metric: 'input_tokens' }], [1]]) })),
  changed('usage', record => ({ ...record, upstream: oneOf([null, 'openai:x', 'copilot:y', 'up-2']), pricingSelector: oneOf([{}, { serviceTier: 'x' }, { serviceTier: '' }, { other: 1 }, { inputTokens: { operator: 'gte', value: 5 } }, { inputTokens: 5 }]) })),
  changed('searchUsage', record => ({ ...record, requests: oneOf([0, 1.5, -1, 9_007_199_254_740_991]), backend: oneOf([record.backend, 'disabled', 'x']) })),
  changed('upstreamMetrics', record => ({ ...record, labels: oneOf([{}, { b: 1, a: 'x' }, { a: {} }, { '': 1 }, 1]), value: oneOf([1, -1.5, '1']) })),
  changed('clientSettings', record => ({ ...record, scopeId: oneOf([record.scopeId, 'global', '1', '01', 'k-gone', 'x']), scope: oneOf([record.scope, 'global', 'user', 'key', 'x']) })),
  oneMore('clientSettings', () => ({ scope: oneOf(['global', 'user', 'key']), scopeId: oneOf(['global', '1', '99', 'k-admin']), settings: oneOf([{}, { randomizeUpstreams: true }, { x: 1 }]) })),
  changed('performance', record => ({ ...record, ...oneOf([{ requests: 1 }, { tpotSamples: 99 }, { buckets: [] }, { buckets: [...record.buckets, record.buckets[0] ?? 1] }, { upstream: 'openai:x' }, { operation: oneOf(['x', { chat: null }, 'rerank']) }, { buckets: [{ metric: 'ttft_ms', lower: 5, upper: 5, count: 1 }] }, { buckets: [{ metric: 'ttft_ms', lower: 5, upper: null, count: record.ttftSamplesOk + record.errorsWithOutput }] }]) })),
  data => ({ ...data, performance: oneOf([undefined, null, []]), performanceIncluded: oneOf([true, false, null]) }),
  data => ({ ...data, siteSettings: oneOf([null, undefined, { siteName: ' Mine ' }, { siteName: null, announcement: ' ' }, { siteName: 'x'.repeat(65) }, { siteName: null, more: 1 }, { ...data.siteSettings, requestLogs: { ...data.siteSettings?.requestLogs, retentionDays: oneOf([0, 1, 1.5, 9999]) } }]) }),
  data => ({ ...data, siteSettings: mutated(data.siteSettings) }),
  data => ({ ...data, searchConfig: mutated(data.searchConfig) }),
];

/** A backup with something wrong in one record. */
const damaged = (data: Any): Any => {
  const name = oneOf(LISTS);
  const records = data[name] ?? [];
  if (records.length === 0 || chance(8)) return { ...data, [name]: oneOf([undefined, null, {}, 'x', [null], [[]], [1], [{}]]) };
  const at = pick(records.length);
  const made = chance(12) ? [...records, records[at]] : records.map((record: Any, index: number) => index === at ? mutatedMember(record, oneOf(Object.keys(record))) : record);
  return { ...data, [name]: made };
};

const received = (ask: Ask, status: number, body: Any) => {
  if (ask.path.startsWith('/api/export') && status === 200) backup = body;
};
const exported = (): Ask => ({ path: `/api/export${oneOf(['?include_performance=1', '?include_performance=1', '', '?include_performance=true', '?include_performance=1&include_performance=1'])}`, as: SESSIONS.key! });
const imported = (): Ask => {
  let data = structuredClone(backup.data);
  if (chance(90)) data = smaller(data);
  for (let left = oneOf([0, 1, 1, 2, 3]); left > 0; left--) data = oneOf(EDITS)(data);
  if (chance(25)) data = damaged(data);
  const body = { version: EXPORT_VERSION, mode: chance(35) ? 'replace' : 'merge', data: JSON.parse(JSON.stringify(data)) };
  return {
    method: 'POST', path: '/api/import', as: oneOf([SESSIONS.key!, SESSIONS.key!, SESSIONS.key!, SESSIONS.key!, SESSIONS.admin!, SESSIONS.user!]),
    body: chance(94) ? body : spoiled({ ...body, ...oneOf([{ version: 37 }, { mode: 'x' }, { data: undefined }, { data: [] }, {}]) }),
  };
};

export const transfer: Suite = {
  prepare,
  received,
  reset: () => { backup = undefined; },
  // The models that upstreams list after an import, by their addresses alone:
  // several are asked at the same time.
  answer: (sent): Answer => sent.method === 'CONNECT' ? sent.url.endsWith(':1080') ? { fails: 'refused' } : {} : sent.url.endsWith('/v1/models')
    ? { status: 200, headers: [['content-type', 'application/json']], body: JSON.stringify({ object: 'list', data: [model('gpt-5'), { id: 'listed' }] }) }
    : { status: 404, headers: [['content-type', 'application/json']], body: '{"error":"none"}' },
  request: async () => backup === undefined ? exported() : weighted<() => Ask>([[12, exported], [88, imported]])(),
};
