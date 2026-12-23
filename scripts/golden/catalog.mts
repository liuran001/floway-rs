// Generates crates/gateway/catalog/tests/catalog.generated.json: databases with
// upstreams, their models, aliases and access rules, and what gateway/catalog
// lists and resolves from them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/catalog.mts [worlds] [seed] [file]

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chance, many, oneOf, pick, reseed, some } from './translate/random.mts';
import { repoRoot, ts } from './translate/setup.mts';
import { migrationsDir } from '../floway.mjs';

type Any = any;
const { createNodeSqliteDatabase } = await ts('../platforms/node/src/node-sqlite-database.ts');
const { applyMigrations } = await ts('../platforms/node/src/migrate.ts');
const { SqlRepo } = await ts('../gateway/repo/src/sql.ts');
const { loadModels, loadModelListingCatalog } = await ts('../gateway/catalog/src/models-load.ts');
const { mergeAliasesIntoModels } = await ts('../gateway/catalog/src/listing/alias.ts');
const { enumerateModelCandidates } = await ts('../gateway/catalog/src/upstreams/resolution.ts');
const { kindForEndpoints } = await ts('../upstreams/core/shared/src/endpoints.ts');

const WORLDS = Number(process.argv[2] ?? 12);
reseed(Number(process.argv[3] ?? 5));

const someOf = <T,>(items: readonly T[], percent = 50) => items.filter(() => chance(percent));
const atLeastOne = <T,>(items: readonly T[]) => { const kept = someOf(items); return kept.length > 0 ? kept : [oneOf(items)]; };
const IDS = ['gpt-5', 'gpt-5.2', 'gpt-5.10', 'gpt-4o', 'GPT-5', 'claude-opus-4-6', 'claude-haiku-4-5', 'vendor/gemini-3-pro', 'gemini-3-pro', '文-1', 'embed-3', 'o3'];
const CHAT = ['openaiChatCompletions', 'openaiResponses', 'anthropicMessages', 'geminiGenerateContent', 'openaiCompletions', 'openaiImagesGenerations', 'openaiImagesEdits'];
const OTHER = ['openaiEmbeddings', 'rerank', 'openaiAudioTranscriptions', 'decision'];
const EFFORTS = ['low', 'medium', 'high', 'xhigh'];
const MODALITIES = ['text', 'image'];
const reasoning = () => {
  const supported = atLeastOne(EFFORTS);
  return some({
    effort: [70, () => ({ supported, default: oneOf(supported) })],
    budget_tokens: [50, () => some({ min: [80, () => oneOf([0, 1024, 2048])], max: [80, () => oneOf([1024, 32000, 64000])] })],
    adaptive: [40, () => true],
    can_disable: [50, () => true],
  });
};
const generation = () => some({
  modalities: [50, () => ({ input: atLeastOne(MODALITIES), output: atLeastOne(MODALITIES) })],
  image_detail_original: [50, () => chance(60)],
  reasoning: [70, reasoning],
});
const limits = () => some({
  max_output_tokens: [70, () => oneOf([4096, 8192, 64000])],
  max_context_window_tokens: [70, () => oneOf([128000, 200000, 1000000])],
  max_prompt_tokens: [40, () => oneOf([100000, 128000.5])],
});
const SCOPES = [{ bindToUpstream: true }, { bindToUpstream: false, key: 'k' }, { bindToUpstream: true, key: 'k' }, { bindToUpstream: false, key: 'j' }];
const model = () => {
  const id = oneOf(IDS);
  const endpoints = Object.fromEntries((chance(80) ? atLeastOne(CHAT) : [oneOf(OTHER)]).map(key => [key, {}]));
  const kind = kindForEndpoints(endpoints);
  return {
    id,
    limits: limits(),
    kind,
    endpoints,
    upstreamModelId: `${id}@up`,
    opaqueBlobCompatibilityScope: chance(60) ? SCOPES[0] : oneOf(SCOPES),
    options: {},
    ...some({
      display_name: [60, () => `${id} name`],
      owned_by: [40, () => oneOf(['openai', 'x'])],
      created: [40, () => oneOf([1_700_000_000, 1_700_000_000.5, 0])],
      pricing: [40, () => ({ entries: [{ rates: { input_tokens: '0.000001', output_tokens: '0.00001' } }] })],
      ...(kind === 'generation' ? { generation: [75, generation] } : {}),
    }),
  };
};
// An upstream has one row for each id and kind.
const models = () => {
  const rows = new Map<string, Any>();
  for (const row of many(1 + pick(8), model)) rows.set(`${row.id} ${row.kind}`, row);
  return [...rows.values()];
};
const FORMS = ['unprefixed', 'prefixed'];
const UPSTREAMS = ['u1', 'u2', 'u3', 'u4', 'u5'];
const upstream = (id: string, sortOrder: number) => {
  const addressable = atLeastOne(FORMS);
  return {
    id, kind: oneOf(['custom', 'azure']), name: `Up ${id}`, enabled: chance(90), usageRefreshIntervalMinutes: 0, sortOrder,
    createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z',
    config: { url: id }, state: { secret: id }, optionOverrides: {},
    disabledPublicModelIds: chance(20) ? [oneOf(IDS)] : [],
    proxyFallbackList: chance(30) ? [{ id: 'direct_fetch' }] : [],
    modelPrefix: chance(50) ? null : { prefix: oneOf(['a/', 'B2/', 'vendor/']), addressable, listed: atLeastOne(addressable) },
    hue: pick(360),
  };
};
const rules = () => chance(40) ? {} : some({
  reasoning: [70, () => some({
    effort: [50, () => oneOf([...EFFORTS, 'max'])],
    budget_tokens: [40, () => oneOf([0, 2048, 0.5])],
    adaptive: [40, () => chance(60)],
    summary: [30, () => 'auto'],
  })],
  verbosity: [30, () => 'low'],
  serviceTier: [30, () => 'flex'],
});
const NAMES = ['fast', 'smart', 'Émile', 'emile', 'gpt-5', 'claude-opus-4-6', 'vendor/gemini-3-pro', 'zeta'];
const aliases = (addressable: string[]) => someOf(NAMES, 70).map((name, at) => ({
  id: `alias-${at}`, name, kind: chance(85) ? 'generation' : oneOf(['embedding', 'rerank']),
  selection: oneOf(['first-available', 'random']), displayName: chance(30) ? `The ${name}` : null, visibleInModelsList: chance(80),
  targets: many(1 + pick(4), () => ({ target_model_id: chance(85) ? oneOf(addressable) : 'gone', rules: rules() })),
  announcedMetadata: chance(75) ? null : some({ limits: [60, limits], generation: [60, generation] }),
  sortOrder: pick(3), createdAt: '2026-01-01T00:00:00.000Z', updatedAt: '2026-01-01T00:00:00.000Z',
}));

// The locale of the server's image, wherever this runs.
const { localeCompare } = String.prototype;
String.prototype.localeCompare = function (other) { return localeCompare.call(this, other, 'en'); };

// Random numbers are a sequence both sides know.
const START = 0x9e37_79b9;
let drawn = 0;
Math.random = () => (Math.imul(++drawn, START) >>> 0) / 2 ** 32;

const literal = (value: unknown) => value === null ? 'NULL' : typeof value === 'string' ? `'${value.replaceAll("'", "''")}'` : String(value);
const TABLES = ['users', 'groups', 'group_members', 'access_records', 'upstreams', 'upstream_models', 'model_aliases'];

const world = async () => {
  const db = createNodeSqliteDatabase(':memory:') as Any;
  await applyMigrations(db, migrationsDir);
  const repo = new SqlRepo(db, {} as Any);
  const users = [1, 2, 3].map(id => ({ id, username: `user${id}`, passwordHash: null, isAdmin: id === 1, createdAt: '2026-01-01T00:00:00.000Z', deletedAt: null }));
  for (const user of users) await repo.users.save(user);
  for (const [at, name] of ['Ops', 'Dev'].entries()) await repo.groups.create(name, at);
  for (const group of [1, 2]) for (const user of [2, 3]) if (chance(50)) await repo.groups.setMember(group, user, true);

  const addressable: string[] = [];
  for (const [at, id] of someOf(UPSTREAMS, 80).entries()) {
    const record = upstream(id, chance(80) ? at : 0);
    const rows = models();
    for (const row of rows) {
      addressable.push(row.id);
      if (record.modelPrefix !== null) addressable.push(record.modelPrefix.prefix + row.id);
    }
    await repo.upstreams.insert({ upstream: record, modelsWrite: { models: rows.map(row => ({ source: 'auto', model: row })), cacheAction: { kind: 'set-fresh', revision: 44, fetchedAt: 1 } } });
  }
  if (addressable.length === 0) addressable.push('gpt-5');
  for (const alias of aliases(addressable)) await repo.modelAliases.insert(alias);

  const rule = () => oneOf<() => Any>([
    () => ({ kind: 'upstreams' }),
    () => ({ kind: 'upstream', upstreamId: oneOf(UPSTREAMS) }),
    () => ({ kind: 'upstreamModel', upstreamId: oneOf(UPSTREAMS), model: { kind: 'exact', value: oneOf(addressable) } }),
    () => ({ kind: 'upstreamModel', upstreamId: oneOf(UPSTREAMS), model: { kind: 'regex', value: oneOf(['^gpt', '5', '/', 'a.*-']) } }),
  ])();
  for (let at = 0; at < 14; at++) {
    const principal = oneOf([{ kind: 'user', id: 2 }, { kind: 'user', id: 3 }, { kind: 'group', id: 1 }, { kind: 'group', id: 2 }]);
    try {
      await repo.accessRecords.save({ principal, scope: rule(), sortOrder: pick(4), values: { 'Model.Use': chance(65) } });
    } catch { /* The place is taken. */ }
  }

  const setup: string[] = [];
  for (const table of [...TABLES].reverse()) setup.push(`DELETE FROM ${table}`);
  for (const table of TABLES) {
    for (const row of (await db.prepare(`SELECT * FROM ${table} ORDER BY rowid`).all()).results) {
      setup.push(`INSERT INTO ${table} (${Object.keys(row).map(name => `"${name}"`).join(', ')}) VALUES (${Object.values(row).map(literal).join(', ')})`);
    }
  }

  const filter = () => chance(45) ? null : someOf(['gone', ...UPSTREAMS], 60).sort(() => chance(50) ? 1 : -1);
  const listings = [];
  for (const subject of users) {
    for (const upstreamIds of [null, filter(), chance(20) ? [] : filter()]) {
      const listing = await loadModelListingCatalog(subject, upstreamIds, repo);
      const surface = (entries: Any) => entries.map((entry: Any) => ({
        listed: entry.unlisted === undefined, id: entry.id, upstreams: entry.upstreams,
        contributions: entry.contributions.map(({ upstream, model }: Any) => [upstream.id, model.id, model.kind, model.display_name ?? null]),
      }));
      const all = mergeAliasesIntoModels({
        realModels: listing.realModels, aliases: listing.aliases, narrowTargets: false,
        gatewayAddressableModelIds: listing.gatewayAddressable, callerAddressableModelIds: listing.callerAddressable,
      });
      listings.push({
        user: subject.id, upstreamIds,
        models: await loadModels(subject, upstreamIds, repo),
        caller: surface(listing.callerAddressable), gateway: surface(listing.gatewayAddressable),
        targets: all.map((entry: Any) => [entry.id, entry.aliasedFrom?.targets ?? null]),
      });
    }
  }
  const queries = [];
  for (let at = 0; at < 30; at++) {
    const subject = oneOf(users);
    const query = {
      upstreamIds: filter(), randomizeUpstreams: chance(50),
      model: chance(45) ? oneOf(NAMES) : chance(90) ? oneOf(addressable) : 'gone',
      kind: chance(80) ? 'generation' : oneOf(['embedding', 'rerank', 'rerank']),
    };
    drawn = at;
    const { candidates, sawModel } = await enumerateModelCandidates({ subject, ...query, repo });
    queries.push({
      user: subject.id, ...query, drawn: at, sawModel,
      candidates: candidates.map(({ upstream, model, rules }: Any) => ({ upstream, model: [model.id, model.kind, model.upstreamModelId, model.limits], rules: rules ?? null })),
    });
  }
  return { setup, listings, queries };
};

const worlds = [];
for (let at = 0; at < WORLDS; at++) worlds.push(await world());
const file = process.argv[4] ?? join(repoRoot, 'crates/gateway/catalog/tests/catalog.generated.json');
const text = JSON.stringify(worlds);
writeFileSync(file, `${text}\n`);
console.log(`wrote ${worlds.length} databases to ${file} (${text.length} bytes)`);
