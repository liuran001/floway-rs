// Scenarios for stored Responses items and their files. Part of
// repo-scenarios.mts.

import { createHash } from 'node:crypto';
import { gzipSync } from 'node:zlib';

import type { Scenario, Step } from './repo-scenarios.mts';

const START = Date.UTC(2026, 0, 2, 3, 4, 5, 678);
const DAY = 86_400_000;
const TODAY = START - (START % DAY);

const key = (id: string, secret: string) =>
  `INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret) VALUES ('${id}', 1, '${id}', 'sk-${id}', '2026', '${secret}')`;
const KEYS = [key('k1', '01'.repeat(32)), key('k2', '02'.repeat(32))];

type Item = { id: string; apiKeyId: string; payload: { item: unknown }; itemHash: string; refreshedAt: number };
const item = (id: string, content: unknown, over: Partial<Item> = {}): Item => ({
  id, apiKeyId: 'k1', payload: { item: content }, itemHash: `hash-${id}`, refreshedAt: START, ...over,
});
const insert = (items: Item[], cutoff = 0): Step => ({ call: 'openaiResponsesItems.insertMany', args: [items, cutoff] });
const refresh = (items: Item[], at: number, cutoff = 0): Step => ({ call: 'openaiResponsesItems.refreshMany', args: [items, at, cutoff] });
const lookup = (ids: string[], cutoff = 0, apiKeyId = 'k1'): Step => ({ call: 'openaiResponsesItems.lookupMany', args: [apiKeyId, ids, cutoff] });
const byHash = (hashes: string[], cutoff = 0, apiKeyId = 'k1'): Step => ({ call: 'openaiResponsesItems.lookupManyByItemHash', args: [apiKeyId, hashes, cutoff] });
const files = (part: string, change: 'delete' | 'truncate' | 'corrupt'): Step => ({ call: '$files', args: [part, change] });
const sql = (text: string): Step => ({ call: '$sql', args: [text] });
const rows = (text: string): Step => ({ call: '$rows', args: [text] });
const ROWS = 'SELECT api_key_id, id, item_hash, payload_hash, refreshed_at FROM responses_items ORDER BY 1, 2';
const FILES = 'SELECT owner_kind, owner_key, state, collect_after FROM spilled_files ORDER BY 1, 2, 3, 4';

const repeat = (text: string, n: number) => ({ $repeat: [text, n] });
const concat = (...parts: unknown[]) => ({ $concat: parts });
const base64 = (n: number) => ({ $base64: n });
const LIMIT = 32 * 1024;
const message = (text: unknown) => ({ type: 'message', role: 'user', content: [{ type: 'input_text', text }] });

// No text is long enough to spill, but together they outgrow the row.
const bulky = Array.from({ length: 6 }, (_, at) => concat(`part ${at}!`, base64(20_000 + at)));

const BLOB_KEY = 'responses-items/v3/blobs/a/b/c.bin';
const blob = (over: Record<string, unknown> = {}) => ({
  k: BLOB_KEY, e: 'base64-binary', rb: 4, tb: 8, jb: 8, s: 'ab'.repeat(32), ph: '1f', ...over,
});
// A row that holds `descriptor`, and what a lookup makes of it.
const descriptor = (value: unknown, fileKey = 'NULL'): Step[] => [
  sql(`UPDATE responses_items SET payload_json = '${JSON.stringify(value)}', payload_file_key = ${fileKey} WHERE id = 'x'`),
  lookup(['x']),
];
const inline = (skeleton: unknown, over: Record<string, unknown> = {}) => {
  const bytes = gzipSync(JSON.stringify(skeleton));
  return {
    version: 3, storage: 'inline', encoding: 'gzip',
    sha256: createHash('sha256').update(bytes).digest('hex'), payload: bytes.toString('base64'), ...over,
  };
};
const skeleton = (value: unknown) => descriptor(inline({ item: value }));

const everything = {
  z: null, a: true, b: false, zero: 0, int: -42, big: 9007199254740991, tiny: 5e-324, frac: 0.1, exp: 1e21, empty: '', text: 'h\u00e9 \u{1f600} "\\\n\u0001',
  list: [], nested: [[1, [2]], {}, { b: [], a: {} }], '\uffff': 1, '\u{1f600}': 2, '\u00e9': 3, ab: 4, 'a b': 5,
};

export const itemScenarios: Scenario[] = [
  {
    name: 'responses items: storing and looking up',
    setup: KEYS,
    steps: [
      insert([]),
      lookup([]),
      lookup(['a']),
      insert([item('b', everything), item('a', message('hello')), item('c', 'just text', { refreshedAt: START - 2 * DAY })]),
      lookup(['c', 'missing', 'a', 'b', 'c']),
      lookup(['a', 'c'], TODAY),
      lookup(['a'], TODAY + 1),
      lookup(['a'], 0, 'k2'),
      rows(ROWS),
      insert([item('a', message('other key'), { apiKeyId: 'k2' }), item('d', 1, { itemHash: 'hash-a' }), item('e', 2, { itemHash: 'hash-a', refreshedAt: START - DAY }), item('D', 3, { itemHash: 'hash-a' })]),
      byHash([]),
      byHash(['hash-a', 'hash-b', 'none', 'hash-a']),
      byHash(['hash-a'], TODAY),
      byHash(['hash-a'], 0, 'k2'),
      // More hashes and ids than one query of the TypeScript takes.
      insert(Array.from({ length: 170 }, (_, at) => item(`n${at}`, at, { refreshedAt: START + (at % 3) * DAY }))),
      byHash(Array.from({ length: 170 }, (_, at) => `hash-n${169 - at}`)),
      lookup(Array.from({ length: 170 }, (_, at) => `n${169 - at}`)),
      { call: 'openaiResponsesItems.findOldestRefreshedAt', args: ['k1'] },
      { call: 'openaiResponsesItems.findOldestRefreshedAt', args: ['none'] },
      { call: 'openaiResponsesItems.deleteAll' },
      { call: 'openaiResponsesItems.findOldestRefreshedAt', args: ['k1'] },
    ],
  },
  {
    name: 'responses items: storing one again',
    setup: KEYS,
    steps: [
      insert([item('a', message('one')), item('b', message('two'))]),
      insert([item('a', message('one')), item('c', message('three'))]),
      insert([item('a', message('one'))], TODAY),
      // Key order does not make another item; content and content hash do.
      insert([item('a', { role: 'user', content: message('one').content, type: 'message' })]),
      insert([item('new', 1), item('a', message('changed'))]),
      insert([item('a', message('one'), { itemHash: 'other' })]),
      insert([item('d', 1), item('d', 1, { refreshedAt: START + DAY })]),
      insert([item('e', 1), item('e', 2)]),
      insert([item('e', 1), item('e', 1, { itemHash: 'other' })]),
      insert([item('e', 1), item('e', 1, { apiKeyId: 'k2' })]),
      insert([item('f', 1, { apiKeyId: 'gone' })]),
      insert([item('f', 1, { refreshedAt: -1 })]),
      rows(ROWS),
      // A later refresh moves the row on, an earlier one does not.
      insert([item('a', message('one'), { refreshedAt: START + 3 * DAY }), item('b', message('two'), { refreshedAt: START - DAY })]),
      rows(ROWS),
      // An expired row gives way to other content.
      insert([item('b', 'replaced')], TODAY + 1),
      insert([item('b', 'replaced', { refreshedAt: START + DAY })], TODAY + 1),
      lookup(['b']),
      insert([item('a', 'too fresh to replace')], TODAY + 1),
      // So does one in a layout this version does not read.
      sql(`UPDATE responses_items SET payload_json = '{"version":2}' WHERE id = 'c'`),
      lookup(['c']),
      insert([item('c', 'replaced')]),
      lookup(['c']),
      rows(ROWS),
    ],
  },
  {
    name: 'responses items: refreshing',
    setup: KEYS,
    steps: [
      insert([item('a', 1), item('b', 2), item('a', 1, { apiKeyId: 'k2' })]),
      refresh([], START),
      refresh([item('a', 1), item('b', 2), item('a', 1)], START + DAY),
      rows(ROWS),
      refresh([item('a', 1)], START),
      rows(ROWS),
      refresh([item('a', 1), item('a', 1, { apiKeyId: 'k2' })], START + 2 * DAY, TODAY),
      rows(ROWS),
      refresh([item('a', 1)], START + 9 * DAY, TODAY + 5 * DAY),
      refresh([item('b', 2), item('none', 2)], START + 3 * DAY),
      refresh([item('a', 7)], START + 9 * DAY),
      refresh([item('a', 1, { itemHash: 'other' })], START + 2 * DAY),
      refresh([item('a', 1, { apiKeyId: 'gone' })], START + 9 * DAY),
      refresh([item('a', 1)], -5),
      rows(ROWS),
    ],
  },
  {
    name: 'responses items: large texts move to files',
    setup: KEYS,
    steps: [
      insert([
        item('below', repeat('x!', LIMIT / 2 - 1)),
        item('at', message(repeat('x!', LIMIT / 2))),
        item('utf8', repeat('\u00e9', LIMIT / 2)),
        item('utf8-below', repeat('\u00e9', LIMIT / 2 - 1)),
        item('escapes', repeat('"\\\n\u0001\u00e9', 6000)),
      ]),
      insert([
        item('binary', { image: base64(24_576), again: base64(24_576), less: base64(24_573) }),
        item('binary-pad', [base64(24_577), base64(24_578)]),
        item('binary-loose', concat(base64(24_576), ' ')),
        item('image', { image_url: concat('data:image/png;base64,', base64(30_000)) }),
        item('image-odd', { image_url: concat('DATA:image/svg+xml;name=\u00e9;Base64,', base64(24_576)) }),
        item('image-small', { image_url: concat('data:image/png;base64,', base64(24_570)) }),
        item('image-bad', { image_url: concat('data:image/png;base64,', base64(30_000), '!') }),
        item('data-text', concat('data:text/plain,', repeat('hello ', 6000))),
        item('data-header', concat('data:', repeat('h', 250), ',', repeat('hello ', 6000))),
        item('data-header-long', concat('data:', repeat('h', 251), ',', repeat('hello ', 6000))),
        item('data-header-wide', concat('data:', repeat('\u00e9', 250), ',', repeat('hello ', 6000))),
        item('data-no-comma', concat('data:', repeat('hello ', 6000))),
        item('url', concat('https://example.com/', repeat('path!', 8000))),
        item('mail', concat('mailto:', repeat('path!', 8000))),
        item('scheme-long', concat(repeat('s', 64), ':', repeat('path!', 8000))),
        item('scheme-longer', concat(repeat('s', 65), ':', repeat('path!', 8000))),
        item('scheme-digit', concat('1a:', repeat('path!', 8000))),
        item('scheme-odd', concat('a+.-1://', repeat('path!', 8000))),
        item('scheme-none', concat('://', repeat('path!', 8000))),
      ]),
      lookup(['below', 'at', 'utf8', 'utf8-below', 'escapes', 'binary', 'binary-pad', 'binary-loose', 'image', 'image-odd', 'image-small', 'image-bad', 'data-text', 'data-header', 'data-header-long', 'data-header-wide', 'data-no-comma', 'url', 'mail', 'scheme-long', 'scheme-longer', 'scheme-digit', 'scheme-odd', 'scheme-none']),
      // Read synchronously later on, so never spilled.
      insert([item('kept', { arguments: repeat('a ', LIMIT), encrypted_content: { deep: [repeat('b ', LIMIT)] }, fingerprint: repeat('c ', LIMIT), other: repeat('d ', LIMIT) })]),
      lookup(['kept']),
      insert([item('sentinels', [
        { $flowayLazyText: [] }, { $flowayLazyText: 'x', more: 1 }, { $flowayEscaped: { $flowayLazyText: [1] } }, { $flowayEscaped: 1 }, { $flowayLazyText: repeat('e ', LIMIT) }, { other: 1 }, {},
      ])]),
      lookup(['sentinels']),
      rows(FILES),
      // Files stay staged when their row cannot be written.
      sql("CREATE TRIGGER full BEFORE INSERT ON responses_items BEGIN SELECT RAISE(ABORT, 'no room'); END"),
      insert([item('unstored', repeat('x!', LIMIT))]),
      rows(FILES),
      sql('DROP TRIGGER full'),
    ],
  },
  {
    name: 'responses items: a large payload moves to a file',
    setup: KEYS,
    steps: [
      insert([item('bulky', bulky), item('small', 1), item('mixed', { bulky, text: repeat('x!', LIMIT) })]),
      lookup(['bulky', 'mixed', 'small']),
      rows(FILES),
      insert([item('bulky', bulky, { refreshedAt: START + DAY })]),
      insert([item('bulky', 'expired')], TODAY + 2 * DAY),
      insert([item('bulky', 'replaced', { refreshedAt: START + 3 * DAY })], TODAY + 2 * DAY),
      rows(FILES),
      files('/objects/', 'corrupt'),
      lookup(['mixed']),
      files('/objects/', 'truncate'),
      lookup(['mixed']),
      files('/objects/', 'delete'),
      lookup(['mixed']),
      { call: 'openaiResponsesItems.deleteExpiredBatch', args: ['k1', START, 1] },
      rows(FILES),
      { call: 'openaiResponsesItems.deleteAll' },
      rows(FILES),
    ],
  },
  {
    name: 'responses items: storing spilled text again',
    setup: KEYS,
    steps: [
      insert([item('a', { image_url: concat('data:image/png;base64,', base64(30_000)), text: repeat('long text ', 4000), arguments: 'short' })]),
      insert([
        item('copy', { $stored: ['k1', 'a'] }),
        item('elsewhere', { $stored: ['k1', 'a'] }, { apiKeyId: 'k2' }),
      ]),
      // The same item whether its texts are spilled or not.
      insert([item('a', { $stored: ['k1', 'a'] })]),
      insert([item('copy', { image_url: concat('data:image/png;base64,', base64(30_000)), text: repeat('long text ', 4000), arguments: 'short' })]),
      refresh([item('a', { $stored: ['k1', 'a'] })], START + DAY),
      insert([item('text', repeat('long text ', 4000)), item('image', concat('data:image/png;base64,', base64(30_000)))]),
      insert([
        item('joined', concat('<', { $stored: ['k1', 'text'] }, '|', { $stored: ['k1', 'image'] }, '>')),
        item('joined-long', concat(repeat('before ', 8000), { $stored: ['k1', 'text'] }, 'after')),
        item('joined-binary', concat({ $stored: ['k1', 'image'] }, base64(24_576))),
        item('unspilled', { arguments: { $stored: ['k1', 'text'] }, fingerprint: [concat('x', { $stored: ['k1', 'image'] })] }),
      ]),
      lookup(['copy', 'joined', 'joined-long', 'joined-binary', 'unspilled']),
      lookup(['elsewhere'], 0, 'k2'),
      rows(FILES),
      files('.txt', 'corrupt'),
      insert([item('n1', { $stored: ['k1', 'text'] })]),
      insert([item('n1', { arguments: { $stored: ['k1', 'text'] } })]),
      files('.txt', 'truncate'),
      insert([item('n1', { $stored: ['k1', 'text'] })]),
      files('.txt', 'delete'),
      insert([item('n1', { $stored: ['k1', 'text'] })]),
      insert([item('n1', { arguments: { $stored: ['k1', 'text'] } })]),
      // The item itself still reads: its files are only opened on demand.
      lookup(['text']),
      rows(ROWS),
    ],
  },
  {
    name: 'responses items: stored payloads that do not read',
    setup: KEYS,
    steps: [
      insert([item('x', 1)]),
      ...descriptor([]),
      ...descriptor({ version: 3 }),
      ...descriptor({ version: 3.0, storage: 'inline', encoding: 'br', sha256: 'ab'.repeat(32), payload: '' }),
      ...descriptor({ version: 3, storage: 'elsewhere', encoding: 'gzip' }),
      ...descriptor(inline({ item: 'reads' })),
      ...descriptor(inline({ item: 'reads' }, { payload: 7 })),
      ...descriptor(inline({ item: 'reads' }, { sha256: 'AB'.repeat(32) })),
      ...descriptor(inline({ item: 'reads' }, { sha256: 'ab'.repeat(32) })),
      ...descriptor(inline({ item: 'reads' }, { sha256: 'ab'.repeat(31) })),
      ...descriptor(inline('no item')),
      ...descriptor(inline({ items: 1 })),
      ...descriptor(inline({ item: null, more: 1 })),
      ...descriptor({ version: 3, storage: 'file', encoding: 'gzip', sha256: 'ab'.repeat(32), byteLength: 3 }),
      ...descriptor({ version: 3, storage: 'file', encoding: 'gzip', sha256: 'ab'.repeat(32), byteLength: -3 }),
      ...descriptor({ version: 3, storage: 'file', encoding: 'gzip', sha256: 'ab'.repeat(32), byteLength: 1.5 }),
      ...descriptor({ version: 3, storage: 'file', encoding: 'gzip', sha256: 'ab'.repeat(32) }),
      ...skeleton({ $flowayLazyText: [blob()] }),
      ...skeleton({ $flowayLazyText: ['a', '', 'b', blob(), blob({ e: 'utf8', rb: 5, tb: 5, jb: 6 })] }),
      ...skeleton({ $flowayLazyText: [] }),
      ...skeleton({ $flowayLazyText: 'text' }),
      ...skeleton({ $flowayLazyText: ['text'] }),
      ...skeleton({ $flowayLazyText: [7] }),
      ...skeleton({ $flowayLazyText: [[]] }),
      ...skeleton({ $flowayEscaped: 'x' }),
      ...skeleton({ $flowayEscaped: { $flowayLazyText: { $flowayLazyText: [blob()] } } }),
      ...[
        { k: '' }, { k: 1 }, { e: 'hex' }, { rb: '4' }, { rb: -4 }, { rb: 4.5 }, { tb: -8 }, { jb: 1.5 }, { s: 'ab' }, { ph: 7 },
        { rb: 7 }, { jb: 9 }, { e: 'utf8' }, { e: 'utf8', rb: 8, jb: 7 }, { e: 'utf8', rb: 8, jb: 8 },
        { ph: '' }, { ph: 'XY' }, { ph: 'f'.repeat(33) }, { rb: 0, tb: 0, jb: 0 }, { rb: 0, tb: 0, jb: 0, ph: '0' },
      ].flatMap(over => skeleton({ $flowayLazyText: [blob(over)] })),
    ],
  },
  {
    name: 'responses items: an inline payload does not own a file',
    setup: [
      ...KEYS,
      `INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after) VALUES ('f', 'responses-item', json_array('k1', 'x'), 'staged', 1)`,
      `INSERT INTO responses_items (id, api_key_id, payload_json, item_hash, payload_hash, payload_file_key, refreshed_at) VALUES ('x', 'k1', '${JSON.stringify(inline({ item: 1 }))}', 'h', 'p', 'f', 0)`,
    ],
    steps: [lookup(['x'])],
  },
];
