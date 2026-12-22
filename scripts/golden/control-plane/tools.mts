// The leases of Agent Setup and their scripts, recorded requests and the model
// list.

import { type Ask, chance, model, oneOf, pick, SESSIONS, type Suite, type World } from './harness.mts';
import { spoiled, weighted } from './people.mts';

type Any = any;
const NOW = Date.UTC(2026, 0, 2, 3, 59);
const DAY = 86_400_000;
const bytes = (text: string) => new Uint8Array(Buffer.from(text));

// --- Recorded requests ------------------------------------------------------------
const PATHS = ['/v1/responses', '/v1/chat/completions', '/v1/É'];
const UPSTREAMS = [null, { id: 'up-1', name: 'Up up-1', kind: 'custom', hue: 0 }, { id: 'up-2', name: 'Up up-2', kind: 'custom', hue: 40 }, { id: 'up-gone', name: 'Gone', kind: 'azure', hue: 1 }];
const metadata = (id: string, completedAt: number) => ({
  id, startedAt: completedAt - pick(5000), completedAt, method: 'POST', path: oneOf(PATHS), status: oneOf([200, 200, 400, 502, null]), model: oneOf([null, 'gpt-5', 'Claude']),
  inputTokens: oneOf([null, 12]), outputTokens: oneOf([null, 3]), requestBytes: pick(500), responseBytes: pick(500), durationMs: pick(5000), ttftMs: oneOf([null, 12.5]),
  error: oneOf([null, null, { kind: 'gateway' }, { kind: 'upstream' }, { kind: 'failed', reason: 'Broken PIPE' }]), targetApi: oneOf([null, 'openaiResponses']), upstream: oneOf(UPSTREAMS),
});
const text = () => oneOf(['', '{"a":[1.0,"é"]}', 'plain', '\u0001']);
const recorded = (id: string, completedAt: number) => {
  const request = bytes(text());
  return {
    meta: metadata(id, completedAt),
    request: { method: 'POST', path: '/v1/x', headers: [['content-type', 'application/json']], body: { encoding: 'identity', bytes: request, decodedByteLength: request.length } },
    response: {
      status: 200, headers: [['content-type', oneOf(['application/json', 'image/png'])]],
      body: oneOf([{ type: 'none' }, { type: 'bytes', body: bytes(text()) }, { type: 'stream', events: [{ ts: 5, frame: { type: 'event', event: { type: 'delta', n: 1.5 } } }, { ts: 6, frame: { type: 'done' } }] }]),
    },
  };
};
const dumpId = (at: number) => `dump-${String(at).padStart(2, '0')}`;

const NAMES = ["sk'; rm -rf /", 'tab\tand\u001b[31m red\u007f', '$(id) `id`', '名字'];
const text_ = () => oneOf([null, null, 'gpt-5', "o'4", '$HOME `x` "y"', 'line\nbreak', 'é']);
const configuration = (apiKeyId: string) => ({
  apiKeyId,
  claudeCode: {
    model: text_(), defaultFableModel: text_(), defaultOpusModel: text_(), defaultSonnetModel: text_(), defaultHaikuModel: text_(), effortLevel: oneOf([null, 'low', 'xhigh']), cleanupPeriodDays: oneOf([null, 180, 365, 99999]),
    optOutAiAttribution: chance(50), disableAutoMemory: chance(50), disableAgentView: chance(50), disableArtifact: chance(50), modelDiscovery: chance(50),
  },
  codex: { model: text_(), reasoningEffort: text_() },
  pi: { model: text_(), provider: oneOf(['', 'floway', 'my.gate-1']), thinkingLevel: oneOf([null, 'off', 'max']), retry: { enabled: oneOf([null, true, false]), maxRetries: oneOf([null, 0, 5, 9_007_199_254_740_991]) } },
  omp: { model: text_(), provider: oneOf(['', 'other']), retry: { enabled: oneOf([null, true, false]), maxRetries: oneOf([null, 3]) } },
});
const TOKENS = Array.from({ length: 12 }, (_, at) => `${String.fromCharCode(97 + at)}`.repeat(42) + (at % 2 === 0 ? '-' : '_'));

const prepare = async (repo: Any, db: Any, dumps: Any) => {
  await db.exec("UPDATE api_keys SET dump_retention_seconds = 864000 WHERE id IN ('k-dump', 'k-admin')");
  for (const [at, name] of NAMES.entries()) {
    await repo.apiKeys.save({ id: `k-name-${at}`, userId: 1 + at % 2, name, key: `sk-it's-${at}`, serverSecret: `b${at}`.repeat(32), createdAt: '2026-01-01T00:00:00.000Z', upstreamIds: null, enabled: true, deletedAt: null, dumpRetentionSeconds: null });
  }
  for (let at = 0; at < 40; at++) {
    // Several of the same millisecond, and some past their retention.
    await dumps.put(oneOf(['k-dump', 'k-dump', 'k-admin', 'k-user']), recorded(dumpId(at), NOW - oneOf([0, 0, 60_000, 60_000, pick(DAY), pick(12 * DAY)])));
  }
  for (const [at, token] of TOKENS.entries()) {
    const [userId, keys]: [number, string[]] = oneOf([[1, ['k-admin', 'k-name-0', 'k-name-2']], [2, ['k-user', 'k-dump', 'k-name-1', 'k-name-3', 'k-name-3']], [2, ['k-deleted', 'k-admin', 'k-off']], [6, ['k-user']], [4, ['k-disabled']]]);
    const now = NOW - pick(10_000);
    await repo.agentSetup.insertForUser({ userId, token, configurationJson: at === 5 ? '{"apiKeyId":""}' : JSON.stringify(configuration(oneOf(keys))), now, expiresAt: at === 7 ? NOW : NOW + DAY });
  }
  const now = '2026-01-01T00:00:00.000Z';
  const prefixed = async (id: string, sortOrder: number, modelPrefix: object, ids: string[]) => await repo.upstreams.insert({
    upstream: {
      id, kind: 'custom', name: `Prefixed ${id}`, enabled: true, usageRefreshIntervalMinutes: 0, sortOrder, createdAt: now, updatedAt: now, state: null, optionOverrides: {}, disabledPublicModelIds: [], proxyFallbackList: [{ id: 'direct_fetch' }], modelPrefix, hue: 300,
      config: { baseUrl: `https://${id}.example`, apiKey: `key-${id}`, authStyle: 'bearer', endpoints: ['openaiChatCompletions'], modelsFetch: { enabled: true, endpoint: null }, manualModels: [] },
    },
    modelsWrite: { models: ids.map(name => ({ source: 'auto', model: model(name, { display_name: `The ${name}`, created: 1_700_000_000, limits: { max_output_tokens: 1000 } }) })), cacheAction: { kind: 'set-fresh', revision: 44, fetchedAt: 1 } },
  });
  await prefixed('up-4', 3, { prefix: 'four/', addressable: ['unprefixed', 'prefixed'], listed: ['prefixed'] }, ['gpt-5', 'claude-4']);
  await prefixed('up-5', 4, { prefix: 'five/', addressable: ['unprefixed', 'prefixed'], listed: ['unprefixed'] }, ['gemini', 'claude-4']);
};

// --- Requests ---------------------------------------------------------------------
const everyone = () => oneOf([SESSIONS.admin!, SESSIONS.admin!, SESSIONS.user!, SESSIONS.user!, SESSIONS.user!, SESSIONS.careful!, SESSIONS.nobody!, SESSIONS.key!, SESSIONS.apiKey!]);
const search = (fields: Record<string, () => unknown>, percent: number) => {
  const given = Object.entries(fields).filter(() => chance(percent)).map(([name, value]) => [name, String(value())]);
  return `?${new URLSearchParams(given)}`;
};
const filters = { q: () => oneOf(['', ' GPT ', 'up up-2', '502', 'broken pipe', 'É', 'gateway', 'x'.repeat(201)]), failures: () => oneOf(['true', 'true', 'false', '1']) };
const recordings = {
  ...filters,
  limit: () => oneOf([1, 3, 200, 201, 0, '', 'x', '1e1', ' 4 ', '2.5']),
  before: () => oneOf([dumpId(pick(40)), dumpId(pick(40)), 'x', '']),
};
const keyId = () => oneOf(['k-dump', 'k-dump', 'k-dump', 'k-admin', 'k-admin', 'k-user', 'k-x']);
const FILES = ['claude.sh', 'claude.ps1', 'codex.sh', 'codex.ps1', 'pi.sh', 'pi.ps1', 'pi.js', 'omp.sh', 'omp.ps1', 'omp.js'];
const token = (world: World) => world.one('SELECT token FROM agent_setup', ['x', 'z'.repeat(43), `${'z'.repeat(43)}more`]);

const script = async (world: World): Promise<Ask> => {
  const file = chance(92) ? oneOf(FILES) : oneOf(['claude.js', 'pi', '', 'pi.sh/', 'pi.sh/x', 'CLAUDE.sh', 'pi%2Esh']);
  const given = await token(world);
  const path = `/api/setup/${chance(5) ? given.replace(/^./, (first: string) => `%${first.charCodeAt(0).toString(16)}`) : given}${chance(98) ? `/${file}` : ''}`;
  return { method: chance(88) ? 'GET' : oneOf(['HEAD', 'POST', 'OPTIONS', 'PUT']), path, as: chance(90) ? [] : everyone() };
};

export const tools: Suite = {
  prepare,
  request: async world => await weighted<() => Promise<Ask> | Ask>([
    [30, () => script(world)],
    [12, async () => ({ method: 'POST', path: '/api/setup', body: spoiled({ apiKeyId: await world.one('SELECT id FROM api_keys', ['k-x']) }), as: everyone() })],
    [14, async () => {
      const [lease] = (await world.rows('SELECT * FROM agent_setup')).filter(() => chance(20));
      const keys = await world.rows(`SELECT id FROM api_keys WHERE user_id = ${lease?.user_id ?? 2}`);
      const body = { token: lease?.token ?? 'x', configuration: configuration(oneOf([...keys.map(({ id }) => id), 'k-x'])), expectedRevision: chance(80) ? lease?.configuration_revision ?? 0 : oneOf([0, 1, 2, -1]) };
      return { method: 'PUT', path: '/api/setup', body: spoiled(body), as: chance(85) ? { 1: SESSIONS.admin!, 2: SESSIONS.user! }[lease?.user_id as number] ?? everyone() : everyone() };
    }],
    [6, async () => ({ method: 'POST', path: '/api/setup/heartbeat', body: spoiled({ token: await token(world) }), as: everyone() })],
    [16, () => ({ path: `/api/dump/keys/${keyId()}/records${search(recordings, 25)}`, as: everyone() })],
    [14, async () => {
      const [found] = (await world.rows("SELECT key_id, id FROM dump_records WHERE key_id != 'k-user'")).filter(() => chance(15));
      const [key, id] = chance(90) && found !== undefined ? [found.key_id, found.id] : [keyId(), dumpId(pick(41))];
      return { path: `/api/dump/keys/${key}/records/${id}`, as: chance(90) ? key === 'k-admin' ? SESSIONS.admin! : SESSIONS.user! : everyone() };
    }],
    [10, () => {
      const key = keyId();
      const session = chance(30) ? '&session=s-user' : '';
      return {
        path: `/api/dump/keys/${key}/stream${search(filters, 30)}${session}`, as: session === '' ? everyone() : [],
        published: { [key]: Array.from({ length: pick(5) }, (_, at) => metadata(`new-${at}`, world.now)) },
      };
    }],
    [14, () => ({ path: `/api/models${search({ aliases: () => oneOf(['true', 'false', 'x']), include_unlisted: () => oneOf(['true', 'true', 'false']) }, 45)}`, as: everyone() })],
    [2, async () => ({ method: 'DELETE', path: `/api/keys/${await world.one("SELECT id FROM api_keys WHERE id LIKE 'k-name%'")}`, as: SESSIONS.admin! })],
  ])(),
};
