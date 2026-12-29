// The four protocols that generate text, each to upstreams of every one. The
// payloads and streams are those of the translation vectors.

import { dataUrl, encoded, images, output } from './images.mts';
import { anthropic } from '../translate/anthropic.mts';
import { chat } from '../translate/chat.mts';
import { ARGUMENTS as OBJECT_ARGUMENTS, gemini } from '../translate/gemini.mts';
import { ARGUMENTS, PIXEL, type ProtocolCases, type Tool, realize } from '../translate/random.mts';
import { responses } from '../translate/responses.mts';
import { commands } from './search.mts';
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
  carry: (next: Any, events: Any[], asked: Any) => void;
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
    name: [92, () => chance(96) ? 'web_search' : 'other'], max_uses: [30, () => chance(90) ? pick(3) : oneOf([-1, 1.5, null])], allowed_domains: [20, () => oneOf([['a.example', ' a.example ', 'B.example'], [], [' ']])],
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
  geminiGenerateContent: {
    cases: gemini,
    serves: url => /:(streamGenerateContent\?alt=sse|countTokens)$/.test(url),
    counts: url => url.endsWith(':countTokens') ? () => oneOf<unknown>([{ totalTokens: 12 }, { totalTokens: 0, cachedContentTokenCount: 1 }, {}, { totalTokens: '5' }]) : undefined,
    done: false,
    season: events => {
      const broken = events.findIndex(event => event.error !== undefined);
      if (broken >= 0) events.splice(broken + 1);
      // Floway's metering in TS fails on this.
      for (const { usageMetadata } of events) if (usageMetadata?.cachedContentTokenCount === null) delete usageMetadata.cachedContentTokenCount;
      const parts = events.flatMap(event => event.candidates ?? []).flatMap(candidate => candidate.content?.parts ?? []);
      for (const part of parts) if (chance(12)) part.thoughtSignature = oneOf(OPAQUE);
      if (chance(4)) events.splice(pick(events.length), 0, { candidates: [{ index: 0, finishReason: oneOf(['', 'FINISH_REASON_UNSPECIFIED']) }] });
    },
    request: ({ model = 'to-all', stream, ...payload }) => {
      if (chance(1)) return { path: `/v1beta/models/${oneOf(['x', ':generateContent', 'x:', 'x:odd', 'models/:generateContent', '%zz:generateContent'])}`, body: payload };
      hostTools(payload);
      const named = oneOf([model, model, model, `models/${model}`, `models%2F${model}`, encodeURIComponent(model)]);
      const at = `${oneOf(['/v1beta', '/v1beta', '/v1'])}/models/${named}`;
      if (chance(12)) {
        const body = oneOf<unknown>([payload, { generateContentRequest: { model: `models/${model}`, ...payload } }, { contents: payload.contents }, { ...payload, contents: undefined }]);
        return { path: `${at}${oneOf([':', '%3A', ':'])}countTokens`, body };
      }
      return { path: `${at}:${stream === undefined ? `streamGenerateContent${oneOf(['?alt=sse', ''])}` : 'generateContent'}`, body: chance(5) ? { model: 'other', ...payload } : payload };
    },
    unroll: body => [body],
    carry: () => {},
  },
};

const TIMES = ['2025-01-01T00:00:00Z', '2025-06-01T12:00:00.5+08:00', '2026-01-01', '2024-02-31T00:00:00z'];
const DOMAINS = ['a.example', ' HTTPS://B.example/x ', 'a.example', '*.c.example', '', 'not a domain', 'http://'];
const googleSearch = () => some({
  excludeDomains: [30, () => many(pick(4), () => oneOf(DOMAINS))], timeRangeFilter: [30, () => some({ startTime: [70, () => oneOf(TIMES)], endTime: [70, () => oneOf(TIMES)] })],
  searchTypes: [40, () => some({ webSearch: [60, () => ({})], imageSearch: [60, () => ({})] })],
  ...chance(4) ? { [oneOf(['excludeDomains', 'timeRangeFilter', 'searchTypes'])]: [100, () => oneOf<unknown>([5, [7], null, { startTime: 'soon' }, { startTime: ' ' }, { endTime: 5 }])] } : {},
});
/** Has the request use Google's own tools. */
const hostTools = (payload: Any) => {
  if (!Array.isArray(payload.contents) || chance(55)) return;
  const groups = [
    ...chance(65) ? [chance(90) ? { googleSearch: chance(98) ? googleSearch() : 5 } : { googleSearchRetrieval: chance(90) ? {} : 'x' }] : [],
    ...chance(50) ? [{ urlContext: chance(98) ? {} : null }] : [],
  ];
  const tools = (payload.tools ?? []).filter((group: Any) => group.googleSearch === undefined && group.googleSearchRetrieval === undefined && group.urlContext === undefined);
  if (chance(8)) tools.push({ functionDeclarations: [{ name: oneOf(['google_search', 'google_browse']) }] });
  if (chance(25) && groups.length > 0) payload.tools = [...tools, Object.assign({}, ...groups)];
  else payload.tools = chance(50) ? [...tools, ...groups] : [...groups, ...tools];
  if (chance(70)) payload.toolConfig = { ...payload.toolConfig, ...some({
    includeServerSideToolInvocations: [80, () => chance(95)],
    retrievalConfig: [40, () => some({ languageCode: [70, () => oneOf(['de', 'zh-CN', ' ', 'en_US'])], latLng: [50, () => some({ latitude: [90, () => 48.5], longitude: [90, () => 2] })] })],
  }) };
  // What other servers did, or what was lost.
  if (chance(12)) {
    const toolType = oneOf(['GOOGLE_SEARCH_WEB', 'GOOGLE_SEARCH_IMAGE', 'URL_CONTEXT', 'GOOGLE_MAPS']);
    const id = chance(80) ? { id: `srv_${pick(3)}` } : {};
    const call = { toolCall: { toolType, ...id, ...some({ args: [80, () => ({ queries: ['old'] })] }) } };
    const response = { toolResponse: { toolType, ...id, ...some({ response: [70, () => ({ was: 'found' })] }) }, ...some({ thoughtSignature: [30, () => 'opaque'] }) };
    payload.contents.splice(pick(payload.contents.length), 0, { role: 'model', parts: oneOf<unknown[]>([[call, response, { text: 'so' }], [call], [response], [call, { text: 'so' }, response]]) });
  }
};

let compactions = 0;
const compaction = () => ({ type: 'compaction', id: `cmp_up_${++compactions}`, encrypted_content: oneOf(['sealed', 'c2VhbGVk', 'sealed again']) });
const counted = () => ({ input_tokens: 40, output_tokens: 7, total_tokens: 47, ...some({ input_tokens_details: [50, () => ({ cached_tokens: 8 })], output_tokens_details: [50, () => ({ reasoning_tokens: 3 })] }) });
/** What `/responses/compact` answers. */
const compacted = () => ({
  id: 'resp_compacted', object: 'response.compaction', created_at: 1_699_999_999, output: [...many(pick(3), index => ({ type: 'message', id: `msg_kept_${index}`, role: oneOf(['user', 'assistant']), status: 'completed', content: [{ type: 'input_text', text: prose() }] })), ...chance(95) ? [compaction()] : []],
  ...some({ usage: [90, () => chance(90) ? counted() : null], service_tier: [20, () => 'priority'] }),
});
const RAW_RESPONSES = responses.payload;
/** With tools that let agents work together, as Codex calls them. */
const collaborating = (payload: Any): Any => {
  const text = JSON.stringify(payload).replaceAll('"mcp__files"', '"collaboration"').replaceAll('mcp__files__f', oneOf(['collaboration__f', 'collaboration.f'])).replaceAll('mcp__files.', 'collaboration.')
    .replaceAll('"name":"read"', '"name":"spawn_agent"').replaceAll('.read"', '.spawn_agent"').replaceAll('"name":"write"', `"name":"${oneOf(['send_message', 'wait'])}"`);
  const made = JSON.parse(text);
  const lists = [made.tools, ...made.input.map((item: Any) => item.tools)].filter(Array.isArray);
  for (const tool of lists.flat().flatMap((tool: Any) => tool.tools ?? [])) {
    if (tool.type === 'function' && chance(70)) tool.parameters = { type: 'object', properties: { message: chance(90) ? { type: 'string', encrypted: true } : 'odd', to: { type: 'string' } } };
  }
  if (chance(16)) made.tools = [...made.tools ?? [], { type: 'function', name: oneOf(['collaboration-optimize', 'collaboration-optimize__x', 'collaboration__spawn_agent', 'collaboration.wait']) }];
  for (const item of made.input) if (item.type === 'function_call' && chance(20)) item.encrypted_function_args = chance(80) ? [] : oneOf<unknown>([['message'], null]);
  return made;
};
const SEARCH_TYPES = ['web_search', 'web_search', 'web_search_2025_08_26', 'web_search_preview', 'web_search_preview_2025_03_11'];
const responsesSearchTool = () => ({
  type: oneOf(SEARCH_TYPES), ...some({
    // TypeScript fails on a size of null.
    search_context_size: [40, () => chance(97) ? oneOf(['low', 'medium', 'high']) : oneOf<unknown>(['huge', 5])],
    filters: [35, () => chance(95) ? some({ allowed_domains: [60, () => oneOf<unknown>([['a.example'], ['a.example', 'b.example'], [], null])], blocked_domains: [30, () => ['b.example']] }) : oneOf<unknown>([null, 'x', [], { allowed_domains: 'a.example' }, { blocked_domains: many(101, () => 'a.example') }, { allowed_domains: ['https://a.example'] }, { allowed_domains: ['a.example', 5] }, { blocked_domains: [null] }, { blocked_domains: ['a.example/x'] }, { allowed_domains: [' '] }])],
    user_location: [35, () => chance(90) ? { type: 'approximate', ...some({ city: [60, () => 'Paris'], region: [40, () => oneOf(['Paris', 'IDF', null])], country: [60, () => 'FR'], timezone: [40, () => 'Europe/Paris'] }) } : null],
    external_web_access: [15, () => chance(50)], search_content_types: [10, () => ['text', 'image']], return_token_budget: [10, () => 'high'],
  }),
});
/** What a client says that a search was, without what Floway sealed. */
const oldSearch = () => ({
  type: 'web_search_call', id: `ws_old_${pick(3)}`, status: 'completed', ...some({
    action: [90, () => oneOf<unknown>([{ type: 'search', query: 'old' }, { type: 'search', query: 'a | b', queries: ['a', 'b'] }, { type: 'open_page', url: 'https://a.example/p' }, { type: 'open_page' }, { type: 'find_in_page', url: 'https://a.example/p', pattern: 'fox' }])],
  }),
});
/** Has the request use OpenAI's own search. */
const searching = (payload: Any) => {
  if (chance(45)) return;
  payload.tools = [...payload.tools ?? []];
  const place = () => pick(payload.tools.length + 1);
  if (chance(85)) payload.tools.splice(place(), 0, responsesSearchTool());
  if (chance(8)) payload.tools.splice(place(), 0, responsesSearchTool());
  if (chance(8)) payload.tools.splice(place(), 0, { type: 'function', name: oneOf(['web_search', 'web_search_2']), parameters: {} });
  if (chance(8)) payload.input.splice(pick(payload.input.length + 1), 0, { type: 'additional_tools', role: 'developer', tools: [responsesSearchTool(), { type: 'function', name: 'later', parameters: {} }] });
  if (chance(12)) payload.input.splice(pick(payload.input.length + 1), 0, oldSearch());
  const selector = () => oneOf<unknown>([{ type: oneOf(SEARCH_TYPES) }, { type: oneOf(SEARCH_TYPES) }, { type: 'function', name: 'web_search' }, { type: 'function', name: 'later' }]);
  if (chance(30)) payload.tool_choice = oneOf<() => unknown>([selector, () => ({ type: 'allowed_tools', mode: oneOf(['auto', 'required']), tools: many(1 + pick(3), selector) }), () => 'required'])();
  if (chance(25)) payload.include = ['web_search_call.results', 'web_search_call.action.sources', 'reasoning.encrypted_content'].filter(() => chance(60));
  if (chance(25)) payload.max_tool_calls = pick(4);
};
const imageTool = () => ({
  type: 'image_generation', ...some({
    model: [75, () => oneOf(['gpt-image-2', 'painter', 'painter', 'painter', 'painter-new', ...chance(10) ? ['gone', '', 5, null] : []])], size: [40, () => oneOf(['1024x1024', '1024x1536', 'auto', ...chance(4) ? ['1x1'] : []])],
    quality: [30, () => oneOf(['low', 'high', 'auto', null, ...chance(4) ? ['best'] : []])], background: [20, () => oneOf(['transparent', 'opaque', ...chance(4) ? ['red', ['auto']] : []])],
    output_format: [40, () => oneOf(['png', 'jpeg', ...chance(6) ? ['webp'] : []])], moderation: [15, () => oneOf(['auto', 'low', ...chance(4) ? ['none'] : []])],
    output_compression: [15, () => oneOf<unknown>([0, 80, 100, null, ...chance(8) ? [-1, 101, 0.5, '80'] : []])], partial_images: [60, () => oneOf<unknown>([1, 1, 2, 3, 0, null, ...chance(6) ? [-1, 4, 1.5, '2'] : []])],
    input_fidelity: [20, () => oneOf(['high', 'low', ...chance(4) ? ['some'] : []])], action: [35, () => oneOf(['auto', 'generate', 'edit', 'edit', ...chance(4) ? ['draw'] : []])],
    input_image_mask: [15, () => oneOf<() => unknown>([() => ({ image_url: dataUrl() }), () => ({ image_url: encoded() }), () => ({ image_url: imageUrl() }), () => ({ image_url: 'https://img.example/1', ...chance(20) ? { file_id: 'file_1' } : {} }), () => oneOf<unknown>([null, {}, 'x', [], { file_id: 'file_1' }, { image_url: 5 }, { image_url: `data:image/png;base64,${PIXEL}`, file_id: 'file_1' }])])()],
    odd: [2, () => 1],
  }),
});
/** What a client says that an image was. */
const oldImage = () => ({
  type: 'image_generation_call', id: `ig_old_${pick(3)}`, status: 'completed', ...some({
    result: [90, () => chance(90) ? PIXEL : oneOf<unknown>([dataUrl(), encoded(), null, ''])], revised_prompt: [70, () => chance(95) ? prose() : 'long '.repeat(8000)], action: [50, () => oneOf(['generate', 'edit'])], output_format: [40, () => oneOf(['png', 'jpeg', 'webp'])], size: [30, () => '1024x1024'], quality: [20, () => 'high'],
  }),
  ...chance(20) ? { status: 'failed', result: null, ...some({ error: [80, () => some({ message: [70, () => 'no'], type: [60, () => oneOf(['server_error', 'image_generation_error'])], code: [60, () => oneOf(['moderation_blocked', 'server_error', null])] })] }) } : {},
});
/** Has the request use OpenAI's own images. */
const painting = (payload: Any) => {
  if (chance(45)) return;
  payload.tools = [...payload.tools ?? []];
  const place = () => pick(payload.tools.length + 1);
  const isDeclared = chance(90);
  if (isDeclared) payload.tools.splice(place(), 0, imageTool());
  if (chance(5)) payload.tools.splice(place(), 0, imageTool());
  if (chance(6)) payload.tools.splice(place(), 0, { type: 'function', name: 'image_generation', parameters: {} });
  if (chance(6)) payload.input.splice(pick(payload.input.length + 1), 0, { type: 'additional_tools', role: 'developer', tools: [imageTool()] });
  for (const part of payload.input.flatMap((item: Any) => [item.content, item.output]).filter(Array.isArray).flat()) {
    if (part.type !== 'input_image' || chance(4)) continue;
    delete part.file_id;
    part.image_url = chance(70) ? `data:image/png;base64,${PIXEL}` : 'https://img.example/1';
  }
  if (chance(25)) payload.input.splice(pick(payload.input.length + 1), 0, oldImage());
  if (chance(30)) payload.input.push({ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Change this.' }, ...many(1 + pick(2), () => ({ type: 'input_image', image_url: chance(80) ? dataUrl() : imageUrl(), detail: 'auto' }))] });
  if (isDeclared && chance(25)) payload.tool_choice = oneOf<unknown>([{ type: 'image_generation' }, { type: 'image_generation' }, { type: 'function', name: 'image_generation' }, { type: 'allowed_tools', mode: 'required', tools: [{ type: 'image_generation' }] }, 'required']);
};
PROTOCOLS.openaiResponses = {
  cases: {
    ...responses,
    payload: () => {
      let payload = RAW_RESPONSES();
      // How a number is spelled is not kept by what TypeScript stores, and then it fails.
      payload.input = JSON.parse(realize(payload.input));
      if (chance(30)) payload = collaborating(payload);
      if (chance(12)) payload.reasoning = { ...payload.reasoning, effort: 'disabled' };
      if (chance(5)) payload.include = ['reasoning.encrypted_content'];
      searching(payload);
      painting(payload);
      return payload;
    },
    tools: target => (target.tools ?? []).flatMap((tool: Any): Tool[] => {
      if (tool.type !== 'namespace') return responses.tools({ tools: [tool] });
      const spelled = (name: string) => oneOf<Any>([{ name, namespace: tool.name }, { name, namespace: tool.name }, { name: `${tool.name}__${name}` }, { name: `${tool.name}.${name}` }]);
      return tool.tools.map((child: Any) => ({ kind: child.type === 'custom' ? 'custom' : 'function', ...spelled(child.name) }));
    }),
  },
  serves: url => /\/responses(\/compact)?$/.test(url),
  counts: url => url.endsWith('/compact') ? compacted : undefined,
  done: true,
  season: events => {
    // TypeScript fails on a response without output.
    for (const { response } of events) if (response !== undefined) response.output ??= [];
    // Floway's metering in TS fails on this.
    for (const details of events.map(event => event.response?.usage?.input_tokens_details)) if (details?.cached_tokens === null) delete details.cached_tokens;
    const over = events.find(event => /^response\.(completed|incomplete)$/.test(event.type));
    if (over !== undefined && chance(10)) {
      const item = compaction();
      const output_index = 1 + Math.max(-1, ...events.map(event => typeof event.output_index === 'number' ? event.output_index : -1));
      events.splice(events.indexOf(over), 0, { type: 'response.output_item.added', output_index, item: { ...item, ...chance(50) ? { encrypted_content: '' } : {} } }, { type: 'response.output_item.done', output_index, item });
      over.response.output = [...over.response.output, item];
    }
    for (const event of events) if (event.item?.type === 'function_call' && chance(6)) event.item.encrypted_function_args = chance(70) ? [] : ['message'];
  },
  request: payload => {
    const compact = chance(12) ? '/compact' : '';
    if (Array.isArray(payload.input) && chance(6)) payload.input = [...payload.input, { type: 'compaction_trigger' }];
    let body = payload;
    if (chance(4)) body = { ...payload, input: prose() };
    else if (chance(20) && Array.isArray(payload.input)) body = { ...payload, input: payload.input.map(({ type, ...item }: Any) => type === 'message' && chance(80) ? item : { type, ...item }) };
    if (chance(3)) body = { ...body, previous_response_id: oneOf<unknown>(['resp_nobody', null, `resp_${'0'.repeat(32)}`]) };
    return { path: `${oneOf(['/v1/responses', '/responses'])}${compact}`, body };
  },
  unroll: body => [{ type: 'response.completed', response: body }],
  carry: (next, events, asked) => {
    const response = events.find(event => event.type === 'response.completed' || event.type === 'response.incomplete')?.response;
    if (!Array.isArray(asked.input) || !Array.isArray(next.input)) return;
    const added = next.input.slice(asked.input.length);
    if (response.object === 'response.compaction') {
      next.input = added;
      delete next.previous_response_id;
    } else if (chance(55)) {
      next.previous_response_id = response.id;
      const own = new Set(response.output.map((item: Any) => item.id));
      next.input = chance(90) ? added.filter((item: Any) => /_output$/.test(item.type) || item.role === 'user') : added;
      if (chance(15)) next.input.unshift(...[...own].filter(() => chance(50)).map(id => ({ type: 'item_reference', id })));
    } else if (chance(25)) {
      next.input = next.input.map((item: Any) => item.id !== undefined && chance(40) ? { type: 'item_reference', id: item.id } : item);
    }
  },
};
/** Those that Rust serves so far. */
const PORTED = Object.keys(PROTOCOLS);

const events = (text: string): Any[] => text.split('\n\n').flatMap(block => {
  const data = block.split('\n').filter(line => line.startsWith('data:')).map(line => line.slice(5).trim()).join('\n');
  return data === '' || data === '[DONE]' ? [] : [JSON.parse(data)];
});

const OPTIONS = {
  vendorDialect: [30, () => oneOf(['deepseek', 'qwen', 'mistral'])],
  usageCachedTokensAccounting: [30, () => oneOf(['exclusive', 'auto'])],
  stripPromptCacheKey: [30, () => true],
  instructionRole: [30, () => oneOf(['system', 'developer', 'user', 'user'])],
  inlineSystem: [30, () => oneOf(['rewrite-disallowed', 'rewrite-all'])],
  emptyToolsToolChoiceNone: [30, () => true],
  openaiChatCompletionsCustomTools: [40, () => 'shim'],
  anthropicMessagesWebSearch: [40, () => 'shim'],
  anthropicMessagesStripBillingAttribution: [40, () => true],
  // Catalogs always state it; TS decrypts when it is absent.
  openaiResponsesCompaction: [100, () => oneOf(['native', 'native', 'shim', 'native-decrypt'])],
  openaiResponsesCollaboration: [50, () => 'shim'],
  openaiResponsesCustomTools: [40, () => 'shim'],
  openaiResponsesAgentMessages: [40, () => 'shim'],
  openaiResponsesStandaloneToolOutput: [40, () => 'shim'],
  openaiResponsesNullUnresolvedFunctionCallNamespace: [40, () => true],
  openaiResponsesWebSearch: [60, () => 'shim'],
  openaiResponsesStore: [20, () => 'force-false'],
  openaiResponsesPersistentEffort: [50, () => oneOf<unknown>([{ preset: 'off' }, { preset: 'default' }, { preset: 'highest' }, { value: ' low ' }, { value: '' }])],
  geminiGenerateContentWebSearch: [60, () => 'shim'],
  geminiGenerateContentUrlContext: [60, () => 'shim'],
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
// How a number is spelled, which TS forgets, is for the vectors of translate.
OBJECT_ARGUMENTS.forEach((call, index) => { OBJECT_ARGUMENTS[index] = JSON.parse(realize(call)); });
const GOOGLE_QUERIES = [
  { queries: ['weather in Paris', ' wörld '] }, { queries: ['x'] }, { queries: ['x', 'x', '', 5] }, { query: 'one' }, { queries: [] }, { q: 1 }, { queries: ['a', 'b', 'c'] },
  { urls: ['https://a.example/p', 'https://b.example/#x'] }, { urls: ['https://a.example/p'] }, { url: 'HTTPS://b.example/' }, { urls: ['ftp://x', 'nothing'] }, { urls: many(12, index => `https://a.example/${index}`) },
];
const GOOGLE_TOOLS = ['Search the web for relevant information when', 'Searches for images based on a list', 'Extract all content from the given list of URLs'];
const imageUrl = () => oneOf(['https://img.example/1', 'https://img.example/2', 'http://img.example/3#x', 'https://u:p@img.example/', 'ftp://img.example/', 'https://img.example/4']);
const HOSTED_SEARCH = 'Accesses OpenAI web search through text and image search';
/** What models write for it, not always right. */
const searchCall = () => {
  const text = JSON.stringify(commands());
  return chance(85) ? text : oneOf([text.slice(0, -1), text.slice(0, -2), text.replaceAll('"', "'"), `\`\`\`json\n${text}\n\`\`\``, '', 'no idea', '[]', `${text},`]);
};
/** What the web has at `url`. */
export const outside = (url: string, body: Any): Answer => {
  if (url.startsWith('https://img.example/') || url.startsWith('http://img.example/')) {
    const type = (): [string, string][] => chance(80) ? [['content-type', oneOf(['image/png', 'image/jpeg; x=1', 'text/html'])]] : [];
    const bytes = () => oneOf([Buffer.from(PIXEL, 'base64'), Buffer.from('GIF89a\x00\x10\x00\x08rest', 'latin1'), Buffer.from('broken'), Buffer.from('odd'), Buffer.alloc(0)]);
    return oneOf<() => Answer>([
      () => ({ headers: type(), chunks: [bytes().toString('base64')] }), () => ({ headers: type(), chunks: [bytes().toString('base64')] }), () => ({ status: 404, chunks: [] }), () => ({ fails: 'fetch failed' }),
      () => ({ status: oneOf([301, 307]), headers: chance(90) ? [['location', oneOf(['/2', 'https://img.example/4', 'ftp://x'])]] : [], chunks: [] }),
      () => ({ headers: [...type(), ['content-length', '10485761']], chunks: ['eA=='] }),
    ])();
  }
  if (!url.endsWith('/extract') || chance(15)) return searchAnswer(body?.include_images);
  return answerJson({ results: body.urls.filter(() => chance(75)).map((url: string) => ({ url, ...some({ raw_content: [95, () => chance(95) ? prose() : 'long '.repeat(14_000)], title: [60, () => prose()] }) })), failed_results: body.urls.filter(() => chance(20)).map((url: string) => ({ url, ...some({ error: [70, () => 'gone'] }) })) });
};
const searchAnswer = (images?: boolean): Answer => {
  if (chance(15)) return refusal([{ detail: { error: 'no key' } }, { error: 'x' }]);
  return answerJson({ results: many(pick(4), () => ({ title: prose(), url: `https://${oneOf(['a', 'b'])}.example/`, ...some({ content: [90, () => prose()], published_date: [40, () => '2026-01-01'], ...images ? { images: [50, () => many(pick(4), () => chance(50) ? imageUrl() : { url: imageUrl(), ...some({ description: [60, () => prose()] }) })] } : {} }) })), ...images ? { images: many(pick(6), imageUrl) } : {} });
};
export const SEARCH_CONFIGS = ["backend = 'tavily', tavily_api_key = 'key-search'", "backend = 'tavily', tavily_api_key = ''", "backend = 'disabled'"];
const settings = (scope: string) => {
  const settings = some({ streamItemSerialization: [40, () => 'always'], anthropicMessagesCacheTtl: [60, () => oneOf(['off', '5m', '1h'])], openaiResponsesRetentionSeconds: [85, () => 2_592_000], openaiResponsesPingKeepAlive: [30, () => true] });
  return `INSERT OR REPLACE INTO client_settings (scope, scope_id, settings_json, updated_at) VALUES (${scope}, '${JSON.stringify(settings)}', 'x')`;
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
    ...name !== 'openaiResponses' ? [] : [
      { id: 'gpt-image-2', kind: 'generation', endpoints: { openaiImagesGenerations: {}, openaiImagesEdits: {} } }, { id: 'painter-new', kind: 'generation', endpoints: { openaiImagesGenerations: {} } },
      { id: 'painter', kind: 'generation', endpoints: { geminiGenerateContent: {} }, ...output('image') },
    ],
  ];
  const conversations: { next: Any; credentials: [string, string][]; turns: number }[] = [];
  let isFirst = true;
  let asked: { payload: Any; turns: number } | undefined;
  /** Searches at the same time may come in any order. */
  const found = new Map<string, Answer>();
  return {
    models,
    vary: () => ({
      options: { ...options(), ...name === 'openaiResponses' && chance(60) ? { openaiResponsesImageGeneration: 'shim' } : {} },
      ...name !== 'openaiResponses' ? {} : some({
        generation: [50, () => ({ reasoning: { effort: { supported: oneOf([['low', 'high'], ['none', 'medium', 'max', 'ultra'], ['low', 'persistent'], []]), default: oneOf(['medium', 'ultra']) } } })],
      }),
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
        ...name === 'openaiResponses' && chance(12) ? [`UPDATE search_config SET ${chance(40) ? 'passthrough_openai_search = 0' : `passthrough_openai_search = 1, alpha_search_upstream_id = '${oneOf(['u1', 'u2', 'gone'])}', alpha_search_model = '${oneOf(['to-openaiResponses', 'to-openaiResponses', 'to-openaiResponses', 'to-anthropicMessages', 'gone'])}'`}`] : [],
        ...name !== 'openaiChatCompletions' && (chance(name === 'openaiResponses' ? 6 : 20) || first && name === 'openaiResponses') ? [settings(name === 'openaiResponses' ? "'global', 'global'" : "'user', '2'")] : [],
      ];
    },
    request: () => {
      asked = undefined;
      found.clear();
      if (name === 'anthropicMessages' && chance(5)) return { ...request({ ...probe(), model: oneOf(targets).id }), headers: [['user-agent', 'claude-cli/2.1.0 (external, cli)']] };
      if (chance(3)) return { ...request({}), body: oneOf(BAD) };
      const at = pick(conversations.length + 1);
      const [open] = chance(70) ? conversations.splice(at, 1) : [];
      const payload = open?.next ?? cases.payload();
      payload.model = chance(95) ? oneOf([...targets.map(({ id }) => id), 'to-all', 'to-all', 'alias', 'alias']) : oneOf(['to-image', 'to-none', 'gone']);
      if (chance(35)) payload.stream = oneOf([false, false, null]);
      const made = request(payload);
      if (!/count_?tokens$/i.test(made.path)) asked = { payload: name === 'openaiResponses' ? made.body : payload, turns: open?.turns ?? 0 };
      if (typeof (made.body as Any).input === 'string') asked = undefined;
      return { ...made, ...(open !== undefined && chance(95) ? { credentials: open.credentials } : {}) };
    },
    received: ({ status, text, credentials }: Received) => {
      if (asked === undefined || status !== 200 || asked.turns > 2) return;
      const seen = text.startsWith('{') ? unroll(JSON.parse(text)) : events(text);
      const next = cases.next(asked.payload, seen.map(event => ({ event })));
      if (next === undefined) return;
      carry(next, seen, asked.payload);
      if (conversations.length > 5) conversations.shift();
      conversations.push({ next, credentials, turns: asked.turns + 1 });
    },
    answer: (sent, body): Answer => {
      if (/^https?:\/\/(api\.tavily\.com|img\.example)\//.test(sent.url)) {
        const key = `${sent.url} ${sent.body}`;
        if (!found.has(key)) found.set(key, outside(sent.url, body));
        return found.get(key)!;
      }
      if (sent.url.endsWith('/alpha/search')) {
        if (!found.has(sent.body)) found.set(sent.body, chance(20) ? refusal([...OPENAI_ERRORS, { error: { message: 'not here', name: 'UnsupportedLocalWebSearchFeatureError' } }]) : answerJson(chance(12) ? oneOf(['', '7', '{"output":5}', 'text']) : { encrypted_output: null, output: chance(90) ? prose() : '' }));
        return found.get(sent.body)!;
      }
      if (/\/images\/(generations|edits)$/.test(sent.url) || (body?.generationConfig?.responseModalities ?? []).includes('IMAGE') && !sent.body.includes('Generate an image from')) {
        const answer = images.answer(sent, body);
        if (answer.status !== 429) return answer;
        // Floway waits before it tries again.
        const wait = oneOf<[string, string]>([['retry-after-ms', '3'], ['retry-after-ms', '7.5'], ['x-ms-retry-after-ms', '4'], ['retry-after', '0.01']]);
        return { ...answer, headers: [...(answer.headers ?? []).filter(([name]) => name !== 'retry-after'), wait] };
      }
      const target = Object.values(PROTOCOLS).find(({ serves }) => serves(sent.url));
      if (target === undefined) throw new Error(`no protocol serves ${sent.url}`);
      if (chance(14)) return refusal(chance(50) ? OPENAI_ERRORS : target.cases.errors);
      if (chance(2)) return answerJson(oneOf(['', 'null', '[1]', '{"broken":', '{}']));
      const count = target.counts?.(sent.url);
      if (count !== undefined) return answerJson(count());
      const isSearching = sent.body.includes('returns up-to-date information from web sources');
      const queries = isSearching ? many(60, () => oneOf(QUERIES)) : [];
      const asks = [
        ...sent.body.includes(HOSTED_SEARCH) ? many(40, searchCall) : [],
        ...sent.body.includes('Generate an image from a text description') ? many(70, () => oneOf(['{"prompt":"a cat"}', '{"prompt":"a cat"}', '{"prompt":"a cat\\n in a hat"}', '{"prompt":""}', '{}', '{"prompt":5}', '{"prompt":"a dog"', ''])) : [],
      ];
      ARGUMENTS.push(...queries, ...asks);
      const calls = GOOGLE_TOOLS.some(tool => sent.body.includes(tool)) ? many(40, () => oneOf(GOOGLE_QUERIES)) : [];
      ARGUMENTS.push(...calls.map(call => JSON.stringify(call)));
      OBJECT_ARGUMENTS.push(...calls);
      const tools = target.cases.tools(body);
      const isOwn = ({ name }: Any) => /^(web_search|image_generation)(_\d)?$/.test(name) || /^google_(search|image_search|browse)/.test(name);
      const searches = (isSearching || calls.length + asks.length > 0) && chance(85) ? tools.filter(isOwn) : tools;
      const frames = target.cases.stream(body, searches, name);
      ARGUMENTS.length -= queries.length + asks.length + calls.length;
      OBJECT_ARGUMENTS.length -= calls.length;
      const events: Any[] = frames.filter(frame => frame.type === 'event').map(frame => frame.event);
      target.season(events);
      if (chance(3)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n']));
      return answerEvents(sse(events, target.done && frames.at(-1)?.type === 'done'));
    },
  };
};

const NO_TURNS = [...BAD, 'x', '7', '{"type":"response.create"}', '{"type":"response.create","model":5,"input":[],"event_id":"e"}', '{"type":"response.cancel"}', '{"type":"response.create","model":"to-all","event_id":7}', '{"type":"response.create","model":"to-all","input":5}'];
const NO_INTERRUPTS = [
  { type: 'response.interrupt' }, { type: 'response.interrupt', response_id: 'resp_gone', mode: 'discard_partial_items', event_id: 'i' },
  { type: 'response.interrupt', response_id: 'resp_gone', event_id: 'i' }, { type: 'response.interrupt', response_id: '', mode: 'discard_partial_items' }, { type: 'response.interrupt', response_id: 5, mode: 'discard_partial_items', event_id: 5 },
];
/** Responses over the client's own WebSocket. */
export const connected = (): Suite => {
  const suite = generation('openaiResponses');
  return {
    ...suite, isSocket: true,
    before: () => [...suite.before!(), ...chance(6) ? [`UPDATE api_keys SET enabled = ${pick(3) > 0 ? 1 : 0} WHERE id = 'k-user'`] : []],
    request: () => {
      const { path, body, headers, credentials } = suite.request();
      const made = { path: path.replace('/compact', ''), ...(headers === undefined ? {} : { headers }), ...(credentials === undefined ? {} : { credentials }) };
      if (typeof body === 'string' || chance(3)) return { ...made, body: oneOf(NO_TURNS) };
      if (chance(4)) return { ...made, body: oneOf(NO_INTERRUPTS) };
      // TypeScript forgets how the numbers of a message were spelled.
      return { ...made, body: { type: 'response.create', ...some({ event_id: [30, () => 'event-1'], generate: [15, () => oneOf<unknown>([false, false, false, true, null])] }), ...JSON.parse(realize(body)) } };
    },
  };
};
