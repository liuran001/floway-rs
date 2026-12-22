// Requests and responses of OpenAI Chat Completions.

import { ARGUMENTS, BROKEN_ARGUMENTS, PIXEL, type ProtocolCases, SCHEMAS, type Tool, chance, many, oneOf, pick, pieces, prose, raw, some, word } from './random.mts';

const textPart = () => ({ type: 'text', text: prose() });
const userPart = () => oneOf<() => unknown>([
  textPart, textPart,
  () => ({ type: 'image_url', image_url: { url: oneOf(['https://example.com/a.png', `data:image/png;base64,${PIXEL}`]), ...some({ detail: [40, () => oneOf(['low', 'auto', null])] }) } }),
  () => ({ type: 'file', file: { ...oneOf<any>([{ file_id: 'file_1' }, { file_data: `data:application/pdf;base64,JVBERi0x` }, { file_data: 'JVBERi0x' }, ...chance(10) ? [{}] : []]), ...some({ filename: [50, () => oneOf(['a.pdf', null])] }) } }),
  ...chance(15) ? [() => ({ type: 'input_audio', input_audio: { data: 'UklGRg==', format: oneOf(['wav', 'mp3', 'flac']) } })] : [],
  ...chance(4) ? [() => ({ type: 'odd' })] : [],
])();
const user = () => ({ role: 'user', content: oneOf<() => unknown>([prose, prose, () => many(1 + pick(3), userPart), ...chance(20) ? [() => null, () => []] : []])() });
const system = () => ({ role: oneOf(['system', 'developer']), content: oneOf<() => unknown>([prose, prose, () => many(pick(3), textPart), ...chance(8) ? [() => [{ type: 'image_url' }]] : []])() });
const toolContent = () => oneOf<() => unknown>([prose, prose, () => many(pick(3), textPart)])();

/** What answers the calls of an assistant's message. */
const results = (message: any) => [
  ...message.function_call ? [{ role: 'function', name: message.function_call.name, content: chance(10) ? null : toolContent() }] : [],
  ...(message.tool_calls ?? []).map((call: any) => ({ role: 'tool', tool_call_id: call.id, content: toolContent() })),
];

let calls = 0;
const call = (names: readonly string[]) => chance(20)
  ? { id: `call_${++calls}`, type: 'custom', custom: { name: oneOf(['patch', ...names]), input: prose() } }
  : { id: chance(4) ? 'legacy__f__0' : `call_${++calls}`, type: 'function', function: { name: oneOf(names), arguments: oneOf([...ARGUMENTS, ...chance(20) ? BROKEN_ARGUMENTS : []]) } };
const assistant = (names: readonly string[]) => ({
  role: 'assistant',
  ...some({
    content: [90, () => oneOf<() => unknown>([prose, prose, () => null, () => many(pick(3), () => chance(80) ? textPart() : { type: 'refusal', refusal: prose() })])()],
    refusal: [15, () => oneOf([prose(), null])],
    reasoning_text: [15, prose], reasoning: [8, prose],
    reasoning_details: [10, () => [{ type: 'reasoning.encrypted', data: 'opaque' }, { type: 'reasoning.summary', summary: prose() }]],
    function_call: [12, () => oneOf<unknown>([{ name: oneOf(names), arguments: oneOf(ARGUMENTS) }, null])],
    tool_calls: [45, () => many(pick(4), () => call(names))],
  }),
});

const payload = () => {
  const names = ['get_weather', 'f', 'list-files'];
  const fn = (index: number) => ({ name: names[index], ...some({ description: [60, prose], strict: [30, () => oneOf([true, false, null])], parameters: [90, () => oneOf(SCHEMAS)] }) });
  const tools: any[] = many(pick(4), index => ({ type: 'function', function: fn(index) }));
  if (chance(25)) tools.push({ type: 'custom', custom: { name: oneOf(['patch', 'f']), ...some({ description: [50, prose], format: [60, () => oneOf<unknown>([{ type: 'text' }, { type: 'grammar', grammar: { definition: 'start: "a"', syntax: oneOf(['lark', 'regex', 'odd']) } }, ...chance(10) ? [{ type: 'odd' }] : []])] }) } });
  const messages: any[] = chance(50) ? many(1 + pick(2), system) : [];
  for (let turn = 1 + pick(4); turn > 0; turn--) {
    const previous = messages.at(-1);
    if (previous?.role === 'assistant' && chance(95)) messages.push(...results(previous));
    if (chance(8)) messages.push(system());
    messages.push(user());
    if (chance(20)) messages.push(user());
    if (turn > 1 || chance(20)) {
      const message = assistant(names);
      messages.push(message);
      if (chance(10)) messages.push(...chance(95) ? results(message) : [], assistant(names));
    }
  }
  if (chance(2)) messages.push(oneOf<any>([{ role: 'tool', content: 'x' }, { role: 'odd', content: 'x' }, { role: 'function', name: 'nobody', content: 'x' }]));
  const named = () => oneOf<any>([{ type: 'function', function: { name: 'f' } }, { type: 'custom', custom: { name: 'patch' } }]);
  return {
    model: 'gpt', messages,
    ...some({
      stream: [98, () => true], stream_options: [60, () => ({ include_usage: chance(80), ...some({ continuous_usage_stats: [50, () => chance(80)] }) })],
      temperature: [30, () => oneOf<unknown>([0, 0.7, null, raw('0.70')])], top_p: [20, () => 0.9], stop: [20, () => oneOf<unknown>(['END', [], ['a', 'b'], null])], seed: [15, () => oneOf([7, null])],
      max_tokens: [30, () => oneOf<unknown>([1024, raw('100.0'), null])], max_completion_tokens: [40, () => oneOf([2048, null])],
      response_format: [25, () => oneOf<unknown>([{ type: 'text' }, { type: 'json_object' }, { type: 'json_schema', json_schema: some({ name: [80, () => 'answer'], description: [30, () => 'd'], schema: [90, () => oneOf(SCHEMAS)], strict: [50, () => oneOf([true, false, null])] }) }])],
      metadata: [20, () => oneOf<unknown>([{ a: 'b' }, null])], store: [15, () => oneOf([true, false, null])], service_tier: [25, () => oneOf(['auto', 'default', 'flex', 'priority', 'fast', null])],
      parallel_tool_calls: [25, () => oneOf([true, false, null])], reasoning_effort: [30, () => oneOf(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', null])], verbosity: [15, () => oneOf(['low', null])],
      prompt_cache_key: [20, () => oneOf(['key', null])], prompt_cache_retention: [10, () => '24h'], prompt_cache_options: [6, () => chance(90) ? { mode: 'explicit' } : null], safety_identifier: [10, () => 'user-1'], user: [10, () => chance(95) ? 'u' : null],
      logprobs: [10, () => true], top_logprobs: [10, () => 2], n: [8, () => oneOf([1, 2, null])], presence_penalty: [10, () => 0.5], frequency_penalty: [10, () => raw('0.10')],
      ...chance(85) ? { tools: [90, () => tools] } : { functions: [100, () => many(1 + pick(3), fn)], function_call: [50, () => oneOf<unknown>(['auto', 'none', { name: 'f' }])] },
      tool_choice: [40, () => oneOf<() => unknown>([() => 'auto', () => 'required', () => 'none', named, () => ({ type: 'allowed_tools', allowed_tools: { mode: oneOf(['auto', 'required']), tools: many(pick(3), () => chance(97) ? named() : { type: 'mcp' }) } }), ...chance(10) ? [() => 'odd', () => null] : []])()],
    }),
  };
};

const count = () => oneOf([0, 1, 7, 10, 25]);
const usage = () => ({
  prompt_tokens: 60 + count(), completion_tokens: count(),
  ...some({
    total_tokens: [90, () => 100 + count()],
    prompt_tokens_details: [60, () => oneOf<unknown>([null, some({ cached_tokens: [70, () => oneOf([count(), null])], cache_creation_input_tokens: [30, count], cache_write_tokens: [30, count], audio_tokens: [30, count], text_tokens: [30, count], image_tokens: [30, count] })])],
    completion_tokens_details: [60, () => oneOf<unknown>([null, some({ reasoning_tokens: [70, count], audio_tokens: [30, count], text_tokens: [30, count] })])],
  }),
});
const token = (text: string) => ({ token: text, logprob: -0.5, ...some({ bytes: [70, () => oneOf<unknown>([[72], null])], top_logprobs: [70, () => many(pick(3), () => ({ token: word(), logprob: -1.5, bytes: null }))] }) });

let answers = 0;
/** The deltas of one choice. */
const deltas = (tools: readonly Tool[], truncated: boolean): any[] => {
  const out: any[] = [];
  const alias = oneOf(['reasoning', 'reasoning_text', 'reasoning_content']);
  let text = 0;
  const speak = () => {
    for (const piece of pieces(prose())) {
      const chosen = [...piece].length;
      text += chosen;
      const delta: any = { content: piece };
      if (chance(6)) delta.annotations = many(1 + pick(2), () => {
        const start = pick(text + 1);
        return { type: 'url_citation', url_citation: { start_index: start, end_index: start + pick(12), url: 'https://a.example', title: oneOf(['A', '北京']) } };
      });
      out.push(chance(8) ? { delta, logprobs: { content: [token(piece)], refusal: null } } : { delta });
    }
    if (chance(3)) out.push({ delta: { annotations: oneOf<unknown>([[], [{ type: 'url_citation', url_citation: { start_index: 3, end_index: 1, url: 'u', title: 't' } }]]) } });
  };
  const reason = () => { for (const piece of pieces(prose())) out.push({ delta: chance(90) ? { [alias]: piece } : { reasoning: piece, reasoning_content: piece } }); };
  const refuse = () => { for (const piece of pieces(prose())) out.push({ delta: { refusal: piece }, ...chance(10) ? { logprobs: { content: null, refusal: [token(piece)] } } : {} }); };
  const hear = () => { out.push(...pieces(prose()).map(transcript => ({ delta: { audio: { id: 'audio_1', transcript } } })), ...chance(30) ? [{ delta: { audio: { data: 'UklG' } } }] : []); };
  const arguments_ = (tool: Tool) => {
    const plain = chance(92) ? oneOf(ARGUMENTS) : oneOf(BROKEN_ARGUMENTS);
    const input = tool.kind === 'custom' ? prose() : tool.kind === 'wrapped' && chance(90) ? JSON.stringify({ input: prose() }) : tool.kind === 'enveloped' && chance(90) ? `{"arguments":${plain}}` : plain;
    return pieces(truncated && chance(50) ? input.slice(0, pick(input.length)) : input);
  };
  const callTools = () => {
    const queues = many(1 + pick(3), at => {
      const tool = oneOf(tools.length === 0 ? [{ name: 'f', kind: 'function' as const }] : tools);
      const [body, key] = tool.kind === 'custom' ? ['custom', 'input'] : ['function', 'arguments'];
      const index = chance(97) ? at : at * 2 + 1;
      const id = `call_up_${++answers}`;
      const inputs = arguments_(tool);
      const lateId = chance(8);
      const lateName = chance(8);
      const first: any = { index, ...lateId ? {} : { id }, type: body, [body]: { ...lateName ? {} : { name: tool.name }, ...chance(70) ? { [key]: '' } : { [key]: inputs.shift() ?? '' } } };
      const rest: any[] = inputs.map(input => ({ index, [body]: { [key]: input } }));
      if (lateId) rest.splice(pick(rest.length + 1), 0, { index, id });
      if (lateName) rest.splice(pick(rest.length + 1), 0, { index, [body]: { name: tool.name } });
      if (chance(4)) rest.push({ index, [body]: { name: oneOf(['', 'renamed']) } });
      return [first, ...rest];
    });
    if (chance(10)) while (queues.some(queue => queue.length > 0)) out.push({ delta: { tool_calls: [oneOf(queues.filter(queue => queue.length > 0)).shift()] } });
    else if (chance(10)) out.push({ delta: { tool_calls: queues.flat() } });
    else out.push(...queues.flat().map(stated => ({ delta: { tool_calls: [stated] } })));
  };
  const callFunction = () => {
    const tool = oneOf(tools.filter(({ kind }) => kind !== 'custom').concat({ name: 'f', kind: 'function' }));
    const inputs = arguments_(tool);
    out.push({ delta: { function_call: { name: tool.name, arguments: inputs.shift() ?? '' } } }, ...inputs.map(input => ({ delta: { function_call: { arguments: input } } })));
  };
  for (const part of many(pick(4), () => oneOf([speak, speak, speak, reason, reason, ...chance(30) ? [refuse] : [], ...chance(8) ? [hear] : []]))) part();
  if (chance(50)) callTools();
  if (chance(10)) callFunction();
  if (chance(5)) speak();
  return out;
};
const stream = (target: any, tools: readonly Tool[], source: string): any[] => {
  const truncated = chance(15);
  const chunk = (choices: unknown[], more = {}) => ({ id: 'chatcmpl-up', object: 'chat.completion.chunk', created: 1_699_999_999, model: 'gpt-up', choices, ...more });
  const choices = many(chance(6) ? 2 : 1, index => {
    const own = deltas(tools, truncated);
    const hasCall = own.some(({ delta }) => delta.tool_calls !== undefined);
    return [
      ...chance(85) ? [{ index, delta: { role: 'assistant', content: oneOf(['', null]) } }] : [],
      ...own.map(entry => ({ index, ...entry })),
      ...chance(98) ? [{ index, ...chance(90) ? { delta: {} } : {}, finish_reason: truncated ? 'length' : own.some(({ delta }) => delta.function_call !== undefined) ? 'function_call' : hasCall ? 'tool_calls' : oneOf(['stop', 'stop', 'content_filter',
        // No route goes from the protocol to itself, so none has to keep a reason it does not know.
        ...source === 'openaiChatCompletions' ? [] : ['eos']]) }] : [],
      ...chance(3) ? [{ index, delta: { content: 'late' } }] : [],
    ].map((entry: any) => ({ finish_reason: null, ...entry }));
  });
  const continuous = target.stream_options?.continuous_usage_stats === true && chance(25);
  const flat: any[] = [];
  while (choices.some(queue => queue.length > 0)) {
    const queue = oneOf(choices.filter(queue => queue.length > 0));
    const entries = chance(5) ? queue.splice(0, 2) : queue.splice(0, 1);
    flat.push(chunk(entries, { ...some({ service_tier: [15, () => oneOf(['default', 'priority', null])] }), ...continuous ? { usage: usage() } : {} }));
  }
  const events = [
    ...chance(8) ? [{ id: '', object: '', created: 0, model: '', choices: [], prompt_filter_results: [] }] : [],
    ...flat,
    ...chance(2) ? [{ error: oneOf<unknown>(['broken', { message: 'busy', type: 'server_error', code: null }, { error: { msg: 'inner' }, request_id: 'r' }, 5]) }] : [],
    ...chance(80) ? [chunk([], { usage: usage() })] : [],
  ];
  if (chance(4) && flat.length > 0) for (const event of flat) Object.assign(event, { id: '', created: 'soon' });
  if (chance(2)) for (const event of events.slice(0, 2)) delete (event as any).model;
  return [...events.map(event => ({ type: 'event', event })), ...chance(96) ? [{ type: 'done' }] : []];
};

/** What a client keeps of the first choice of a response. */
const next = (payload: any, frames: any[]) => {
  const message: any = { role: 'assistant' };
  let stopped = false;
  for (const { event } of frames) for (const choice of event?.choices ?? []) {
    if (choice.index !== 0) continue;
    const { delta } = choice;
    for (const key of ['content', 'refusal', 'reasoning_text']) if (typeof delta[key] === 'string') message[key] = (message[key] ?? '') + delta[key];
    if (delta.reasoning_details) (message.reasoning_details ??= []).push(...delta.reasoning_details);
    for (const { index, id, type, ...body } of delta.tool_calls ?? []) {
      const kept = (message.tool_calls ??= [])[index] ??= { id, type };
      if (id !== undefined) kept.id = id;
      for (const [kind, piece] of Object.entries<any>(body)) for (const [key, value] of Object.entries<any>(piece)) {
        const into = kept[kind] ??= kind === 'custom' ? { name: '', input: '' } : { name: '', arguments: '' };
        into[key] = key === 'name' ? value : into[key] + value;
      }
    }
    if (choice.finish_reason) stopped = true;
  }
  if (!stopped) return undefined;
  if (message.content === '' && chance(60)) message.content = null;
  if (chance(12)) message.content = `${message.content ?? ''}!`;
  if (typeof message.content === 'string' && chance(15)) message.content = pieces(message.content).map(text => ({ type: 'text', text }));
  if (chance(10)) message.refusal = message.refusal ?? null;
  if (message.tool_calls?.length === 0 || chance(5) && message.tool_calls === undefined) message.tool_calls = [];
  return { ...payload, messages: [...payload.messages, message, ...results(message), ...chance(60) ? [user()] : []] };
};

const tools = (target: any): Tool[] => (target.tools ?? []).map((tool: any) => tool.type === 'custom'
  ? { name: tool.custom.name, kind: 'custom' }
  : { name: tool.function.name, kind: tool.function.parameters?.properties?.arguments !== undefined ? 'enveloped' : 'function' });

const errors = [
  null, 'x', {}, { error: 'text' }, { error: { message: 'slow down', type: 'rate_limit_error', code: 'rate_limit_exceeded', param: null } }, { error: { message: 'm', type: 'invalid_request_error', code: 'context_length_exceeded', param: 'messages', extra: { a: 1 } }, request_id: 'req_1' },
  { error: { message: "This model's maximum context length is 5 tokens" } }, { error: { msg: 'm', type: 5, code: 429 } }, { message: 'top', type: 'not_found_error', provider_specific_fields: { a: 1 } }, { error: { message: 5 } }, { type: 'error', error: { message: 'm' } }, { detail: 'd' },
];

export const chat: ProtocolCases = { payload, next, stream, tools, errors };
