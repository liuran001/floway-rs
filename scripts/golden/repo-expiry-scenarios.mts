// Scenarios for stored Responses state, spilled files, expiration sweeps and
// the maintenance lease. Part of repo-scenarios.mts.

import type { Scenario, Step } from './repo-scenarios.mts';

const START = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
const DAY = 86_400_000;
const TODAY = START - (START % DAY);

const key = (id: string, user: number, secret: string, deletedAt: string | null = null) =>
  `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret, deleted_at) VALUES ('${id}', ${user}, '${id}', 'sk-${id}', '2026', '${secret.repeat(32)}', ${deletedAt === null ? 'NULL' : `'${deletedAt}'`})`;
const retention = (scope: string, id: string, days: number) =>
  `INSERT INTO client_settings (scope, scope_id, settings_json, updated_at) VALUES ('${scope}', '${id}', '{"openaiResponsesRetentionSeconds":${days * 86_400}}', '2026')`;

const table = (sql: string): Step => ({ call: '$rows', args: [sql] });

const snapshot = (id: string, apiKeyId: string, refreshedAt: number, itemIds = [`${id}-a`, `${id}-b`]): Step => ({
  call: 'openaiResponsesSnapshots.insert',
  args: [{ id, apiKeyId, itemIds, refreshedAt }],
});
const snapshotLookup = (apiKeyId: string, id: string, cutoff = 0): Step => ({
  call: 'openaiResponsesSnapshots.lookup',
  args: [apiKeyId, id, cutoff],
});
const expire = (apiKeyId: string, now: number, limit: number): Step => ({
  call: 'openaiResponsesSnapshots.deleteExpiredBatch',
  args: [apiKeyId, now, limit],
});
const SNAPSHOTS = 'SELECT api_key_id, id, refreshed_at FROM responses_snapshots ORDER BY 1, 2';

const state = (prefixHash: string, over: Record<string, unknown> = {}): Step => ({
  call: 'upstreamResponsesState.upsert',
  args: [{ upstreamId: 'u1', apiKeyId: 'k1', prefixHash, responseId: `resp-${prefixHash}`, parentPrefixHash: null, expiresAt: START + 1000, ...over }],
});
const prefix = (hashes: string[], now = START, upstream = 'u1', apiKey = 'k1'): Step => ({
  call: 'upstreamResponsesState.lookupLongestPrefix',
  args: [upstream, apiKey, hashes, now],
});
const STATES = 'SELECT upstream_id, api_key_id, prefix_hash, parent_prefix_hash FROM upstream_responses_state ORDER BY 1, 2, 3';

const file = (fileKey: string, state: string, collectAfter: number | null, claim?: [string, number]) =>
  `INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after, claim_token, claimed_at) VALUES ('${fileKey}', 'responses-item', '["k1","i"]', '${state}', ${collectAfter}, ${claim ? `'${claim[0]}', ${claim[1]}` : 'NULL, NULL'})`;

const schedule = (domain: string, keyId: string, dueAt: number): Step => ({ call: 'expirationSweeps.schedule', args: [domain, keyId, dueAt] });
const claim = (token: string, now: number, stale = 0): Step => ({ call: 'expirationSweeps.claim', args: [token, now, stale] });
const complete = (token: string, revision: number, completion: Record<string, unknown>): Step => ({
  call: 'expirationSweeps.complete',
  args: [token, revision, completion],
});
const SWEEPS = 'SELECT domain, key_id, due_at, revision, claim_token, claimed_at FROM expiration_sweeps ORDER BY 1, 2';
const BACKFILLS = 'SELECT * FROM cleanup_backfills ORDER BY source';
const FILES = 'SELECT file_key, owner_kind, owner_key, state, collect_after FROM spilled_files ORDER BY file_key';

// A dump record with its files staged first, as the triggers demand.
const dumpRecord = (keyId: string, id: string, bodies: Partial<Record<'request' | 'response' | 'response_upstream', string>>) => {
  const kinds = { request: 'dump-request', response: 'dump-response', response_upstream: 'dump-response-upstream' } as const;
  const columns = Object.entries(bodies);
  return [
    ...columns.map(([body, fileKey]) =>
      `INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after) VALUES ('${fileKey}', '${kinds[body as keyof typeof kinds]}', json_array('${keyId}', '${id}'), 'staged', 1)`),
    `INSERT INTO dump_records (key_id, id, created_at, meta_json, request_headers_json${columns.map(([body]) => `, ${body}_body_descriptor`).join('')})
     VALUES ('${keyId}', '${id}', 1, '{}', '{}'${columns.map(([body, fileKey], at) => `, '{"key":"${fileKey}","type":"${body === 'request' ? 'bytes' : ['events', 'capture'][at % 2]}"}'`).join('')})`,
  ];
};
const backfill = (limit: number): Step => ({ call: 'expirationSweeps.backfillCleanupTracking', args: [limit] });
const snapshotRow = (id: string, apiKeyId: string) =>
  `INSERT INTO responses_snapshots (id, api_key_id, item_ids_json, refreshed_at) VALUES ('${id}', '${apiKeyId}', '[]', 0)`;

export const expiryScenarios: Scenario[] = [
  {
    name: 'responses snapshots: storing and visibility',
    setup: [key('k1', 1, '01'), key('k2', 1, '02')],
    steps: [
      { call: 'openaiResponsesSnapshots.findOldestRefreshedAt', args: ['k1'] },
      snapshot('s1', 'k1', START),
      snapshotLookup('k1', 's1'),
      snapshotLookup('k1', 's1', TODAY),
      snapshotLookup('k1', 's1', TODAY + 1),
      snapshotLookup('k2', 's1'),
      snapshotLookup('k1', 'none'),
      // The same day and an earlier one leave the row alone; a later one replaces it.
      snapshot('s1', 'k1', START + 1000, ['same-day']),
      snapshot('s1', 'k1', START - DAY, ['earlier']),
      snapshotLookup('k1', 's1'),
      snapshot('s1', 'k1', START + DAY, ['later "quoted"', '\u00e9\u{1f600}']),
      snapshotLookup('k1', 's1'),
      snapshot('s1', 'k2', START, []),
      snapshotLookup('k2', 's1'),
      snapshot('s0', 'k1', DAY),
      { call: 'openaiResponsesSnapshots.findOldestRefreshedAt', args: ['k1'] },
      snapshot('zero', 'k2', 0),
      snapshot('s2', 'k2', DAY - 1),
      snapshot('s3', 'k2', DAY),
      snapshot('bad', 'k1', -1),
      snapshot('max', 'k2', Number.MAX_SAFE_INTEGER),
      table(SNAPSHOTS),
      table(SWEEPS),
      { call: '$sql', args: [`UPDATE responses_snapshots SET item_ids_json = '[1' WHERE id = 's0'`] },
      { call: 'openaiResponsesSnapshots.deleteAll' },
      table(SNAPSHOTS),
    ],
  },
  {
    name: 'responses snapshots: expiry follows the effective retention',
    setup: [
      `INSERT INTO users (id, username, created_at) VALUES (2, 'u2', '2026'), (3, 'u3', '2026')`,
      key('own', 2, '01'),
      key('user', 2, '02'),
      key('global', 3, '03'),
      key('none', 2, '04'),
      key('gone', 2, '05', '2026-01-01'),
      retention('key', 'own', 1),
      retention('key', 'none', 0),
      retention('user', '2', 2),
      retention('global', 'global', 3),
    ],
    steps: [
      ...['own', 'user', 'global', 'none', 'gone', 'ghost'].flatMap(id =>
        [0, 1, 2, 3, 4, 5, 6].map(age => snapshot(`d${age}`, id, START - age * DAY))),
      table(SWEEPS),
      // One millisecond either side of the first expiry of `own`.
      expire('own', TODAY - 4 * DAY, 100),
      expire('own', TODAY - 4 * DAY + 1, 100),
      expire('own', START, 2),
      table(SNAPSHOTS),
      expire('own', START, 0),
      expire('own', START, 100),
      expire('user', START, 100),
      expire('global', START, 100),
      expire('none', START, 3),
      expire('gone', START, 3),
      expire('ghost', START, 3),
      table(SNAPSHOTS),
      expire('ghost', START, 4),
      expire('ghost', START, 4),
      // Clearing a key's own setting lets its user's apply.
      { call: '$sql', args: [`DELETE FROM client_settings WHERE scope = 'key'`] },
      expire('none', START, 100),
      table(SNAPSHOTS),
      { call: '$sql', args: [`DELETE FROM client_settings`] },
      expire('global', START, 100),
    ],
  },
  {
    name: 'upstream responses state: prefixes, ancestors and expiry',
    steps: [
      prefix([]),
      prefix(['a']),
      state('a'),
      state('b', { parentPrefixHash: 'a' }),
      state('c', { parentPrefixHash: 'b' }),
      state('d', { parentPrefixHash: 'c', expiresAt: START + 5 }),
      state('a', { upstreamId: 'u2' }),
      state('b', { apiKeyId: 'k2', parentPrefixHash: 'a' }),
      prefix(['x', 'c', 'b', 'a']),
      // The candidate order decides, not the stored one.
      prefix(['a', 'b', 'c']),
      prefix(['d', 'a'], START + 4),
      prefix(['d', 'a'], START + 5),
      prefix(['a'], START + 1000),
      prefix(['c'], START, 'u2'),
      prefix(['c'], START, 'u1', 'k2'),
      // An earlier expiry is ignored; the same or a later one replaces.
      state('c', { responseId: 'earlier', expiresAt: START + 999 }),
      prefix(['c']),
      state('c', { responseId: 'same', parentPrefixHash: null }),
      prefix(['c']),
      table(STATES),
      state('c', { responseId: 'later', parentPrefixHash: 'b', expiresAt: START + 2000 }),
      prefix(['c']),
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k1', 'none'] },
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k2', 'b'] },
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k1', 'c'] },
      table(STATES),
      // The walk stays inside the key and the upstream it started in.
      state('w1', { parentPrefixHash: 'w2' }),
      state('w2', { apiKeyId: 'k2', parentPrefixHash: 'w3' }),
      state('w2', { upstreamId: 'u2', parentPrefixHash: 'w4' }),
      state('w3'),
      state('w4'),
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k1', 'w1'] },
      table(STATES),
      // Two states that name each other.
      state('p', { parentPrefixHash: 'q' }),
      state('q', { parentPrefixHash: 'p' }),
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k1', 'p'] },
      // A chain longer than the walk goes.
      {
        call: '$sql',
        args: [`INSERT INTO upstream_responses_state
          WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 1004)
          SELECT 'u1', 'k1', 'n' || i, 'r', 'n' || (i + 1), 1 FROM n`],
      },
      { call: 'upstreamResponsesState.deleteAncestors', args: ['u1', 'k1', 'n0'] },
      table(STATES),
      state('e1', { expiresAt: 10 }),
      state('e2', { expiresAt: 20 }),
      state('e3', { expiresAt: 5 }),
      { call: 'upstreamResponsesState.deleteExpiredBatch', args: [0, 10] },
      { call: 'upstreamResponsesState.deleteExpiredBatch', args: [20, 5] },
      table(STATES),
      { call: 'upstreamResponsesState.deleteExpiredBatch', args: [20, 100] },
      { call: 'upstreamResponsesState.deleteExpiredBatch', args: [20, 100] },
    ],
  },
  {
    name: 'spilled files: collection claims',
    setup: [
      file('owned', 'owned', null),
      file('due-b', 'staged', 50),
      file('due-a', 'retired', 50),
      file('due-0', 'retired', 40),
      file('later', 'staged', 101),
      file('exact', 'staged', 100),
      file('held', 'retired', 10, ['other', 60]),
      file('stale', 'retired', 45, ['old', 59]),
    ],
    steps: [
      { call: 'spilledFiles.claimCollectible', args: ['t0', 39, 0, 10] },
      { call: 'spilledFiles.claimCollectible', args: ['t1', 100, 60, 3] },
      { call: 'spilledFiles.claimCollectible', args: ['t1', 100, 60, 1] },
      table('SELECT file_key, claim_token, claimed_at FROM spilled_files ORDER BY 1'),
      { call: 'spilledFiles.claimCollectible', args: ['t1b', 100, 60, 10] },
      { call: 'spilledFiles.acknowledge', args: ['t1'] },
      { call: 'spilledFiles.acknowledge', args: ['t1'] },
      { call: 'spilledFiles.claimCollectible', args: ['t2', 200, 200, 10] },
      { call: 'spilledFiles.acknowledge', args: ['none'] },
    ],
  },
  {
    name: 'expiration sweeps: scheduling, claims and completion',
    steps: [
      claim('t', START),
      schedule('responses', 'k2', 20),
      schedule('dumps', 'k2', 20),
      schedule('dumps', 'k1', 20),
      schedule('responses', 'k3', 10),
      schedule('responses', 'k3', 30),
      schedule('responses', 'k2', 19),
      schedule('responses', 'k2', 20),
      table(SWEEPS),
      claim('t1', 9),
      claim('t1', 10),
      claim('t2', 100),
      claim('t3', 100),
      claim('t4', 100),
      claim('t5', 100),
      // Only a claim older than the cutoff is taken over.
      claim('t5', 200, 10),
      claim('t5', 200, 11),
      claim('t6', 200, 100),
      claim('t6', 201, 101),
      table(SWEEPS),
      complete('t1', 0, { kind: 'drained', nextDueAt: 500 }),
      complete('t5', 1, { kind: 'drained', nextDueAt: 500 }),
      // Scheduled again since: the earlier of the two due times stays.
      claim('u1', 1000, 1001),
      schedule('dumps', 'k1', 300),
      complete('u1', 99, { kind: 'drained', nextDueAt: 250 }),
      table(SWEEPS),
      claim('u2', 2000, 2001),
      complete('u2', 99, { kind: 'drained', nextDueAt: 5 }),
      table(SWEEPS),
      claim('u3', 2000, 2001),
      complete('u3', 99, { kind: 'partial', retryAt: 9000 }),
      table(SWEEPS),
      // Nothing left: the row goes unless it was scheduled again.
      claim('v1', 9000, 9001),
      complete('v1', 99, { kind: 'drained', nextDueAt: null }),
      table(SWEEPS),
      claim('v1', 9000, 9001),
      complete('v1', 3, { kind: 'drained', nextDueAt: null }),
      claim('v2', 9000, 9001),
      complete('v2', 1, { kind: 'drained', nextDueAt: null }),
      complete('v2', 2, { kind: 'drained', nextDueAt: null }),
      complete('v2', 0, { kind: 'drained', nextDueAt: null }),
      table(SWEEPS),
      // Due together: the key decides, then the domain.
      { call: '$sql', args: ['DELETE FROM expiration_sweeps'] },
      schedule('dumps', 'm2', 5),
      schedule('responses', 'm1', 5),
      schedule('dumps', 'm1', 5),
      claim('w1', 9000),
      claim('w2', 9000),
      claim('w3', 9000),
      schedule('dumps', 'm2', 5),
      complete('w3', 0, { kind: 'drained', nextDueAt: null }),
      table(SWEEPS),
    ],
  },
  {
    name: 'expiration sweeps: a sweep with rows left cannot drain',
    setup: [key('k1', 1, '01'), snapshotRow('s1', 'k1')],
    steps: [
      table(SWEEPS),
      claim('t', START),
      complete('t', 0, { kind: 'drained', nextDueAt: null }),
      table(SWEEPS),
      complete('t', 1, { kind: 'drained', nextDueAt: null }),
      table(SWEEPS),
    ],
  },
  {
    name: 'expiration sweeps: backfilling rows older than tracking',
    setup: [
      key('k1', 1, '01'),
      ...dumpRecord('k1', 'r1', { request: 'f1', response: 'f2', response_upstream: 'f3' }),
      ...dumpRecord('k2', 'r2', {}),
      ...dumpRecord('k1', 'r3', { response: 'f4' }),
      ...dumpRecord('k3', 'r4', { request: 'f5' }),
      ...['s1', 's2', 's3', 's4', 's5'].map((id, at) => snapshotRow(id, `k${at % 2 + 1}`)),
      snapshotRow('s6', 'k9'),
      snapshotRow('s7', 'k9'),
      // As before the migration that tracks them; f4 is already known.
      `DELETE FROM spilled_files WHERE file_key <> 'f4'`,
      `UPDATE spilled_files SET owner_key = 'kept'`,
      `UPDATE expiration_sweeps SET due_at = 77 WHERE key_id = 'k1'`,
      `UPDATE expiration_sweeps SET claim_token = 'c', claimed_at = 1 WHERE key_id = 'k9'`,
      `UPDATE expiration_sweeps SET due_at = 0, revision = 5 WHERE key_id = 'k2'`,
    ],
    steps: [
      backfill(0),
      backfill(-1),
      table(BACKFILLS),
      ...[5, 1, 2, 4, 100, 100].flatMap(limit => [
        backfill(limit),
        table(BACKFILLS),
        table(SWEEPS),
        table(FILES),
        // A file collected meanwhile is not registered again.
        { call: '$sql', args: [`DELETE FROM spilled_files WHERE file_key = 'f1'`] },
      ]),
      { call: '$sql', args: [`INSERT INTO cleanup_backfills (source) VALUES ('strange')`] },
      backfill(10),
    ],
  },
  {
    name: 'expiration sweeps: a backfill larger than every table',
    setup: [...dumpRecord('k1', 'r1', { request: 'f1' }), snapshotRow('s1', 'k1'), snapshotRow('s2', 'k1')],
    steps: [backfill(6), table(BACKFILLS), backfill(6), table(BACKFILLS), table(SWEEPS)],
  },
  {
    name: 'scheduled maintenance: one lease at a time',
    steps: [
      { call: 'scheduledMaintenance.renew', args: ['a', 1] },
      { call: 'scheduledMaintenance.tryClaim', args: ['a', 100, 0] },
      { call: 'scheduledMaintenance.tryClaim', args: ['b', 100, 100] },
      { call: 'scheduledMaintenance.renew', args: ['a', 150] },
      { call: 'scheduledMaintenance.tryClaim', args: ['b', 200, 150] },
      { call: 'scheduledMaintenance.tryClaim', args: ['b', 200, 151] },
      { call: 'scheduledMaintenance.renew', args: ['a', 250] },
      { call: 'scheduledMaintenance.release', args: ['a'] },
      table('SELECT * FROM scheduled_maintenance'),
      { call: 'scheduledMaintenance.release', args: ['b'] },
      table('SELECT * FROM scheduled_maintenance'),
      { call: 'scheduledMaintenance.tryClaim', args: ['a', 300, 0] },
    ],
  },
];
