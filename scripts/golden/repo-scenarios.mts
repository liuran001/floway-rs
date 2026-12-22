// Scenarios replayed by scripts/golden/repo.mts against the TypeScript
// SqlRepo and by crates/gateway/repo/tests/transcripts.rs against the Rust
// port. A step names `<domain>.<method>` on SqlRepo; `args` are JSON values
// passed positionally; `at` moves the frozen clock (epoch ms) before the call.

export interface Step {
  call: string;
  args?: unknown[];
  at?: number;
}

export interface Scenario {
  name: string;
  // SQL run through exec() after migrations, before the first step.
  setup?: string[];
  steps: Step[];
}

const secret = (n: number) => n.toString(16).padStart(2, '0').repeat(32);
const T = (iso: string) => Date.parse(iso);

// server_secret is UNIQUE: derive a distinct one from the id.
const idSecret = (id: string) => [...id].reduce((n, c) => (n * 31 + c.charCodeAt(0)) & 0xff, 7);
const apiKey = (over: Record<string, unknown> = {}) => ({
  serverSecret: secret(idSecret(String(over.id ?? 'key-a'))),
  id: 'key-a',
  userId: 1,
  name: 'Alpha',
  key: 'sk-alpha',
  createdAt: '2026-01-01T00:00:00.000Z',
  upstreamIds: null,
  enabled: true,
  deletedAt: null,
  dumpRetentionSeconds: null,
  ...over,
});

const user = (over: Record<string, unknown> = {}) => ({
  id: 2,
  username: 'bob',
  passwordHash: 'hash-b',
  isAdmin: false,
  createdAt: '2026-01-01T00:00:00.000Z',
  deletedAt: null,
  ...over,
});

export const scenarios: Scenario[] = [
  {
    name: 'apiKeys: save, list ordering, lookups',
    steps: [
      { call: 'apiKeys.save', args: [apiKey()] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'key-b', name: 'beta', key: 'sk-beta', lastUsedAt: '2026-01-03T00:00:00.000Z', upstreamIds: ['u2', 'u1'], dumpRetentionSeconds: 3600 })] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'key-c', name: 'Beta', key: 'sk-gamma', enabled: false })] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'key-d', name: 'alpha', key: 'sk-delta', userId: 7, deletedAt: '2026-01-02T00:00:00.000Z' })] },
      { call: 'apiKeys.list' },
      { call: 'apiKeys.listIncludingDeleted' },
      { call: 'apiKeys.listByUserId', args: [1] },
      { call: 'apiKeys.listByUserIdIncludingDeleted', args: [7] },
      { call: 'apiKeys.findByRawKey', args: ['sk-beta'] },
      { call: 'apiKeys.findByRawKey', args: ['sk-delta'] },
      { call: 'apiKeys.getById', args: ['key-a'] },
      { call: 'apiKeys.getById', args: ['missing'] },
    ],
  },
  {
    name: 'apiKeys: update patches, soft delete, last used',
    steps: [
      { call: 'apiKeys.save', args: [apiKey()] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'key-b', key: 'sk-b', userId: 3 })] },
      { call: 'apiKeys.update', args: ['key-a', { name: 'Renamed' }] },
      { call: 'apiKeys.update', args: ['key-a', { enabled: false, upstreamIds: ['x'] }] },
      { call: 'apiKeys.update', args: ['key-a', { upstreamIds: null, dumpRetentionSeconds: 60, key: 'sk-new' }] },
      { call: 'apiKeys.update', args: ['key-a', {}] },
      { call: 'apiKeys.update', args: ['missing', { name: 'x' }] },
      { call: 'apiKeys.setLastUsedAt', args: ['key-a', '2026-02-01T00:00:00.000Z'] },
      { call: 'apiKeys.softDelete', args: ['key-a'], at: T('2026-03-04T05:06:07.890Z') },
      { call: 'apiKeys.softDelete', args: ['key-a'] },
      { call: 'apiKeys.update', args: ['key-a', { name: 'gone' }] },
      { call: 'apiKeys.softDeleteByUserId', args: [3] },
      { call: 'apiKeys.softDeleteByUserId', args: [3] },
      { call: 'apiKeys.listIncludingDeleted' },
    ],
  },
  {
    name: 'apiKeys: constraint and stored-data errors',
    setup: [
      `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret, upstream_ids) VALUES ('bad-json', 1, 'x', 'sk-x', '2026', '${secret(1)}', '[1,')`,
      `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret, upstream_ids) VALUES ('bad-shape', 1, 'y', 'sk-y', '2026', '${secret(2)}', '{"a":1}')`,
      `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret, upstream_ids) VALUES ('bad-entry', 1, 'z', 'sk-z', '2026', '${secret(3)}', '["a",2]')`,
    ],
    steps: [
      { call: 'apiKeys.getById', args: ['bad-shape'] },
      { call: 'apiKeys.getById', args: ['bad-entry'] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'dup', key: 'sk-x' })] },
      { call: 'apiKeys.save', args: [apiKey({ id: 'bad-secret', key: 'sk-q', serverSecret: 'ABC' })] },
      { call: 'apiKeys.deleteAll' },
      { call: 'apiKeys.list' },
    ],
  },
  {
    name: 'users: create, save, lookups, soft delete',
    steps: [
      { call: 'users.list' },
      { call: 'users.createNewUser', args: [{ username: 'carol', passwordHash: null, isAdmin: false, createdAt: '2026-01-05T00:00:00.000Z', deletedAt: null }] },
      { call: 'users.createNewUser', args: [{ username: 'dave', passwordHash: 'h', isAdmin: true, enabled: false, createdAt: '2026-01-05T00:00:00.000Z', deletedAt: null, passwordChangeRequired: true }] },
      { call: 'users.save', args: [user({ id: 10 })] },
      { call: 'users.save', args: [user({ id: 10, username: 'Bobby', enabled: false, passwordChangeRequired: true })] },
      { call: 'users.findByUsername', args: ['BOBBY'] },
      { call: 'users.getById', args: [10] },
      { call: 'users.getById', args: [99] },
      { call: 'users.save', args: [user({ id: 11, username: 'bobby' })] },
      { call: 'users.softDelete', args: [10], at: T('2026-04-01T00:00:00.000Z') },
      { call: 'users.softDelete', args: [10] },
      { call: 'users.save', args: [user({ id: 11, username: 'bobby' })] },
      { call: 'users.list' },
      { call: 'users.listIncludingDeleted' },
    ],
  },
  {
    name: 'groups: create, members, restore, delete',
    steps: [
      { call: 'users.save', args: [user({ id: 2 })] },
      { call: 'users.save', args: [user({ id: 3, username: 'eve' })] },
      { call: 'groups.create', args: ['Ops', 10] },
      { call: 'groups.create', args: ['Dev', 200] },
      { call: 'groups.create', args: ['ops', 20] },
      { call: 'groups.create', args: ['Bad hue', 360] },
      { call: 'groups.findByName', args: ['OPS'] },
      { call: 'groups.setMember', args: [1, 2, true] },
      { call: 'groups.setMember', args: [1, 3, true] },
      { call: 'groups.setMember', args: [1, 99, true] },
      { call: 'groups.setMember', args: [2, 2, true], at: T('2026-01-03T00:00:00.000Z') },
      { call: 'groups.listMemberships' },
      { call: 'groups.listMemberIds', args: [1] },
      { call: 'groups.listIdsByUserId', args: [2] },
      { call: 'groups.listIdsByUserIds', args: [[3, 2, 2, 50]] },
      { call: 'groups.listIdsByUserIds', args: [[]] },
      { call: 'groups.replaceUserGroups', args: [2, [2]] },
      { call: 'groups.replaceMembers', args: [1, [3, 2, 3]] },
      { call: 'users.save', args: [user({ id: 3, username: 'eve' }), [2, 1, 2]] },
      { call: 'groups.setMember', args: [1, 3, false] },
      { call: 'groups.save', args: [{ id: 2, name: 'Devs', hue: 0, createdAt: '2025-12-31T00:00:00.000Z', deletedAt: null }] },
      { call: 'groups.restore', args: [[
        { id: 1, name: 'Devs', hue: 5, createdAt: '2025-01-01T00:00:00.000Z', deletedAt: null, memberIds: [2] },
        { id: 2, name: 'Ops', hue: 6, createdAt: '2025-01-01T00:00:00.000Z', deletedAt: null, memberIds: [3, 2] },
      ]] },
      { call: 'groups.restore', args: [[]] },
      { call: 'groups.list' },
      { call: 'groups.softDelete', args: [1], at: T('2026-05-01T00:00:00.000Z') },
      { call: 'groups.softDelete', args: [1] },
      { call: 'groups.getById', args: [1] },
      { call: 'groups.listIncludingDeleted' },
      { call: 'groups.deleteMembershipsByUserId', args: [3] },
      { call: 'groups.listMemberships' },
    ],
  },
  {
    name: 'groups: restore rolls back as a whole',
    steps: [
      { call: 'groups.create', args: ['A', 1] },
      { call: 'groups.create', args: ['B', 2] },
      { call: 'groups.create', args: ['C', 3] },
      { call: 'groups.restore', args: [[
        { id: 1, name: 'X', hue: 9, createdAt: '2025-01-01T00:00:00.000Z', deletedAt: null, memberIds: [] },
        { id: 4, name: 'c', hue: 9, createdAt: '2025-01-01T00:00:00.000Z', deletedAt: null, memberIds: [] },
      ]], at: T('2026-06-01T00:00:00.000Z') },
      { call: 'groups.listIncludingDeleted' },
    ],
  },
  {
    name: 'groups: deleteAll',
    steps: [
      { call: 'users.save', args: [user({ id: 2 })] },
      { call: 'groups.create', args: ['A', 1] },
      { call: 'groups.setMember', args: [1, 2, true] },
      { call: 'groups.deleteAll' },
      { call: 'groups.listIncludingDeleted' },
      { call: 'users.deleteAll' },
    ],
  },
  {
    name: 'accessRecords: save, conflicts, validation',
    steps: [
      { call: 'accessRecords.list' },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstream', upstreamId: 'u1' }, sortOrder: 0, values: { 'Model.Use': true, 'Upstream.Edit': 'models' } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstream', upstreamId: 'u1' }, sortOrder: 3, values: { 'Upstream.View': false } }], at: T('2026-02-02T00:00:00.000Z') },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstream', upstreamId: 'u2' }, sortOrder: 3, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'gpt-4o' } }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'regex', value: '^claude-.*$' } }, sortOrder: 0, values: { 'Model.Use': false } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'regex', value: '^claude-.*$' } }, sortOrder: 1, values: { 'Model.Use': false } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u2', model: { kind: 'exact', value: 'x' } }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'users' }, sortOrder: 0, values: { 'User.ViewStats': true, 'Permission.View': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'user', userId: 2 }, sortOrder: 0, values: { 'User.ViewStats': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'group', groupId: 4 }, sortOrder: 0, values: { 'Permission.View': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'groups' }, sortOrder: 0, values: { 'Permission.View': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'self' }, sortOrder: 0, values: { 'Permission.View': false } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'upstreams' }, sortOrder: -1, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'upstreams' }, sortOrder: 0, values: {} }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'groups' }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 3 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: '' } }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.list' },
      { call: 'accessRecords.listByPrincipal', args: [{ kind: 'group', id: 4 }] },
      { call: 'accessRecords.listByPrincipals', args: [[{ kind: 'user', id: 3 }, { kind: 'user', id: 2 }]] },
      { call: 'accessRecords.listByPrincipals', args: [[]] },
      { call: 'accessRecords.getById', args: [3] },
      { call: 'accessRecords.getById', args: [99] },
    ],
  },
  {
    name: 'accessRecords: replace, reorder, delete',
    steps: [
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'a' } }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'b' } }, sortOrder: 1, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'c' } }, sortOrder: 2, values: { 'Model.Use': false } }] },
      { call: 'accessRecords.save', args: [{ principal: { kind: 'user', id: 2 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'a' } }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.replace', args: [2, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'a' } }, sortOrder: 1, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.replace', args: [2, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'regex', value: 'b.*' } }, sortOrder: 0, values: { 'Model.Use': false } }], at: T('2026-03-01T00:00:00.000Z') },
      { call: 'accessRecords.replace', args: [2, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'a' } }, sortOrder: 7, values: { 'Model.Use': false } }] },
      { call: 'accessRecords.replace', args: [2, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstream', upstreamId: 'u1' }, sortOrder: 0, values: { 'Upstream.View': true } }] },
      { call: 'accessRecords.replace', args: [99, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreams' }, sortOrder: 0, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.replace', args: [3, { principal: { kind: 'group', id: 4 }, scope: { kind: 'upstreamModel', upstreamId: 'u1', model: { kind: 'exact', value: 'c' } }, sortOrder: 1, values: { 'Model.Use': true } }] },
      { call: 'accessRecords.reorderModel', args: ['u1', [5, 3, 4], [4, 5, 3]], at: T('2026-03-02T00:00:00.000Z') },
      { call: 'accessRecords.reorderModel', args: ['u1', [5, 3, 4], [3, 4, 5]] },
      { call: 'accessRecords.reorderModel', args: ['u1', [4, 5, 3], [3, 4, 5]] },
      { call: 'accessRecords.reorderModel', args: ['none', [], []] },
      { call: 'accessRecords.list' },
      { call: 'accessRecords.delete', args: [1] },
      { call: 'accessRecords.delete', args: [1] },
      { call: 'accessRecords.deleteByPrincipal', args: [{ kind: 'group', id: 4 }] },
      { call: 'accessRecords.deleteByPrincipal', args: [{ kind: 'user', id: 77 }] },
      { call: 'accessRecords.deleteAll' },
    ],
  },
  {
    name: 'accessRecords: corrupt stored rows',
    setup: [
      `INSERT INTO access_records (principal_type, principal_id, scope_json, scope_key, sort_order, values_json, created_at, updated_at) VALUES ('user', 9, '{"kind":"users"}', 'users', 0, '{"Model.Use":true}', 'c', 'u')`,
      `INSERT INTO access_records (principal_type, principal_id, scope_json, scope_key, sort_order, values_json, created_at, updated_at) VALUES ('user', 10, '{"kind":"upstream","upstreamId":"u"}', 'x', 0, '{"Upstream.Edit":"all"}', 'c', 'u')`,
      `INSERT INTO access_records (principal_type, principal_id, scope_json, scope_key, sort_order, values_json, created_at, updated_at) VALUES ('user', 11, '{"kind":"upstream","upstreamId":"u"}', 'x', 0, '{"Upstream.View":1}', 'c', 'u')`,
    ],
    steps: [
      { call: 'accessRecords.getById', args: [2] },
      { call: 'accessRecords.getById', args: [3] },
      { call: 'accessRecords.getById', args: [4] },
      { call: 'accessRecords.list' },
    ],
  },
];
