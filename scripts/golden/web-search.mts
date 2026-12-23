// Generates crates/gateway/web-search/tests/web-search.generated.json: searches,
// page reads and commands run by gateway/web-search against backends that
// answer with made-up bodies, with the requests they made.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/web-search.mts [cases] [seed] [file]

import { writeFileSync } from 'node:fs';

import { chance, many, oneOf, pick, prose, raw, realize, reseed, word } from './translate/random.mts';
import { ts } from './translate/setup.mts';

type Any = any;
const search = await ts('../gateway/web-search/src/index.ts');
const { resolveConfiguredWebSearchBackend } = await ts('../gateway/web-search/src/backend.ts');

const CASES = Number(process.argv[2] ?? 250);
reseed(Number(process.argv[3] ?? 21));

const now = Date.now();
globalThis.Date = class extends Date {
  constructor(...args: []) {
    super(...(args.length === 0 ? [now] : args) as []);
  }
} as DateConstructor;

// ── Backends that answer as told ──

type Answer = { status: number; body: string } | { error: string };
let answers: { key: string; answers: Answer[] }[] = [];
let requests: { url: string; method: string; headers: Record<string, string>; body: string | null }[] = [];
let answerFor: (url: string, body: string) => Answer[] = () => [];
globalThis.fetch = (async (url: string, init: RequestInit) => {
  const body = (init.body ?? null) as string | null;
  requests.push({ url, method: init.method!, headers: init.headers as Record<string, string>, body });
  const key = `${url}\n${body ?? ''}`;
  let entry = answers.find(known => known.key === key);
  if (entry === undefined) {
    entry = { key, answers: answerFor(url, body ?? '') };
    answers.push(entry);
  }
  const at = requests.filter(request => `${request.url}\n${request.body ?? ''}` === key).length - 1;
  const answer = entry.answers[Math.min(at, entry.answers.length - 1)];
  if ('error' in answer) throw new TypeError(answer.error);
  return new Response(Buffer.from(answer.body, 'base64'), { status: answer.status });
}) as Any;
const realSetTimeout = globalThis.setTimeout;
globalThis.setTimeout = ((run: () => void) => realSetTimeout(run, 0)) as Any;

const base64 = (body: string) => Buffer.from(body).toString('base64');
const junk = () => oneOf([null, 5, true, '', '  ', [], {}, [1], { url: 5 }]);
const maybe = (percent: number, value: () => unknown) => chance(percent) ? value() : chance(15) ? junk() : undefined;
const HOSTS = ['example.com', 'www.example.com', 'evil-example.com', 'docs.site.org', 'a.b.c.io', '192.168.0.1', '[::1]'];
const url = () => `https://${oneOf(HOSTS)}/${word()}${chance(20) ? '#part' : ''}`;
const anyUrl = () => chance(90) ? url() : oneOf(['not a url', ' https://trimmed.io/x ', '', 'mailto:a@b.c', 'http://']);
const long = () => oneOf(['é', 'ab ', '\u{1f600}', 'İx']).repeat(oneOf([500, 1_024, 2_100, 6_000]));
const text = () => chance(12) ? long() : chance(10) ? ` ${prose()}\n` : chance(4) ? 'cut \ud83d' : prose();

const searchHit = () => chance(8) ? junk() : ({
  title: maybe(92, text), url: maybe(92, anyUrl), content: maybe(85, text), description: maybe(50, text),
  published_date: maybe(40, () => '2026-01-02'), publishedTime: maybe(40, () => ' 2026-01-02 '),
  lastUpdatedAt: maybe(40, () => '2026-01-03T00:00:00Z'), crawledAt: maybe(40, () => '2025-12-31'),
  images: maybe(30, () => many(pick(4), imageHit)),
});
const imageHit = (): unknown => chance(20) ? anyUrl() : chance(8) ? junk() : ({
  url: maybe(90, anyUrl), imageUrl: maybe(90, anyUrl), hostPageUrl: maybe(60, anyUrl), title: maybe(70, text), caption: maybe(50, text),
  description: maybe(50, text), domain: maybe(30, word),
});
const page = (requested: string[]) => ({
  url: maybe(95, () => chance(75) && requested.length > 0 ? oneOf(requested).replace(chance(50) ? /#.*/ : /$^/, '') : url()),
  title: maybe(60, text), content: maybe(90, text), raw_content: maybe(90, text), error: maybe(60, prose),
});
const goodBody = (requested: string[]): unknown => {
  const hits = many(pick(6), searchHit);
  const images = many(pick(6), imageHit);
  const data = chance(50) ? hits : chance(60) ? images : page(requested);
  return {
    results: maybe(90, () => requested.length > 0 ? requested.flatMap(url => chance(70) ? [chance(80) ? { ...page([]), url } : page(requested)] : []) : hits),
    failed_results: maybe(50, () => many(pick(3), () => page(requested))),
    images: maybe(60, () => images),
    webResults: maybe(90, () => hits),
    imageResults: maybe(90, () => images),
    code: maybe(95, () => oneOf([200, 200, 200, raw('2e2'), 404])),
    data: maybe(92, () => data),
    name: maybe(30, () => 'AssertionFailureError'),
    message: maybe(30, () => oneOf(['No Search Results available for query', prose()])),
    ...page(requested),
  };
};
const errorBody = (): string => oneOf<() => string>([
  () => '',
  () => prose(),
  () => '\ufeffmarked',
  () => `<html>${'é'.repeat(oneOf([10, 4_093, 4_094, 9_000]))}`,
  () => `x${'é'.repeat(5_000)}`,
  () => 'null',
  () => '"text"',
  () => JSON.stringify(Object.fromEntries(['detail', 'error', 'message', 'userMessage', 'technicalDetails', 'code', 'name'].filter(() => chance(50))
    .map(name => [name, oneOf([prose(), 5, { message: prose() }, { message: 5 }, name === 'code' ? 422 : 'AssertionFailureError', 'no search results'])]))),
])();
// A body that is no JSON fails with a text of its own in each implementation.
const answer = (requested: string[]): Answer => {
  if (chance(8)) return { error: oneOf(['fetch failed', 'socket hang up']) };
  const status = chance(72) ? oneOf([200, 200, 200, 200, 201, 202]) : oneOf([400, 401, 413, 422, 429, 430, 500, 502, 503, 504, 520]);
  const body = status < 300 ? realize(chance(95) ? goodBody(requested) : junk()) : errorBody();
  return { status, body: base64(body) };
};
const requestedOf = (body: string): string[] => {
  const parsed = body === '' ? {} : JSON.parse(body);
  return Array.isArray(parsed.urls) ? parsed.urls : typeof parsed.url === 'string' ? [parsed.url] : [];
};
answerFor = (_, body) => many(1 + pick(chance(20) ? 6 : 2), () => answer(requestedOf(body)));

const record = async <T>(run: () => Promise<T>) => {
  answers = [];
  requests = [];
  const outcome = await run().then(value => ({ value }), (error: Error) => ({ thrown: error.message }));
  requests.sort((left, right) => JSON.stringify(left) < JSON.stringify(right) ? -1 : 1);
  return { answers, requests, outcome };
};

// ── Cases ──

const BACKENDS = ['tavily', 'microsoft-web-iq', 'jina'];
const config = (backend: string, key = 'key-1') => ({
  backend, tavily: { apiKey: key }, microsoftWebIq: { apiKey: key }, jina: { apiKey: key },
  passthroughOpenAiSearch: { enabled: false, upstreamId: '', model: '' },
});
const DOMAINS = ['example.com', ' Example.COM ', 'site.org', 'a.b.c.io', 'https://x.y', 'localhost', '-bad.com', 'bad-.com', 'x..y', `${'l'.repeat(63)}.com`, `${'l'.repeat(64)}.com`, 'İ.com', ''];
const domains = () => many(pick(4), () => oneOf(DOMAINS));
const LANGUAGES = ['en', 'EN-us', 'en_US', 'zh', 'zh-Hans', 'zh_Hans_CN', 'zh-SG', 'zh-Hant-TW', 'zh-HK', 'zh-mo', 'he', 'he-IL', 'sr-ME', 'sr_me', 'pt-BR', 'pt-pt', 'es-419', 'fil', 'haw-US', 'xx', ' de ', '', '-', 'e1', 'yue'];
const query = () => chance(4) ? '  ' : chance(4) ? 'q'.repeat(oneOf([1_000, 1_001])) : chance(5) ? '\u{1f600}'.repeat(501) : chance(20) ? ' a&b=c d+é%~* \n' : prose();
const DATES = ['2026-01-02T03:04:05Z', '2026-01-02T03:04:05.678Z', '2025-12-31T23:30:00-05:00', '1999-01-01T00:00:00Z', '2027-06-01T00:00:00.1+08:00'];

const request = () => {
  const dates = [...new Set([oneOf(DATES), oneOf(DATES)])].sort((a, b) => Date.parse(a) - Date.parse(b));
  const [after, before] = chance(60) ? [] : [chance(70) ? dates[0] : undefined, chance(70) ? dates.at(-1) : undefined];
  return {
    query: query(),
    ...(chance(35) ? { allowedDomains: domains() } : {}),
    ...(chance(35) ? { blockedDomains: domains() } : {}),
    ...(chance(50) ? { userLocation: {
      ...(chance(70) ? { country: oneOf(['us', 'DE', ' fr ', 'USA', 'ſs', '', 'u1']) } : {}),
      ...(chance(50) ? { coordinates: { latitude: oneOf([1.5, -90, 90.1, 0.0000001]), longitude: oneOf([180, -180.5, 1e-7, 12.25]) } } : {}),
    } } : {}),
    ...(chance(50) ? { language: oneOf(LANGUAGES) } : {}),
    ...(chance(60) ? { maxResults: oneOf([1, 3, 10, 20, 40]) } : {}),
    ...(chance(30) ? { recencyDays: oneOf([0, 1, 2, 7, 8, 30, 31, 400]) } : {}),
    ...(after === undefined ? {} : { publishedAfter: after }),
    ...(before === undefined ? {} : { publishedBefore: before }),
  };
};
const direct = async () => {
  const backend = oneOf(BACKENDS);
  const { impl } = resolveConfiguredWebSearchBackend(config(backend));
  const kind = oneOf(['search', 'searchImages', 'fetchPage', 'fetchPage']);
  const asked = kind === 'fetchPage'
    ? { urls: many(pick(5), anyUrl), ...(chance(50) ? { maxBytes: oneOf([1, 5, 100, 60_000, 600_000]) } : {}) }
    : request();
  const { publishedAfter, publishedBefore } = asked as Any;
  return {
    kind,
    backend,
    request: { ...asked, ...(publishedAfter === undefined ? {} : { after: Date.parse(publishedAfter) }), ...(publishedBefore === undefined ? {} : { before: Date.parse(publishedBefore) }) },
    ...await record(() => impl[kind](asked)),
  };
};

const operand = (fields: Record<string, () => unknown>) => chance(5)
  ? junk()
  : Object.fromEntries(Object.entries(fields).flatMap(([name, value]) => {
      const made = maybe(88, value);
      return made === undefined ? [] : [[name, made]];
    }));
const commandList = (entry: () => unknown) => chance(6) ? oneOf([null, 'x', 5, true, {}]) : many(pick(4), entry);
const commands = (known: string[]) => {
  const ref = () => chance(85) ? oneOf(known) : oneOf(['turn0search1', 'https://', 'ftp://example.com/x', 'HTTP://Example.com', 'https://x.io/ü']);
  const all: Record<string, () => unknown> = {
    search_query: () => commandList(() => operand({ q: query, recency: () => oneOf([0, 1, 7, 30, 365, 1.5, -1]), domains: () => chance(80) ? domains() : [5, 'example.com'], ...(chance(4) ? { extra: word } : {}) })),
    open: () => commandList(() => operand({ ref_id: ref, ...(chance(5) ? { lineno: () => 5 } : {}) })),
    find: () => commandList(() => operand({ ref_id: ref, pattern: () => oneOf(['the', 'E', 'é', 'x', '\u{1f600}', 'nothing like it', ' ']) })),
    response_length: () => oneOf(['short', 'medium', 'long', 'long', 'huge', null]),
    ...(chance(8) ? { click: () => oneOf([[{ id: 1 }, {}], [], {}, null]), image_query: () => [{}] } : {}),
  };
  return Object.fromEntries(Object.keys(all).filter(() => chance(55)).map(name => [name, all[name]()]));
};

const session = async () => {
  const backend = oneOf([...BACKENDS, ...BACKENDS, ...BACKENDS, 'disabled']);
  const key = chance(6) ? '' : 'key-2';
  const usage: Record<string, unknown>[] = [];
  const repo = {
    webSearchConfig: { get: async () => config(backend, key) },
    webSearchUsage: { record: async (row: Record<string, unknown>) => void usage.push(row) },
  };
  const filters = {
    ...(chance(35) ? { allowedDomains: domains() } : {}),
    ...(chance(35) ? { blockedDomains: domains() } : {}),
    ...(chance(30) ? { userLocation: { country: 'FR' } } : {}),
    ...(chance(70) ? { maxResults: oneOf([10, 20, 40]) } : {}),
  };
  const known = many(4, url);
  const includeSearchActionSources = chance(50);
  const rounds = many(1 + pick(3), () => commands(known));
  const shared = search.createLocalWebSearchService({ repo }).createSession({ apiKeyId: 'k1', filters, includeSearchActionSources });
  const recorded = await record(async () => {
    const outcomes = [];
    for (const args of rounds as Any[]) {
      const support = (() => {
        try {
          search.assertLocalWebSearchSupport(args);
          return null;
        } catch (error) {
          return (error as Error).message;
        }
      })();
      const session = search.isSearchResponseLength(args.response_length) ? { ...shared, responseLength: args.response_length } : shared;
      const parsed = search.parseWebSearchOperations(args);
      const batch = await search.startBatchFetch(parsed, session);
      const settled = async (run: () => Promise<unknown>) => run().catch((error: Error) => ({ error: error.message }));
      const calls = [];
      for (const op of parsed.ops) {
        calls.push([await settled(() => search.executeOperationToIr(op, session, batch)), await settled(() => search.executeOperationToText(op, session, batch))]);
      }
      const searches = parsed.ops.filter((op: Any) => op.kind === 'search' && op.error === undefined);
      const together = searches.length === 0 ? null : await search.runBackendSearchMulti(searches, session);
      outcomes.push({ support, calls, together });
    }
    return outcomes;
  });
  const totals: Record<string, number> = {};
  for (const row of usage) totals[`${row.backend} ${row.keyId} ${row.action} ${row.hour}`] = (totals[`${row.backend} ${row.keyId} ${row.action} ${row.hour}`] ?? 0) + Number(row.requests);
  return { kind: 'session', backend, key, filters, includeSearchActionSources, rounds, usage: Object.entries(totals).filter(([, count]) => count > 0).sort(), ...recorded };
};
const connection = async () => {
  const backend = oneOf([...BACKENDS, ...BACKENDS, 'disabled']);
  const key = chance(6) ? '' : 'key-2';
  return { kind: 'connection', backend, key, ...await record(() => search.testWebSearchConfigConnection(config(backend, key))) };
};

const cases = [];
for (let index = 0; index < CASES; index += 1) cases.push(await (index % 10 === 0 ? connection : chance(60) ? direct : session)());

const configs = many(120, () => {
  const value: unknown = (chance(4) ? junk() : {
    backend: chance(80) ? oneOf([...BACKENDS, 'disabled']) : oneOf(['bing', null, 5, { a: 1 }, undefined]),
    ...Object.fromEntries(['tavily', 'microsoftWebIq', 'jina'].flatMap(name => chance(3) ? [] : [[name, chance(4) ? junk() : { apiKey: chance(4) ? 5 : ` k${word()} ` }]])),
    passthroughOpenAiSearch: chance(5) ? junk() : { enabled: chance(5) ? 1 : chance(50), upstreamId: chance(5) ? null : oneOf(['', 'up_1 ', ' ']), model: oneOf(['', ' m']) },
  });
  try {
    return { input: value ?? null, config: search.parseWebSearchConfigStrict(value ?? null) };
  } catch (error) {
    return { input: value ?? null, error: (error as Error).message };
  }
});
const hostnames = [...HOSTS.map(host => `https://${host}/`), 'x', 'mailto:a@b.c', 'HTTP://ÜBER.de:8080/x', 'file:///x'].map(url => [url, search.extractUrlHostname(url) ?? null]);
const entries = DOMAINS.map(domain => [domain, search.normalizeDomainEntry(domain)]);
const cuts = ['', 'abc', 'ab\u{1f600}c', 'a\ud83d', '\ud83d\ud83d'].flatMap(text => [0, 1, 2, 3, 4].map(max => JSON.stringify([text, max, search.truncatePreservingCodePoints(text, max)])));

const file = process.argv[4] ?? 'crates/gateway/web-search/tests/web-search.generated.json';
writeFileSync(file, `${JSON.stringify({ now, cases, configs, hostnames, entries, cuts })}\n`);
const kinds = Object.groupBy(cases, ({ kind }: Any) => kind);
console.log(`${Object.entries(kinds).map(([kind, list]) => `${list!.length} ${kind}`).join(', ')}, ${cases.reduce((sum, { requests }) => sum + requests.length, 0)} requests, ${cases.filter(({ outcome }: Any) => 'thrown' in outcome).length} thrown -> ${file}`);
