// The four protocols that generate text, each to upstreams of every one. The
// payloads and streams are those of the translation vectors.

import { anthropic } from '../translate/anthropic.mts';
import { chat } from '../translate/chat.mts';
import { gemini } from '../translate/gemini.mts';
import { ARGUMENTS, type ProtocolCases } from '../translate/random.mts';
import { responses } from '../translate/responses.mts';
import { answerEvents, answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, prose, refusal, some, sse, type Answer, type Received, type Suite } from './harness.mts';

type Any = any;

interface Protocol {
  cases: ProtocolCases;
  /** Whether a request goes to an upstream of the protocol. */
  serves: (url: string) => boolean;
  /** Whether it only has its tokens counted, and what to answer. */
  counts?: (url: string) => (() => unknown) | undefined;
  /** Ends its streams with `[DONE]`. */
  done: boolean;
  /** Adds what only passes between the gateway and an upstream, or a client. */
  season: (events: Any[]) => void;
  request: (payload: Any) => { path: string; body: unknown; headers?: [string, string][] };
  /** What the frames of a response that was not streamed would have been. */
  unroll: (body: Any) => Any[];
  /** Keeps what a client has to carry from `events` into its next request. */
  carry: (next: Any, events: Any[]) => void;
}

const OPAQUE = ['cGxhaW4=', 'opaque text', '-_-_', '', 'x'.repeat(200)];
const COUNTS = [0, 3, 12, 250];
const oddUsage = () => oneOf<() => unknown>([
  () => ({ prompt_tokens: 0, completion_tokens: 0, total_tokens: 0, prompt_tokens_details: { cached_tokens: 64 } }),
  () => ({ prompt_tokens: 100, completion_tokens: 10, total_tokens: oneOf([110, 140, 170]), prompt_cache_hit_tokens: oneOf([0, 40]), prompt_cache_miss_tokens: 60 }),
  () => ({ prompt_tokens: oneOf(COUNTS), completion_tokens: oneOf(COUNTS), total_tokens: oneOf(COUNTS), cached_tokens: oneOf([5, 200]), reasoning_tokens: 4 }),
  () => ({ prompt_tokens: 100, completion_tokens: 10, total_tokens: oneOf([110, 140, 145]), prompt_tokens_details: { cached_tokens: 30, cache_write_tokens: 5 } }),
  () => null,
  () => ({}),
])();

const BETAS = ['claude-code-20250219', 'context-1m-2025-08-07', 'extended-cache-ttl-2025-04-11', ' interleaved-thinking-2025-05-14 ', '', 'a b'];
const BILLING = ['x-anthropic-billing-header: cc_version=2; cch=00000;', 'x-anthropic-billing-header: a\nYou help. CCH=abcdef1; and cch=12', 'keep\nx-anthropic-billing-header\nthis'];
const searchTool = () => ({
  type: oneOf(['web_search_20250305', 'web_search_20250305', 'web_search_20260209']), ...some({
    name: [92, () => chance(96) ? 'web_search' : 'other'], max_uses: [30, () => pick(3)], allowed_domains: [20, () => oneOf([['a.example', ' a.example ', 'B.example'], [], [' ']])],
    blocked_domains: [20, () => ['c.example']], user_location: [30, () => ({ type: 'approximate', ...some({ country: [70, () => 'DE'], city: [30, () => 'Berlin'] }) })],
  }),
});
const probe = () => ({
  model: 'any', max_tokens: chance(90) ? 1 : 2, messages: [{ role: chance(95) ? 'user' : 'assistant', content: chance(50) ? oneOf(['Hi', 'test', 'Hi!']) : [{ type: 'text', text: oneOf(['Hi', 'test']) }, ...chance(10) ? [{ type: 'text', text: 'Hi' }] : []] }],
  ...some({ stream: [60, () => true], tools: [10, () => []], system: [30, () => 'S'] }),
});

const PROTOCOLS: Record<string, Protocol> = {
  openaiChatCompletions: {
    cases: chat,
    serves: url => url.endsWith('/chat/completions'),
    done: true,
    season: events => {
      for (const { usage } of events) if (usage?.prompt_tokens_details?.cached_tokens === null) usage.prompt_tokens_details.cached_tokens = 0;
      // Another id would be made of one that is empty, each time, and what is sealed has a hash of it.
      for (const event of events) if (event.id === '' && event.choices?.length > 0) event.id = 'chatcmpl-up';
      // TypeScript fails on a chunk without choices, and on a choice without a delta.
      for (const event of events) if (event.error === 5) event.error = 'five';
      // What follows an error it reads as far as it gets.
      const broken = events.findIndex(event => event.error !== undefined);
      if (broken >= 0) events.splice(broken + 1);
      for (const choice of events.flatMap(event => event.choices ?? [])) choice.delta ??= {};
      const chunks = events.filter(event => event.choices?.length > 0);
      if (chunks.length === 0) return;
      const near = () => oneOf(chunks);
      const add = (delta: unknown) => {
        const event = near();
        events.splice(events.indexOf(event) + pick(2), 0, { ...event, choices: [{ index: event.choices[0].index, delta, finish_reason: null }] });
      };
      if (chance(25)) add({ reasoning_opaque: oneOf(OPAQUE) });
      if (chance(8)) add({ reasoning_opaque: oneOf(OPAQUE), content: 'x' });
      if (chance(20)) add({ reasoning_details: [{ type: 'reasoning.encrypted', data: oneOf(OPAQUE), id: 'rs_1' }, { type: 'reasoning.text', text: prose() }] });
      const last = events.at(-1);
      if (last.usage !== undefined && chance(35)) last.usage = oddUsage();
      if (last.usage !== undefined && chance(15)) last.choices = near().choices;
      if (chance(10)) events.splice(pick(events.length), 0, { ...near(), choices: [], usage: oddUsage() });
    },
    request: payload => ({ path: oneOf(['/v1/chat/completions', '/chat/completions']), body: payload }),
    unroll: body => [{
      ...body,
      choices: (body.choices ?? []).map(({ message, ...choice }: Any) => ({ ...choice, delta: { ...message, ...message.tool_calls === undefined ? {} : { tool_calls: message.tool_calls.map((call: Any, index: number) => ({ index, ...call })) } } })),
    }],
    carry: (next, events) => {
      next.messages = next.messages.filter((message: Any) => message !== undefined);
      for (const message of next.messages) if (message.tool_calls) message.tool_calls = message.tool_calls.filter((call: Any) => call !== undefined);
      const opaque = events.flatMap(event => event.choices ?? []).filter(choice => choice.index === 0 && typeof choice.delta?.reasoning_opaque === 'string').at(-1)?.delta.reasoning_opaque;
      const message = next.messages.findLast((message: Any) => message.role === 'assistant');
      if (opaque !== undefined && message !== undefined && chance(90)) message.reasoning_opaque = opaque;
    },
  },
  anthropicMessages: {
    cases: anthropic,
    serves: url => url.endsWith('/messages') || url.endsWith('/messages/count_tokens'),
    counts: url => url.endsWith('/count_tokens') ? () => oneOf<unknown>([{ input_tokens: 12 }, { input_tokens: 0, more: [1] }, { total_tokens: 7 }, {}, { input_tokens: '5' }]) : undefined,
    done: false,
    season: events => {
      const broken = events.findIndex(event => event.type === 'error');
      if (broken >= 0) events.splice(broken + 1);
      // Text for a block that is no text is an error, in other words.
      const blocks = events.filter(event => event.type === 'content_block_start');
      const isMisplaced = (event: Any) => event.delta?.type === 'text_delta' && blocks.find(({ index }) => index === event.index)?.content_block.type !== 'text';
      events.splice(0, events.length, ...events.filter(event => !isMisplaced(event)));
      for (const event of events) {
        for (const citation of [event.delta?.citation, ...event.content_block?.citations ?? []]) {
          if (citation?.type === 'search_result_location') citation.search_result_index = pick(4);
        }
        // TypeScript forgets the output that was stated before.
        if (event.type === 'message_delta') event.usage.output_tokens ??= 0;
        if (event.type === 'message_delta' && chance(5)) delete event.usage;
      }
    },
    request: payload => {
      const headers: [string, string][] = [];
      if (chance(25)) headers.push(['anthropic-beta', some10(BETAS)]);
      if (chance(8)) headers.push(['anthropic-beta', oneOf(BETAS)]);
      if (chance(20)) headers.push(['user-agent', oneOf(['claude-cli/2.1.0 (external, cli)', 'Claude-CLI/2.0.14', 'claude-cli/2.1', 'claude-cli/x.1.2'])]);
      if (chance(3)) payload[oneOf(['anthropic_beta', 'betas'])] = ['x'];
      if (chance(15)) payload.cache_control = { type: 'ephemeral', ...some({ ttl: [50, () => oneOf(['5m', '1h'])] }) };
      // TypeScript fails on a block without a text.
      if (Array.isArray(payload.system)) payload.system = payload.system.filter((block: Any) => block.text !== undefined);
      if (chance(15) && payload.system !== undefined) payload.system = chance(50) ? oneOf(BILLING) : [{ type: 'text', text: oneOf(BILLING) }, ...Array.isArray(payload.system) ? payload.system : []];
      if (Array.isArray(payload.tools)) payload.tools = payload.tools.flatMap((tool: Any) => tool.type?.startsWith('web_search') ? chance(97) ? [searchTool()] : [searchTool(), searchTool()] : [tool]);
      if (chance(35)) payload.tools = [...(payload.tools ?? []).filter((tool: Any) => !tool.type?.startsWith('web_search')), searchTool(), ...chance(3) ? [{ name: 'web_search', input_schema: {} }] : []];
      const count = chance(12) ? '/count_tokens' : '';
      return { path: `${oneOf(['/v1/messages', '/messages'])}${count}`, body: payload, headers };
    },
    unroll: body => [
      { type: 'message_start', message: body }, ...(body.content ?? []).flatMap((content_block: Any, index: number) => [{ type: 'content_block_start', index, content_block }, { type: 'content_block_stop', index }]),
      { type: 'message_stop' },
    ],
    carry: (next, events) => {
      const found = events.filter(event => event.type === 'content_block_start' && event.content_block.type === 'text')
        .map(({ index }) => events.filter(event => event.index === index && event.delta?.type === 'citations_delta').map(event => event.delta.citation));
      const texts = next.messages.at(-2).content.filter((block: Any) => block.type === 'text');
      if (texts.length === found.length) texts.forEach((text: Any, at: number) => { if (found[at]!.length > 0) text.citations = found[at]; });
    },
  },
};
/** Those that Rust serves so far. */
const PORTED = Object.keys(PROTOCOLS);
void [gemini, responses];

const events = (text: string): Any[] => text.split('\n\n').flatMap(block => {
  const data = block.split('\n').filter(line => line.startsWith('data:')).map(line => line.slice(5).trim()).join('\n');
  return data === '' || data === '[DONE]' ? [] : [JSON.parse(data)];
});

const OPTIONS = {
  vendorDialect: [30, () => oneOf(['deepseek', 'qwen', 'mistral'])],
  usageCachedTokensAccounting: [30, () => oneOf(['exclusive', 'auto'])],
  stripPromptCacheKey: [30, () => true],
  instructionRole: [30, () => oneOf(['system', 'developer'])],
  inlineSystem: [30, () => oneOf(['rewrite-disallowed', 'rewrite-all'])],
  emptyToolsToolChoiceNone: [30, () => true],
  openaiChatCompletionsCustomTools: [40, () => 'shim'],
  anthropicMessagesWebSearch: [40, () => 'shim'],
  anthropicMessagesStripBillingAttribution: [40, () => true],
} satisfies Record<string, [number, () => unknown]>;

const options = () => {
  const chosen: Any = some(OPTIONS);
  // TypeScript fails on custom tools for Mistral.
  if (chosen.vendorDialect === 'mistral') chosen.openaiChatCompletionsCustomTools = 'shim';
  return chosen;
};

const some10 = (values: readonly string[]) => values.filter(() => chance(30)).join(',');

/** A search for what the model asks. */
const QUERIES = ['{"query":"weather in Paris"}', '{"query":" wörld "}', '{"query":"x"}', '{"query":""}', `{"query":"${'long '.repeat(201)}"}`, '{"query":5}'];
const searchAnswer = (): Answer => {
  if (chance(15)) return refusal([{ detail: { error: 'no key' } }, { error: 'x' }]);
  return answerJson({ results: many(pick(4), () => ({ title: prose(), url: `https://${oneOf(['a', 'b'])}.example/`, ...some({ content: [90, () => prose()], published_date: [40, () => '2026-01-01'] }) })) });
};
const SEARCH_CONFIGS = ["backend = 'tavily', tavily_api_key = 'key-search'", "backend = 'tavily', tavily_api_key = ''", "backend = 'disabled'"];
const settings = () => {
  const settings = some({ streamItemSerialization: [40, () => 'always'], anthropicMessagesCacheTtl: [60, () => oneOf(['off', '5m', '1h'])] });
  return `INSERT OR REPLACE INTO client_settings (scope, scope_id, settings_json, updated_at) VALUES ('user', '2', '${JSON.stringify(settings)}', 'x')`;
};

const BAD = ['', '{', 'null', '[]', '{}', '{"model":null}', '{"model":7}', '{"model":""}', '{"model":"gone","messages":[]}', '"text"'];

export const generation = (name: string): Suite => {
  const { cases, request, unroll, carry } = PROTOCOLS[name]!;
  const targets = PORTED.map(protocol => ({ id: `to-${protocol}`, kind: 'generation', endpoints: { [protocol]: {} } }));
  const models = [
    ...targets,
    { id: 'to-all', kind: 'generation', endpoints: Object.fromEntries(PORTED.map(protocol => [protocol, {}])) },
    { id: 'to-image', kind: 'generation', endpoints: { [name]: {} }, generation: { modalities: { input: ['text'], output: ['image'] } } },
    { id: 'to-none', kind: 'generation', endpoints: { openaiCompletions: {} } },
  ];
  const conversations: { next: Any; credentials: [string, string][]; turns: number }[] = [];
  let isFirst = true;
  let asked: { payload: Any; turns: number } | undefined;
  return {
    models,
    vary: () => ({
      options: options(),
      ...some({ limits: [50, () => ({ max_output_tokens: oneOf([1000, 64_000]) })] }),
      opaqueBlobCompatibilityScope: oneOf([{ bindToUpstream: true }, { bindToUpstream: true }, { bindToUpstream: false }, { bindToUpstream: false, key: 'shared' }]),
    }),
    rules: () => some({
      reasoning: [50, () => some({ effort: [70, () => oneOf(['low', 'high', 'none', 'max'])], budget_tokens: [30, () => 2048], adaptive: [30, () => chance(50)], summary: [30, () => oneOf(['auto', 'none'])] })],
      verbosity: [30, () => 'low'], serviceTier: [30, () => oneOf(['priority', 'default', 'fast'])],
    }),
    before: () => {
      const first = isFirst;
      isFirst = false;
      return [
        ...first || chance(5) ? [`UPDATE search_config SET ${first || chance(80) ? SEARCH_CONFIGS[0] : oneOf(SEARCH_CONFIGS)}`] : [],
        ...name !== 'openaiChatCompletions' && chance(20) ? [settings()] : [],
      ];
    },
    request: () => {
      asked = undefined;
      if (name === 'anthropicMessages' && chance(5)) return { ...request({ ...probe(), model: oneOf(targets).id }), headers: [['user-agent', 'claude-cli/2.1.0 (external, cli)']] };
      if (chance(3)) return { ...request({}), body: oneOf(BAD) };
      const at = pick(conversations.length + 1);
      const [open] = chance(70) ? conversations.splice(at, 1) : [];
      const payload = open?.next ?? cases.payload();
      payload.model = chance(95) ? oneOf([...targets.map(({ id }) => id), 'to-all', 'to-all', 'alias', 'alias']) : oneOf(['to-image', 'to-none', 'gone']);
      if (chance(35)) payload.stream = oneOf([false, false, null]);
      const made = request(payload);
      if (!made.path.endsWith('/count_tokens')) asked = { payload, turns: open?.turns ?? 0 };
      return { ...made, ...(open !== undefined && chance(95) ? { credentials: open.credentials } : {}) };
    },
    received: ({ status, text, credentials }: Received) => {
      if (asked === undefined || status !== 200 || asked.turns > 2) return;
      const seen = text.startsWith('{') ? unroll(JSON.parse(text)) : events(text);
      const next = cases.next(asked.payload, seen.map(event => ({ event })));
      if (next === undefined) return;
      carry(next, seen);
      if (conversations.length > 5) conversations.shift();
      conversations.push({ next, credentials, turns: asked.turns + 1 });
    },
    answer: (sent, body): Answer => {
      if (sent.url.startsWith('https://api.tavily.com/')) return searchAnswer();
      const target = Object.values(PROTOCOLS).find(({ serves }) => serves(sent.url));
      if (target === undefined) throw new Error(`no protocol serves ${sent.url}`);
      if (chance(14)) return refusal(chance(50) ? OPENAI_ERRORS : target.cases.errors);
      if (chance(2)) return answerJson(oneOf(['', 'null', '[1]', '{"broken":', '{}']));
      const count = target.counts?.(sent.url);
      if (count !== undefined) return answerJson(count());
      const isSearching = sent.body.includes('returns up-to-date information from web sources');
      const queries = isSearching ? many(60, () => oneOf(QUERIES)) : [];
      ARGUMENTS.push(...queries);
      const tools = target.cases.tools(body);
      const searches = isSearching && chance(75) ? tools.filter(tool => tool.name === 'web_search') : tools;
      const frames = target.cases.stream(body, searches, name);
      ARGUMENTS.length -= queries.length;
      const events: Any[] = frames.filter(frame => frame.type === 'event').map(frame => frame.event);
      target.season(events);
      if (chance(3)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n']));
      return answerEvents(sse(events, target.done && frames.at(-1)?.type === 'done'));
    },
  };
};
