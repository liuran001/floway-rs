// The four protocols that generate text, each to upstreams of every one. The
// payloads and streams are those of the translation vectors.

import { anthropic } from '../translate/anthropic.mts';
import { chat } from '../translate/chat.mts';
import { gemini } from '../translate/gemini.mts';
import type { ProtocolCases } from '../translate/random.mts';
import { responses } from '../translate/responses.mts';
import { answerEvents, answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, prose, refusal, some, sse, type Answer, type Received, type Suite } from './harness.mts';

type Any = any;

interface Protocol {
  cases: ProtocolCases;
  /** Whether a request goes to an upstream of the protocol. */
  serves: (url: string) => boolean;
  /** Ends its streams with `[DONE]`. */
  done: boolean;
  /** Adds what only passes between the gateway and an upstream, or a client. */
  season: (events: Any[]) => void;
  request: (payload: Any) => { path: string; body: unknown };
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

const PROTOCOLS: Record<string, Protocol> = {
  openaiChatCompletions: {
    cases: chat,
    serves: url => url.endsWith('/chat/completions'),
    done: true,
    season: events => {
      for (const { usage } of events) if (usage?.prompt_tokens_details?.cached_tokens === null) usage.prompt_tokens_details.cached_tokens = 0;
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
};
/** Those that Rust serves so far. */
const PORTED = Object.keys(PROTOCOLS);
void [anthropic, gemini, responses];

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
} satisfies Record<string, [number, () => unknown]>;

const options = () => {
  const chosen: Any = some(OPTIONS);
  // TypeScript fails on custom tools for Mistral.
  if (chosen.vendorDialect === 'mistral') chosen.openaiChatCompletionsCustomTools = 'shim';
  return chosen;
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
    request: () => {
      asked = undefined;
      if (chance(3)) return { ...request({}), body: oneOf(BAD) };
      const at = pick(conversations.length + 1);
      const [open] = chance(70) ? conversations.splice(at, 1) : [];
      const payload = open?.next ?? cases.payload();
      payload.model = chance(95) ? oneOf([...targets.map(({ id }) => id), 'to-all', 'to-all', 'alias', 'alias']) : oneOf(['to-image', 'to-none', 'gone']);
      if (chance(35)) payload.stream = oneOf([false, false, null]);
      asked = { payload, turns: open?.turns ?? 0 };
      return { ...request(payload), ...(open !== undefined && chance(95) ? { credentials: open.credentials } : {}) };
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
      const target = Object.values(PROTOCOLS).find(({ serves }) => serves(sent.url));
      if (target === undefined) throw new Error(`no protocol serves ${sent.url}`);
      if (chance(14)) return refusal(chance(50) ? OPENAI_ERRORS : target.cases.errors);
      if (chance(2)) return answerJson(oneOf(['', 'null', '[1]', '{"broken":', '{}']));
      const frames = target.cases.stream(body, target.cases.tools(body), name);
      const events: Any[] = frames.filter(frame => frame.type === 'event').map(frame => frame.event);
      target.season(events);
      if (chance(3)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n']));
      return answerEvents(sse(events, target.done && frames.at(-1)?.type === 'done'));
    },
  };
};
void many;
