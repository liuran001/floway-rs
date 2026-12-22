// Requests and responses of OpenAI Responses.

import { ARGUMENTS, BROKEN_ARGUMENTS, PIXEL, type ProtocolCases, SCHEMAS, type Tool, chance, many, oneOf, pick, pieces, prose, raw, some, word } from './random.mts';

const rarely = (percent: number, ...makers: (() => unknown)[]) => chance(percent) ? makers : [];
const textPart = () => ({ type: 'input_text', text: prose() });
const imagePart = () => ({ type: 'input_image', ...oneOf<any>([{ image_url: 'https://example.com/a.png' }, { image_url: `data:image/png;base64,${PIXEL}` }, { file_id: 'file_1' }, { image_url: null, file_id: 'file_2' }, ...chance(4) ? [{}] : []]), ...some({ detail: [50, () => oneOf(['low', 'auto', 'original', null])] }) });
const filePart = () => ({ type: 'input_file', ...oneOf<any>([{ file_id: 'file_1' }, { file_url: 'https://example.com/a.pdf' }, { file_data: 'data:application/pdf;base64,JVBERi0x' }, { file_data: 'JVBERi0x' }, { file_id: null, file_url: 'https://example.com/b.pdf' }, ...chance(4) ? [{}] : []]), ...some({ filename: [50, () => oneOf(['a.pdf', null])] }) });
const audioPart = () => ({ type: 'input_audio', ...oneOf<any>([{ audio_url: 'https://example.com/a.wav' }, { file_id: 'file_3' }, {}, { audio_url: 'a', file_id: 'b' }]) });
const userPart = () => oneOf<() => unknown>([textPart, textPart, textPart, imagePart, filePart, () => ({ type: 'output_text', text: prose() }), ...rarely(2, audioPart)])();
const user = () => ({ type: 'message', role: 'user', content: oneOf<() => unknown>([prose, prose, () => many(1 + pick(3), userPart), ...rarely(10, () => [])])() });
const system = () => ({ type: 'message', role: oneOf(['system', 'developer']), content: oneOf<() => unknown>([prose, prose, () => many(pick(3), textPart), ...rarely(4, () => [imagePart()])])() });
const agentMessage = () => ({
  type: 'agent_message', author: oneOf(['/root/worker', 'a<b>&"\'']), recipient: '/root',
  content: many(pick(4), () => oneOf<() => unknown>([textPart, textPart, imagePart, filePart,
    () => ({ type: oneOf(['output_text', 'text', 'summary_text', 'reasoning_text']), text: prose() }), () => ({ type: 'refusal', refusal: prose() }),
    () => ({ type: 'computer_screenshot', ...oneOf<any>([{ image_url: 'https://example.com/s.png' }, { file_id: 'file_4', detail: 'high' }]) }),
    ...rarely(5, audioPart, () => ({ type: 'odd' }), () => ({ type: 'input_text', text: 5 }), () => ({ type: 'input_image', image_url: 5 }))])()),
  ...chance(3) ? { author: 5 } : {}, ...chance(3) ? { content: 'text' } : {},
});
const toolOutput = () => oneOf<() => unknown>([prose, prose, () => many(pick(4), () => chance(95) ? userPart() : { type: 'text', text: prose() })])();
const standalone = () => ({ type: 'function_call_output', ...chance(50) ? { call_id: null } : {}, ...some({ name: [60, () => oneOf<unknown>(['notify', null, 'a<b'])] }), output: oneOf<() => unknown>([prose, () => many(pick(4), userPart)])() });

/** What answers the calls of an assistant's turn. */
const results = (items: any[]) => items.filter(item => item.type === 'function_call' || item.type === 'custom_tool_call')
  .map(item => ({ type: `${item.type}_output`, call_id: item.call_id, output: toolOutput(), ...some({ status: [30, () => oneOf(['completed', 'incomplete', null])], id: [10, () => 'fco_1'] }) }));

let calls = 0;
const NAMES = [{ name: 'get_weather' }, { name: 'f' }, { name: 'list-files' }, { name: 'read', namespace: 'mcp__files' }, { name: 'f', namespace: 'mcp__files' }];
const call = () => chance(20)
  ? { type: 'custom_tool_call', call_id: `call_${++calls}`, name: oneOf(['patch', 'f']), input: prose(), ...some({ id: [50, () => `ctc_${calls}`], status: [50, () => 'completed'] }) }
  : { type: 'function_call', call_id: chance(4) ? 'call_'.repeat(16) + ++calls : `call_${++calls}`, ...oneOf(NAMES), arguments: oneOf([...ARGUMENTS, ...chance(20) ? BROKEN_ARGUMENTS : []]), ...some({ id: [50, () => `fc_${calls}`], status: [50, () => oneOf(['completed', 'incomplete'])], caller: [2, () => ({ type: oneOf(['program', 'direct']) })] }) };
const reasoning = () => ({
  type: 'reasoning', id: `rs_${++calls}`, summary: many(pick(3), () => ({ type: 'summary_text', text: prose() })),
  ...some({ content: [40, () => oneOf<unknown>([null, many(1 + pick(2), () => ({ type: 'reasoning_text', text: prose() }))])], encrypted_content: [60, () => oneOf(['opaque', null])] }),
});
const answer = () => ({
  type: 'message', role: 'assistant',
  content: oneOf<() => unknown>([prose, () => many(1 + pick(3), () => oneOf<any>([{ type: 'output_text', text: prose(), annotations: [] }, { type: 'output_text', text: prose() }, { type: 'refusal', refusal: prose() }, ...chance(3) ? [{ type: 'input_image' }] : []])), ...rarely(8, () => [])])(),
  ...some({ id: [50, () => `msg_${++calls}`], status: [50, () => 'completed'], phase: [15, () => 'commentary'] }),
});
const assistant = () => many(1 + pick(4), () => oneOf([answer, answer, reasoning, call, call])());

const functionTool = (name: string) => ({ type: 'function', name, ...some({ description: [60, () => chance(90) ? prose() : null], strict: [50, () => oneOf([true, false, null])], parameters: [90, () => oneOf<unknown>([...SCHEMAS, null])], defer_loading: [2, () => chance(50)], allowed_callers: [3, () => [oneOf(['direct', 'programmatic'])]] }) });
const customTool = (name: string) => ({ type: 'custom', name, ...some({ description: [50, prose], format: [60, () => oneOf<unknown>([{ type: 'text' }, { type: 'grammar', definition: 'start: "a"', syntax: oneOf(['lark', 'regex']) }, ...chance(5) ? [{ type: 'odd' }, { type: 'grammar', definition: 'a' }] : []])] }) });
const namespaceTool = (name: string) => ({
  // No description is `null`: TypeScript would state that as text.
  type: 'namespace', name, ...some({ description: [60, prose] }),
  tools: ['read', 'f', 'write'].slice(0, 1 + pick(3)).map(name => {
    const tool: any = chance(85) ? functionTool(name) : customTool(name);
    if (tool.description === null) delete tool.description;
    return tool;
  }).concat(chance(2) ? [{ type: 'mcp' }] : []),
});
const declared = () => [
  ...['get_weather', 'f', 'list-files'].slice(0, pick(4)).map(functionTool),
  ...chance(25) ? [customTool(oneOf(['patch', 'f']))] : [],
  ...chance(25) ? [namespaceTool('mcp__files')] : [],
  ...chance(8) ? [namespaceTool('other')] : [],
  ...chance(2) ? [{ type: oneOf(['web_search', 'mcp', 'programmatic_tool_calling']) }] : [],
];
const lateTools = () => chance(50) ? { type: 'additional_tools', role: 'developer', tools: declared() } : { type: 'tool_search_output', call_id: null, status: 'completed', execution: 'server', tools: declared() };

const payload = () => {
  const input: any[] = chance(40) ? many(1 + pick(2), system) : [];
  for (let turn = 1 + pick(4); turn > 0; turn--) {
    if (chance(8)) input.push(system());
    if (chance(5)) input.push(agentMessage());
    if (chance(5)) input.push(standalone());
    if (chance(8)) input.push(lateTools());
    input.push(user());
    if (chance(20)) input.push(user());
    if (turn > 1 || chance(20)) {
      const items = assistant();
      input.push(...items, ...chance(97) ? results(items) : []);
      if (chance(10)) input.push(...assistant());
    }
  }
  if (chance(3)) input.push(oneOf<any>([{ type: 'item_reference', id: 'x' }, { type: 'message', role: 'odd', content: 'x' }, { type: 'odd', n: raw('1.0') }, { type: 'function_call_output', call_id: 'nobody', output: 'x' }, { type: 'web_search_call', id: 'ws_1', status: 'completed' }]));
  const named = () => oneOf<any>([{ type: 'function', name: 'f' }, { type: 'function', name: 'get_weather' }, { type: 'custom', name: 'patch' }, { type: 'function', name: 'mcp__files.read' }, { type: 'function', name: 'mcp__files__f' }]);
  const selector = () => oneOf<() => unknown>([named, named, named, () => ({ type: 'namespace', name: 'mcp__files' }), ...rarely(5, () => ({ type: 'mcp', server_label: 's' }), () => ({ type: 'namespace', name: 'nobody', more: 1 }))])();
  return {
    model: 'gpt', input,
    ...some({
      instructions: [40, () => oneOf([prose(), null])], stream: [98, () => true],
      tools: [85, declared],
      tool_choice: [30, () => oneOf<() => unknown>([() => 'auto', () => 'required', () => 'none', named, () => ({ type: 'allowed_tools', mode: oneOf(['auto', 'required']), tools: many(pick(3), selector) }), ...rarely(8, () => 'odd', () => null, () => ({ type: 'web_search' }), () => ({ type: 'allowed_tools', mode: 'odd' }))])()],
      temperature: [30, () => oneOf<unknown>([0, 0.7, null, raw('0.70')])], top_p: [20, () => 0.9], presence_penalty: [10, () => 0.5], frequency_penalty: [10, () => raw('0.10')],
      max_output_tokens: [40, () => oneOf<unknown>([1024, raw('100.0'), null])],
      text: [30, () => some({ format: [80, () => oneOf<unknown>([{ type: 'text' }, { type: 'json_object' }, { type: 'json_schema', ...some({ name: [80, () => 'answer'], description: [30, () => 'd'], schema: [90, () => oneOf(SCHEMAS)], strict: [50, () => oneOf([true, false, null])], json_schema: [20, () => ({ name: 'nested', schema: oneOf(SCHEMAS), strict: true, description: 'n' })] }) }, null])], verbosity: [40, () => oneOf(['low', null])] })],
      metadata: [20, () => oneOf<unknown>([{ a: 'b' }, null])], store: [15, () => oneOf([true, false, null])], service_tier: [25, () => oneOf(['auto', 'default', 'flex', 'priority', 'fast', null])],
      parallel_tool_calls: [25, () => oneOf([true, false, null])],
      reasoning: [35, () => oneOf<unknown>([null, some({ effort: [80, () => oneOf(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', null])], summary: [60, () => oneOf(['auto', 'concise', 'detailed', null])] })])],
      prompt_cache_key: [20, () => oneOf(['key', null])], prompt_cache_retention: [10, () => '24h'], prompt_cache_options: [6, () => some({ mode: [90, () => 'explicit'], ttl: [40, () => '1h'] })], safety_identifier: [10, () => 'user-1'], user: [10, () => 'u'],
      include: [25, () => oneOf<unknown>([['reasoning.encrypted_content'], ['message.output_text.logprobs', 'reasoning.encrypted_content'], [], null])], top_logprobs: [10, () => 2],
    }),
  };
};

const count = () => oneOf([0, 1, 7, 10, 25]);
const usage = () => ({
  input_tokens: 60 + count(), output_tokens: count(), total_tokens: 100 + count(),
  ...some({
    input_tokens_details: [70, () => oneOf<unknown>([null, some({ cached_tokens: [70, () => oneOf([count(), null])], cache_creation_input_tokens: [30, count], cache_write_tokens: [30, count], audio_tokens: [30, count], text_tokens: [30, count], image_tokens: [30, count] })])],
    output_tokens_details: [70, () => oneOf<unknown>([null, some({ reasoning_tokens: [70, count], audio_tokens: [30, count], text_tokens: [30, count] })])],
  }),
});
const token = (text: string) => ({ token: text, logprob: -0.5, bytes: [72], top_logprobs: many(pick(3), () => ({ token: word(), logprob: -1.5, bytes: null })) });
const annotation = (length: number) => {
  const start = pick(length + 1);
  const range = { start_index: start, end_index: start + pick(Math.max(1, length - start + 1)) };
  if (chance(3)) range.end_index += 9;
  return oneOf<any>([
    { type: 'url_citation', url: 'https://a.example', title: oneOf(['A', '北京']), ...range }, { type: 'url_citation', url: 'https://b.example', title: 'B', ...range },
    { type: 'file_citation', file_id: 'file_1', filename: 'a.pdf', index: 3 }, { type: 'container_file_citation', container_id: 'c', file_id: 'file_2', filename: 'b', ...range }, { type: 'file_path', file_id: 'file_3', index: 1 },
    ...chance(20) ? [{ type: 'odd_citation' }] : [],
  ]);
};

let answers = 0;
/** One item, as events that lack what an envelope adds, and as it ends. */
const outputItem = (index: number, tools: readonly Tool[], truncated: boolean): { events: any[]; item: any } => {
  const id = `up_${++answers}`;
  const status = truncated ? 'incomplete' : 'completed';
  const kind = oneOf(['message', 'message', 'message', 'reasoning', 'reasoning', 'call', 'call', 'call', ...chance(20) ? ['image', 'search'] : []]);
  const events: any[] = [];
  const at = { output_index: index, item_id: id };
  const wrap = (added: any, item: any) => ({
    events: [{ type: 'response.output_item.added', output_index: index, item: added }, ...events, ...chance(97) ? [{ type: 'response.output_item.done', output_index: index, item }] : []],
    item,
  });
  const streamText = (type: string, key: string, text: string, where: any, each?: (piece: string, sofar: number) => void) => {
    let sofar = 0;
    for (const piece of pieces(text)) {
      sofar += [...piece].length;
      events.push({ type: `response.${type}.delta`, ...at, ...where, delta: piece, ...type === 'output_text' ? { logprobs: [] } : {} });
      each?.(piece, sofar);
    }
    if (chance(1)) events.push({ type: `response.${type}.delta`, ...at, ...where, delta: '' });
    if (chance(90)) events.push({ type: `response.${type}.done`, ...at, ...where, [key]: chance(2) ? '' : text, ...type === 'output_text' ? { logprobs: [] } : {} });
  };
  if (kind === 'message') {
    const hasLogprobs = chance(8);
    const parts = many(chance(80) ? 1 : pick(4), content_index => {
      const text = prose();
      if (chance(12)) {
        if (chance(90)) events.push({ type: 'response.content_part.added', ...at, content_index, part: { type: 'refusal', refusal: '' } });
        streamText('refusal', 'refusal', text, { content_index });
        const part = { type: 'refusal', refusal: text };
        if (chance(90)) events.push({ type: 'response.content_part.done', ...at, content_index, part });
        return part;
      }
      if (chance(92)) events.push({ type: 'response.content_part.added', ...at, content_index, part: { type: 'output_text', text: chance(5) ? text.slice(0, 1) : '', ...chance(90) ? { annotations: [] } : {}, logprobs: [] } });
      const annotations: any[] = [];
      const logprobs: any[] = [];
      const mark = (length: number) => {
        const stated = annotation(length);
        if (chance(85)) events.push({ type: 'response.output_text.annotation.added', ...at, content_index, annotation_index: annotations.length, annotation: stated });
        annotations.push(stated);
      };
      streamText('output_text', 'text', text, { content_index }, (piece, sofar) => {
        if (hasLogprobs) {
          logprobs.push(token(piece));
          events.at(-1).logprobs = [logprobs.at(-1)];
        }
        if (chance(8)) mark(sofar);
      });
      if (chance(8)) mark([...text].length);
      const part = { type: 'output_text', text, ...annotations.length > 0 || chance(95) ? { annotations } : {}, ...chance(90) ? { logprobs } : {} };
      if (chance(90)) events.push({ type: 'response.content_part.done', ...at, content_index, part });
      return part;
    });
    const item = { type: 'message', id, status, role: 'assistant', content: parts, ...some({ phase: [10, () => 'final_answer'] }) };
    return wrap({ ...item, status: 'in_progress', content: [] }, item);
  }
  if (kind === 'reasoning') {
    const summary = many(pick(3), summary_index => {
      const part = { type: 'summary_text', text: prose() };
      if (chance(90)) events.push({ type: 'response.reasoning_summary_part.added', ...at, summary_index, part: { type: 'summary_text', text: '' } });
      streamText('reasoning_summary_text', 'text', part.text, { summary_index });
      if (chance(90)) events.push({ type: 'response.reasoning_summary_part.done', ...at, summary_index, part });
      return part;
    });
    const content = many(chance(30) ? 1 + pick(2) : 0, content_index => {
      const part = { type: 'reasoning_text', text: prose() };
      if (chance(50)) events.push({ type: 'response.content_part.added', ...at, content_index, part: { type: 'reasoning_text', text: '' } });
      streamText(chance(85) ? 'reasoning_text' : 'reasoning', 'text', part.text, { content_index });
      if (chance(50)) events.push({ type: 'response.content_part.done', ...at, content_index, part });
      return part;
    });
    const item = { type: 'reasoning', id, summary, ...content.length > 0 || chance(20) ? { content } : {}, ...some({ encrypted_content: [60, () => 'opaque'], status: [30, () => status] }) };
    return wrap({ type: 'reasoning', id, summary: [], ...some({ encrypted_content: [30, () => 'early'] }) }, item);
  }
  if (kind === 'call') {
    const tool = oneOf(tools.length === 0 ? [{ name: 'f', kind: 'function' as const }] : tools);
    const plain = chance(92) ? oneOf(ARGUMENTS) : oneOf(BROKEN_ARGUMENTS);
    const input = tool.kind === 'custom' ? prose() : tool.kind === 'wrapped' && chance(90) ? JSON.stringify({ input: prose() }) : tool.kind === 'enveloped' && chance(90) ? `{"arguments":${plain}}` : plain;
    const text = truncated && chance(50) ? input.slice(0, pick(input.length)) : input;
    const [type, field, key] = tool.kind === 'custom' ? ['custom_tool_call', 'custom_tool_call_input', 'input'] : ['function_call', 'function_call_arguments', 'arguments'];
    streamText(field, key, text, {});
    const item: any = { type, id, call_id: `call_up_${answers}`, name: tool.name, ...some({ status: [80, () => status], namespace: [3, () => 'group'] }), ...tool.namespace === undefined ? {} : { namespace: tool.namespace }, [key]: text };
    const added = { ...item, [key]: '', ...'status' in item ? { status: 'in_progress' } : {} };
    if (chance(3)) delete added.call_id;
    return wrap(added, item);
  }
  if (kind === 'image') {
    const item = { type: 'image_generation_call', id, status: 'completed', result: PIXEL, ...some({ output_format: [70, () => 'webp'], size: [30, () => '1024x1024'] }) };
    events.push({ type: 'response.image_generation_call.in_progress', ...at }, { type: 'response.image_generation_call.completed', ...at });
    const early = chance(20) ? { result: PIXEL } : { result: null };
    return wrap({ type: 'image_generation_call', id, status: 'in_progress', ...early }, item);
  }
  events.push({ type: 'response.web_search_call.searching', ...at });
  return wrap({ type: 'web_search_call', id, status: 'in_progress' }, { type: 'web_search_call', id, status: 'completed', action: { type: 'search', query: 'q' } });
};

/** Makes a mistake an upstream may make. */
const spoil = (events: any[]) => {
  const at = pick(events.length);
  const event = events[at];
  if (event === undefined) return;
  oneOf<() => void>([
    () => { events.splice(at, 1); }, () => { events.splice(at, 0, structuredClone(event)); },
    () => { event.output_index = oneOf<unknown>([-1, 'x', 9, undefined]); },
    () => { if (event.item) event.item.id = oneOf<any>(['other', undefined]); }, () => { if (event.item) event.item.namespace = 'late'; },
    () => { if (event.item) event.item.type = oneOf(['message', 'function_call', 'odd']); },
    () => { if ('content_index' in event) event.content_index += oneOf([1, -1]); }, () => { if ('summary_index' in event) event.summary_index += 1; },
    () => { if ('text' in event) event.text = oneOf<any>(['other', null, 5]); }, () => { if ('arguments' in event) event.arguments += ' '; },
    () => { if (event.part) event.part.type = oneOf(['output_text', 'refusal', 'reasoning_text', 'odd']); },
    () => { if (event.item) for (const key of ['name', 'call_id', 'result']) if (typeof event.item[key] === 'string') event.item[key] += '_changed'; },
    () => { if (event.item) for (const key of ['content', 'summary']) if (Array.isArray(event.item[key])) event.item[key].pop(); },
    () => { if ('annotation_index' in event) event.annotation_index = oneOf<unknown>([5, 0, 'x']); }, () => { if (event.annotation) event.annotation.title = 'changed'; },
    () => { if (event.type.includes('arguments')) event.type = event.type.replace('function_call_arguments', 'custom_tool_call_input'); },
  ])();
};
const stream = (_target: any, tools: readonly Tool[]): any[] => {
  const truncated = chance(12);
  const items = many(pick(5), index => outputItem(index, tools, truncated && chance(60)));
  let flat: any[] = [];
  if (chance(15)) {
    // Items may be open at the same time.
    const queues = items.map(({ events }) => [...events]);
    while (queues.some(queue => queue.length > 0)) flat.push(oneOf(queues.filter(queue => queue.length > 0)).shift());
  } else {
    flat = items.flatMap(({ events }) => events);
  }
  if (chance(3)) {
    const audio = pieces(prose()).map(delta => ({ type: 'response.audio.transcript.delta', delta }));
    flat.splice(pick(flat.length + 1), 0, ...audio, ...chance(50) ? [{ type: 'response.audio.delta', delta: 'UklG' }, { type: 'response.audio.done' }] : [], ...chance(80) ? [{ type: 'response.audio.transcript.done' }] : []);
  }
  flat = structuredClone(flat);
  if (chance(12)) spoil(flat);
  const response = (more: any) => ({ id: 'resp_up', object: 'response', created_at: 1_699_999_999, model: 'gpt-up', status: 'in_progress', output: [], error: null, incomplete_details: null, usage: null, ...more });
  let output: any[] = items.map(({ item }) => structuredClone(item));
  if (chance(8)) output = [];
  else if (chance(3)) output.pop();
  else if (chance(3)) output.push({ type: 'message', id: 'late', status: 'completed', role: 'assistant', content: [{ type: 'output_text', text: prose(), annotations: [] }] });
  else if (chance(5)) for (const item of output) if (item.encrypted_content) item.encrypted_content = 'again';
  else if (chance(3) && item.content?.[0]) item.content[0].text = 'changed';
  const tier = some({ service_tier: [40, () => oneOf(['default', 'priority', null])] });
  const terminal = truncated ? { type: 'response.incomplete', response: response({ status: 'incomplete', output, usage: usage(), incomplete_details: { reason: oneOf(['max_output_tokens', 'content_filter']) }, ...tier }) }
    : chance(3) ? { type: 'response.failed', response: response({ status: 'failed', output, error: oneOf<unknown>([{ code: 'cyber_policy', message: 'no' }, { code: 'bio_policy', message: null }, { code: 'server_error', message: 'broken' }, { message: 5, type: 't' }, null, 'text']) }) }
      : { type: 'response.completed', response: response({ status: 'completed', output, usage: chance(95) ? usage() : null, ...tier }) };
  const events: any[] = [
    ...chance(98) ? [{ type: 'response.created', response: response({}) }] : [],
    ...chance(80) ? [{ type: 'response.in_progress', response: response(chance(2) ? { model: 'gpt-other' } : chance(5) ? { usage: usage() } : {}) }] : [],
    ...flat,
    ...chance(2) ? [oneOf<any>([{ type: 'error', code: 'rate_limit_exceeded', message: 'busy', param: null }, { type: 'error', error: { type: 'server_error', message: 'inner' } }, { type: 'odd' }, { type: 'keepalive' }])] : [],
    ...chance(98) ? [terminal] : [],
  ];
  if (chance(2)) delete events[0]?.response?.[oneOf(['id', 'model', 'created_at', 'output'])];
  return [...events.map((event, sequence_number) => ({ type: 'event', event: { ...event, sequence_number } })), ...chance(1) ? [{ type: 'done' }] : []];
};

/** What a client keeps of a response: the items it ended with. */
const next = (payload: any, frames: any[]) => {
  const terminal = frames.map(({ event }) => event).find(event => event?.type === 'response.completed' || event?.type === 'response.incomplete');
  if (terminal === undefined) return undefined;
  const items: any[] = structuredClone(terminal.response.output);
  if (chance(12) && items.length > 0) {
    const changed = oneOf(items);
    if (changed.content?.[0]?.text !== undefined) changed.content[0].text += '!';
    if (changed.arguments !== undefined) changed.arguments += ' ';
    if (changed.summary?.[0]) changed.summary[0].text += '!';
  }
  // Clients leave out what they need not send back.
  if (chance(20)) for (const item of items) if (item.type !== 'reasoning') delete item.id;
  if (chance(15)) for (const item of items) delete item.status;
  if (chance(8)) for (const item of items) if (item.type === 'message' && item.content.length === 1 && item.content[0].type === 'output_text') item.content = item.content[0].text;
  if (chance(5)) items.splice(pick(items.length + 1), 1);
  return { ...payload, input: [...payload.input, ...items, ...results(items), ...chance(60) ? [user()] : []] };
};

const tools = (target: any): Tool[] => (target.tools ?? []).map((tool: any) => tool.type === 'custom'
  ? { name: tool.name, kind: 'custom' }
  : { name: tool.name, kind: tool.parameters?.properties?.arguments !== undefined ? 'enveloped' : 'function' });

const errors = [
  null, 'x', {}, { error: 'text' }, { error: { message: 'slow down', type: 'rate_limit_error', code: 'rate_limit_exceeded', param: null } }, { error: { message: 'm', type: 'invalid_request_error', code: 'context_length_exceeded', param: 'input', extra: { a: 1 } }, request_id: 'req_1' },
  { error: { message: "This model's maximum context length is 5 tokens" } }, { error: { msg: 'm', type: 5, code: 429 } }, { message: 'top', type: 'not_found_error', provider_specific_fields: { a: 1 } }, { type: 'error', code: 'c', message: 'm', param: 'p', sequence_number: 3 }, { error: { message: 5 } }, { detail: 'd' },
];

export const responses: ProtocolCases = { payload, next, stream, tools, errors };
