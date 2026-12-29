// Turns the data of a New API server into a backup that the dashboard of Floway
// imports. It reads and writes files only and changes neither server.
// docs/migrate-from-new-api.md is the way around it.
//
// Usage: node scripts/from-new-api.mjs <New API data> <Floway backup> <output> [--enable-restricted]
//   <New API data>       the SQLite file (one-api.db), or a directory with a
//                        `<table>.jsonl` for each table in TABLES
//   <Floway backup>      an export of the new Floway server, which gives what
//                        New API has no counterpart of
//   --enable-restricted  leave tokens enabled whose limits Floway cannot keep

import { randomBytes } from 'node:crypto';
import { existsSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

const TABLES = ['channels', 'tokens', 'users', 'two_fas', 'two_fa_backup_codes'];
/** What older versions of New API may not have. */
const OPTIONAL_TABLES = new Set(['two_fas', 'two_fa_backup_codes']);

/** The backup format this writes: `EXPORT_VERSION` of the control plane. */
const BACKUP_VERSION = 39;
const PRIMARY_ADMIN = 1;

// https://github.com/QuantumNous/new-api/blob/v1.0.0-rc.53/common/constants.go
const ENABLED = 1;
const ROLE_ADMIN = 10;
const ROLE_ROOT = 100;

const underV1 = { chat: '/v1/chat/completions', embeddings: '/v1/embeddings', images: '/v1/images/generations' };

/**
 * The channels that become Custom upstreams, by their type: where they are
 * when the channel does not say, and their paths where those are not OpenAI's.
 * https://github.com/QuantumNous/new-api/blob/v1.0.0-rc.53/constant/channel.go
 * and `GetRequestURL` of the adaptors in relay/channel there.
 */
const CHANNELS = {
  1: { base: 'https://api.openai.com' },
  14: { base: 'https://api.anthropic.com', endpoint: 'anthropicMessages', authStyle: 'x-api-key' },
  17: { base: 'https://dashscope.aliyuncs.com', paths: { chat: '/compatible-mode/v1/chat/completions', embeddings: '/compatible-mode/v1/embeddings' } },
  20: { base: 'https://openrouter.ai/api' },
  24: { base: 'https://generativelanguage.googleapis.com', endpoint: 'geminiGenerateContent', authStyle: 'x-goog-api-key' },
  25: { base: 'https://api.moonshot.cn' },
  26: { base: 'https://open.bigmodel.cn', paths: { chat: '/api/paas/v4/chat/completions', embeddings: '/api/paas/v4/embeddings', images: '/api/paas/v4/images/generations' } },
  27: { base: 'https://api.perplexity.ai', paths: { chat: '/chat/completions' } },
  40: { base: 'https://api.siliconflow.cn' },
  42: { base: 'https://api.mistral.ai' },
  43: { base: 'https://api.deepseek.com' },
  45: { base: 'https://ark.cn-beijing.volces.com', paths: { chat: '/api/v3/chat/completions', embeddings: '/api/v3/embeddings', images: '/api/v3/images/generations' } },
  46: { base: 'https://qianfan.baidubce.com', paths: { chat: '/v2/chat/completions', embeddings: '/v2/embeddings', images: '/v2/images/generations' } },
  47: {},
  48: { base: 'https://api.x.ai' },
  59: {},
  60: {},
};

/** `ChannelSpecialBases`: names that stand for a base URL. */
const SPECIAL_BASES = {
  'glm-coding-plan': 'https://open.bigmodel.cn/api/coding/paas/v4',
  'glm-coding-plan-international': 'https://api.z.ai/api/coding/paas/v4',
  'kimi-coding-plan': 'https://api.kimi.com/coding/v1',
  'doubao-coding-plan': 'https://ark.cn-beijing.volces.com/api/coding/v3',
};

const fail = message => {
  console.error(message);
  process.exit(1);
};

const { positionals, values: args } = parseArgs({
  allowPositionals: true,
  options: { 'enable-restricted': { type: 'boolean', default: false } },
});
if (positionals.length !== 3) {
  fail('usage: node scripts/from-new-api.mjs <New API data> <Floway backup> <output> [--enable-restricted]');
}
const [source, backupPath, output] = positionals;
if (existsSync(output)) fail(`${output} exists already`);

// --- Reading ---

const readDatabase = async path => {
  const { DatabaseSync } = await import('node:sqlite');
  const db = new DatabaseSync(path, { readOnly: true });
  try {
    const known = new Set(db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map(row => row.name));
    return Object.fromEntries(TABLES.filter(table => known.has(table)).map(table => [table, db.prepare(`SELECT * FROM "${table}"`).all()]));
  } finally {
    db.close();
  }
};

const readLines = directory => Object.fromEntries(
  TABLES.map(table => [table, join(directory, `${table}.jsonl`)])
    .filter(([, path]) => existsSync(path))
    .map(([table, path]) => [table, readFileSync(path, 'utf8').split('\n').filter(line => line.trim() !== '').map(line => JSON.parse(line))]),
);

const tables = statSync(source).isDirectory() ? readLines(source) : await readDatabase(source);
const missing = TABLES.filter(table => !tables[table] && !OPTIONAL_TABLES.has(table));
if (missing.length > 0) fail(`${source} has no ${missing.join(', ')}: is it the data of a New API server?`);
// Deleted rows stay in the tables.
const rows = table => (tables[table] ?? []).filter(row => !row.deleted_at).sort((a, b) => a.id - b.id);

const backup = JSON.parse(readFileSync(backupPath, 'utf8'));
if (backup.version !== BACKUP_VERSION) fail(`${backupPath} has format ${backup.version}, and this script writes ${BACKUP_VERSION}`);
const { data } = backup;
if (data.users.length !== 1 || data.upstreams.length > 0 || data.apiKeys.length > 0 || data.groups.length > 0) {
  fail(`${backupPath} is of a server in use; start from a new one, which has only its administrator`);
}

// --- Converting ---

const notes = new Map();
const note = (heading, line) => notes.set(heading, [...(notes.get(heading) ?? []), line]);

const list = text => [...new Set((text ?? '').split(',').map(part => part.trim()).filter(Boolean))];
const json = (value, otherwise) => {
  if (value === null || value === undefined || value === '') return otherwise;
  return typeof value === 'string' ? JSON.parse(value) : value;
};
// Seconds since 1970, a time in SQL's spelling, or neither.
const iso = value => {
  const time = typeof value === 'number' ? new Date(value * 1000) : new Date(value ?? Number.NaN);
  return Number.isNaN(time.getTime()) || time.getTime() <= 0 ? new Date().toISOString() : time.toISOString();
};
const hue = index => (index * 137) % 360;

// Floway 0.1.0 reads argon2id hashes in the alphabet of base64url only, later
// versions in either.
const passwordHash = hash => (hash?.startsWith('$argon2id$') ? hash.replaceAll('+', '-').replaceAll('/', '_') : hash || null);

/** `Channel.GetKeys`. */
const channelKeys = channel => {
  const text = (channel.key ?? '').trim();
  if (!json(channel.channel_info, {}).is_multi_key) return [text];
  if (text.startsWith('[')) return JSON.parse(text).map(key => (typeof key === 'string' ? key : JSON.stringify(key)));
  return text.split('\n').map(key => key.trim());
};

const kindOfModel = id => {
  const name = id.toLowerCase();
  if (/rerank|(^|[-/])tts|speech|sora|veo-|video|suno|kling|midjourney|^mj_/.test(name)) return null;
  if (/embed|(^|\/)bge-|(^|\/)m3e/.test(name)) return 'embeddings';
  if (/whisper|transcribe/.test(name)) return 'transcriptions';
  if (/dall-e|gpt-image|qwen-image|z-image|flux|^wanx?2|seedream|imagen/.test(name)) return 'images';
  return 'chat';
};

/** Where a channel is, and with which paths; null for one to set up by hand. */
const place = channel => {
  const url = (channel.base_url ?? '').trim().replace(/\/+$/, '');
  if (Object.hasOwn(SPECIAL_BASES, url)) {
    return { base: SPECIAL_BASES[url], paths: { chat: '/chat/completions', embeddings: '/embeddings', images: '/images/generations' } };
  }
  // The URL of a "custom" channel is that of the request itself.
  if (channel.type === 8) {
    if (!URL.canParse(url) || url.includes('{model}')) return null;
    const { origin, pathname, search } = new URL(url);
    return search === '' && pathname !== '/' ? { base: origin, paths: { chat: pathname } } : null;
  }
  const known = CHANNELS[channel.type];
  const base = url || known?.base;
  return known && base ? { ...known, base } : null;
};

const convertModels = (channel, { base, endpoint, paths = underV1 }) => {
  const mapping = json(channel.model_mapping, {});
  const models = [];
  const left = [];
  for (const id of list(channel.models)) {
    const kind = kindOfModel(id);
    let model;
    if (kind === 'chat' && endpoint) model = { kind: 'generation', endpoints: { [endpoint]: {} } };
    else if (kind === 'chat' && base === 'https://api.openai.com') {
      model = { kind: 'generation', endpoints: { openaiChatCompletions: {}, openaiResponses: {} } };
    } else if (kind === 'chat') model = { kind: 'generation', endpoints: { openaiChatCompletions: {} } };
    else if (kind === 'embeddings' && !endpoint && paths.embeddings) model = { kind: 'embedding', endpoints: { openaiEmbeddings: {} } };
    else if (kind === 'images' && !endpoint && paths.images) model = { kind: 'generation', endpoints: { openaiImagesGenerations: {} } };
    else if (kind === 'transcriptions' && paths === underV1 && !endpoint) model = { kind: 'transcription', endpoints: { openaiAudioTranscriptions: {} } };
    if (!model) {
      left.push(id);
      continue;
    }
    // A mapping may lead to a name that is mapped itself.
    let upstreamModelId = id;
    for (const seen = new Set(); mapping[upstreamModelId] && !seen.has(upstreamModelId);) {
      seen.add(upstreamModelId);
      upstreamModelId = mapping[upstreamModelId];
    }
    models.push({ ...model, upstreamModelId, ...(upstreamModelId === id ? {} : { publicModelId: id }) });
  }
  return { models, left };
};

const pathOverrides = ({ paths }) => paths && {
  pathOverrides: Object.fromEntries([
    ['/chat/completions', paths.chat],
    ['/embeddings', paths.embeddings],
    ['/images/generations', paths.images],
  ].filter(([, path]) => path)),
};

const channels = rows('channels');
const groupsOf = channel => list(channel.group || 'default');
/** `{ id, groups }` of the upstreams, in the order in which they are tried. */
const upstreams = [];
const byHand = [];
for (const channel of channels.toSorted((a, b) => (b.priority ?? 0) - (a.priority ?? 0) || a.id - b.id)) {
  const label = `${channel.id} ${channel.name} (type ${channel.type})`;
  const where = place(channel);
  if (!where) {
    byHand.push(channel);
    note('Channels to add by hand', label);
    continue;
  }
  const { models, left } = convertModels(channel, where);
  if (left.length > 0) note('Models that were left out, by channel', `${label}: ${left.join(', ')}`);
  if (json(channel.param_override, null) || json(channel.header_override, null)) note('Channels whose parameter or header overrides were left out', label);
  const { multi_key_status_list: statuses } = json(channel.channel_info, {});
  const keys = channelKeys(channel);
  keys.forEach((apiKey, index) => {
    const id = keys.length === 1 ? `newapi-${channel.id}` : `newapi-${channel.id}-${index + 1}`;
    upstreams.push({ id, groups: groupsOf(channel) });
    data.upstreams.push({
      id,
      kind: 'custom',
      name: keys.length === 1 ? channel.name || id : `${channel.name || `newapi-${channel.id}`} #${index + 1}`,
      enabled: channel.status === ENABLED && (statuses?.[index] ?? ENABLED) === ENABLED && models.length > 0,
      sort_order: data.upstreams.length,
      created_at: iso(channel.created_time),
      updated_at: iso(channel.created_time),
      usage_refresh_interval_minutes: 0,
      hue: hue(channel.id),
      model_prefix: null,
      option_overrides: {},
      disabled_public_model_ids: [],
      proxy_fallback_list: [],
      config: {
        apiKey,
        baseUrl: where.base,
        endpoints: { [where.endpoint ?? 'openaiChatCompletions']: {} },
        ...pathOverrides(where),
        ingressHeadersRules: [],
        // New API offers the models that the channel names, not what it lists.
        modelsFetch: { enabled: false, authStyle: where.authStyle ?? 'bearer' },
      },
      state: null,
      manual_models: models,
    });
  });
}

// The root account becomes the administrator that Floway has already, and
// nobody else may take that account's number.
const users = rows('users');
const root = users.find(user => user.role === ROLE_ROOT);
if (!root) fail('no root account in users');
let nextId = Math.max(...users.map(user => user.id)) + 1;
const userIds = new Map([[root.id, PRIMARY_ADMIN]]);
const names = new Set(data.users.map(user => user.username.toLowerCase()));
for (const user of users) {
  if (user === root) continue;
  const id = user.id === PRIMARY_ADMIN ? nextId++ : user.id;
  userIds.set(user.id, id);
  let username = user.username;
  if (!/^[a-zA-Z0-9_.-]{1,64}$/.test(username) || names.has(username.toLowerCase())) {
    username = `user-${id}`;
    while (names.has(username)) username += '_';
    note('Accounts with a new name, since Floway takes letters, digits and _ . - only', `${user.username} -> ${username}`);
  }
  names.add(username.toLowerCase());
  if (user.role >= ROLE_ADMIN) note('Administrators, who are now ordinary accounts: promote whom you want to see all keys', username);
  data.users.push({
    id,
    username,
    passwordHash: passwordHash(user.password),
    isAdmin: false,
    enabled: user.status === ENABLED,
    createdAt: iso(user.created_at),
    deletedAt: null,
  });
}
for (const user of users) {
  const userId = userIds.get(user.id);
  for (const [provider, account] of [['github', user.github_id], ['linuxdo', user.linux_do_id]]) {
    if (!account) continue;
    // Old versions stored the login name of GitHub, which others can take over.
    if (/^\d+$/.test(account)) data.oauthIdentities.push({ userId, provider, providerUserId: account, createdAt: iso(user.created_at) });
    else note('Sign-ins that were left out, since New API kept a name instead of a number', `${user.username}: ${provider} ${account}`);
  }
}

// What an account may use follows from its group; a token of another group
// brings its owner into that one too.
const tokens = rows('tokens').filter(token => userIds.has(token.user_id));
const byId = new Map(users.map(user => [user.id, user]));
const ownGroup = user => user.group || 'default';
const members = new Map();
const joinGroup = (group, user) => user !== root && members.set(group, (members.get(group) ?? new Set()).add(userIds.get(user.id)));
for (const user of users) joinGroup(ownGroup(user), user);
const otherGroup = token => token.group && token.group !== 'auto' && token.group !== ownGroup(byId.get(token.user_id)) ? token.group : null;
for (const token of tokens) if (otherGroup(token)) joinGroup(otherGroup(token), byId.get(token.user_id));

const upstreamsOf = group => upstreams.filter(upstream => upstream.groups.includes(group)).map(upstream => upstream.id);
[...members].forEach(([name, memberIds], index) => {
  const principal = { kind: 'group', id: index + 1 };
  data.groups.push({ id: principal.id, name, hue: hue(principal.id), createdAt: new Date().toISOString(), deletedAt: null, memberIds: [...memberIds] });
  // One rule for everything only if that is what it was, those to add by hand
  // included.
  const scopes = channels.every(channel => groupsOf(channel).includes(name))
    ? [{ kind: 'upstreams' }]
    : upstreamsOf(name).map(upstreamId => ({ kind: 'upstream', upstreamId }));
  for (const scope of scopes) data.accessRecords.push({ principal, scope, sortOrder: data.accessRecords.length, values: { 'Model.Use': true } });
  if (scopes.length === 0) note('Groups that no channel was for', name);
});

const inSeveralGroups = new Set(tokens.filter(otherGroup).map(token => token.user_id));
for (const token of tokens) {
  const owner = byId.get(token.user_id);
  const limits = [
    !token.unlimited_quota && 'quota',
    owner !== root && owner.quota <= 0 && 'owner without balance',
    token.model_limits_enabled && token.model_limits && 'models',
    token.allow_ips && 'IP addresses',
    token.expired_time > Date.now() / 1000 && `expires ${iso(token.expired_time).slice(0, 10)}`,
  ].filter(Boolean);
  if (token.group === 'auto') note('Keys that chose among groups, and now use the one of their owner', `${owner.username}: ${token.name || token.id}`);
  if (owner !== root && otherGroup(token)) {
    note('Keys of another group than their owner, which keep to its upstreams only while the owner may see them (Upstream.View)', `${owner.username}: ${token.name || token.id} (${token.group})`);
  }
  const isExpired = token.expired_time > 0 && token.expired_time <= Date.now() / 1000;
  const isEnabled = token.status === ENABLED && !isExpired;
  if (isEnabled && limits.length > 0) {
    note(
      args['enable-restricted'] ? 'Keys whose limits are gone' : 'Keys that are disabled, since Floway cannot keep their limits (--enable-restricted leaves them enabled)',
      `${owner.username}: ${token.name || token.id} (${limits.join(', ')})`,
    );
  }
  data.apiKeys.push({
    id: `newapi-${token.id}`,
    userId: userIds.get(token.user_id),
    name: token.name || `Token ${token.id}`,
    // Clients send the prefix, which New API does not store.
    key: `sk-${token.key.trim()}`,
    serverSecret: randomBytes(32).toString('hex'),
    enabled: isEnabled && (limits.length === 0 || args['enable-restricted']),
    upstreamIds: owner !== root && inSeveralGroups.has(token.user_id) ? upstreamsOf(otherGroup(token) ?? ownGroup(owner)) : null,
    createdAt: iso(token.created_time),
    deletedAt: null,
    dumpRetentionSeconds: null,
  });
}

// The second factor of the root account would lock out whoever signs in to
// the administrator with Floway's password.
const withCode = new Set();
for (const factor of rows('two_fas')) {
  const userId = userIds.get(factor.user_id);
  if (!factor.is_enabled || !userId || userId === PRIMARY_ADMIN) continue;
  withCode.add(factor.user_id);
  data.userTotp.push({ userId, secret: factor.secret, confirmedAt: iso(factor.created_at), lastUsedStep: factor.last_used_step ?? 0, createdAt: iso(factor.created_at) });
}
for (const code of rows('two_fa_backup_codes')) {
  if (!withCode.has(code.user_id) || code.is_used) continue;
  data.userRecoveryCodes.push({ userId: userIds.get(code.user_id), codeHash: code.code_hash, usedAt: null, createdAt: iso(code.created_at) });
}

// It holds every credential of the server.
writeFileSync(output, JSON.stringify(backup), { mode: 0o600, flag: 'wx' });
console.log(`${output}: ${data.users.length - 1} accounts besides the administrator, ${data.groups.length} groups, ${data.apiKeys.length} API keys, ${data.upstreams.length} upstreams`);
for (const [heading, lines] of notes) console.log(`\n${heading}:\n${lines.map(line => `  ${line}`).join('\n')}`);
