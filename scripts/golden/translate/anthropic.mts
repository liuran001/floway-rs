// Requests and responses of Anthropic Messages.

import { ARGUMENTS, BROKEN_ARGUMENTS, PIXEL, type ProtocolCases, SCHEMAS, type Tool, chance, many, oneOf, pick, pieces, prose, raw, some, word } from './random.mts';

const cache = () => ({ type: 'ephemeral', ...some({ ttl: [40, () => '1h'] }) });
const textBlock = () => ({ type: 'text', text: prose(), ...some({ cache_control: [15, cache] }) });
const image = () => ({
  type: 'image',
  source: oneOf<unknown>([
    { type: 'base64', media_type: 'image/png', data: PIXEL }, { type: 'url', url: 'https://example.com/a.png' }, { type: 'file', file_id: 'file_1' },
    { type: 'url', url: `data:image/png;base64,${PIXEL}` }, ...chance(10) ? [{ type: 'url', url: 'ftp://example.com/a.png' }] : [],
  ]),
});
const documentBlock = () => ({
  type: 'document',
  source: oneOf<() => unknown>([
    () => ({ type: 'base64', media_type: 'application/pdf', data: 'JVBERi0x' }), () => ({ type: 'url', url: 'https://example.com/a.pdf' }), () => ({ type: 'file', file_id: 'file_2' }),
    () => ({ type: 'text', media_type: 'text/plain', data: prose() }), () => ({ type: 'content', content: prose() }),
    () => ({ type: 'content', content: many(1 + pick(3), () => chance(70)
      ? { type: 'text', text: prose(), ...some({ citations: [30, () => ({ enabled: true })], cache_control: [20, cache] }) }
      : { ...image(), ...some({ transformations: [15, () => oneOf<unknown>([{}, { oversized_image: 'x' }])], cache_control: [20, cache] }) }) }),
  ])(),
  ...some({ title: [40, () => oneOf(['A <b>', 'T & U', null])], context: [30, () => 'ctx'], citations: [30, () => ({ enabled: true })], cache_control: [20, cache] }),
});
const searchResult = () => ({ type: 'search_result', source: 'https://a.example', title: 'A', content: [{ type: 'text', text: word() }] });
const toolResult = (id: string) => ({
  type: 'tool_result', tool_use_id: id,
  ...some({
    content: [92, () => oneOf<() => unknown>([
      prose, prose, () => [], () => [textBlock()], () => many(1 + pick(3), () => oneOf<() => unknown>([textBlock, textBlock, image, documentBlock, searchResult, searchResult, () => ({ type: 'tool_reference', tool_name: 'f' })])()),
    ])()],
    is_error: [30, () => chance(70)],
  }),
});
const userBlocks = (ids: readonly string[]) => [
  ...ids.map(toolResult),
  ...many(pick(3) + (ids.length === 0 ? 1 : 0), () => oneOf<() => unknown>([textBlock, textBlock, textBlock, image, documentBlock, ...chance(4) ? [() => ({ type: 'odd' })] : []])()),
];
const user = (ids: readonly string[] = []) => ({ role: 'user', content: ids.length === 0 && chance(40) ? prose() : userBlocks(ids) });

let calls = 0;
const assistant = (names: readonly string[]) => {
  if (chance(25)) return { role: 'assistant', content: prose() };
  const blocks: any[] = many(pick(4), () => oneOf<() => unknown>([
    textBlock, () => ({ type: 'text', text: prose(), citations: oneOf<unknown>([null, [], [{ type: 'char_location', cited_text: 'cited' }]]) }),
    () => ({ type: 'thinking', thinking: prose(), signature: 'sig' }), () => ({ type: 'redacted_thinking', data: 'opaque' }),
    () => ({ type: 'tool_use', id: `toolu_${++calls}`, name: oneOf(names), input: JSON.parse(oneOf(ARGUMENTS.slice(0, 5))) }),
    () => ({ type: 'tool_use', id: `toolu_${++calls}`, name: oneOf(names), input: { a: raw('1.50'), city: 'Paris' } }),
    ...chance(3) ? [() => ({ type: 'odd_block' })] : [],
  ])());
  if (chance(15)) {
    const id = `srvtoolu_${++calls}`;
    blocks.push(
      { type: 'server_tool_use', id, name: 'web_search', input: { query: 'q' } },
      { type: 'web_search_tool_result', tool_use_id: id, content: oneOf<unknown>([[{ type: 'web_search_result', url: 'https://a.example', title: 'A', encrypted_content: 'enc' }], { type: 'web_search_tool_result_error', error_code: 'unavailable' }]) },
      ...chance(60) ? [textBlock()] : [],
    );
  }
  return { role: 'assistant', content: blocks };
};
const usedTools = (message: any): string[] => (Array.isArray(message.content) ? message.content : []).filter((block: any) => block.type === 'tool_use').map((block: any) => block.id);

const payload = () => {
  const names = ['get_weather', 'f', 'list-files'];
  const tools = many(pick(4), index => ({ name: names[index], ...some({ type: [30, () => 'custom'], description: [60, prose], strict: [25, () => chance(50)], cache_control: [10, cache] }), input_schema: oneOf(SCHEMAS) }));
  const messages: any[] = [];
  for (let turn = 1 + pick(4); turn > 0; turn--) {
    const previous = messages.at(-1);
    messages.push(user(previous?.role === 'assistant' && chance(90) ? usedTools(previous) : []));
    if (chance(8)) messages.push({ role: 'system', content: oneOf<unknown>([prose(), [], [{ type: 'text', text: prose() }]]) });
    if (turn > 1 || chance(20)) messages.push(...many(chance(10) ? 2 : 1, () => assistant(names)));
  }
  if (chance(2)) messages.push({ role: 'tool', content: 'x' });
  return {
    model: 'claude-sonnet', messages,
    ...some({
      stream: [98, () => true], max_tokens: [85, () => oneOf<unknown>([1024, 64_000, raw('100.0')])], temperature: [30, () => oneOf<unknown>([0, 0.7, 1, null, raw('0.70')])], top_p: [20, () => 0.9], top_k: [20, () => 40],
      stop_sequences: [20, () => oneOf<unknown>([[], ['END'], ['a', 'b']])],
      system: [60, () => oneOf<unknown>([prose(), [], many(1 + pick(2), textBlock), ...chance(3) ? [[{ type: 'image' }]] : []])],
      tools: [90, () => [...tools, ...chance(15) ? [{ type: 'web_search_20250305', name: 'web_search' }] : []]],
      tool_choice: [45, () => ({ ...oneOf<any>([{ type: 'auto' }, { type: 'any' }, { type: 'none' }, { type: 'tool', name: chance(95) ? tools[0]?.name ?? 'f' : 'missing' }]), ...some({ disable_parallel_tool_use: [40, () => oneOf([true, false, null])] }) })],
      thinking: [45, () => oneOf<unknown>([{ type: 'enabled', budget_tokens: oneOf([0, 1024, 4096, 30_000]) }, { type: 'disabled' }, { type: 'adaptive' }])],
      output_config: [30, () => some({ effort: [70, () => oneOf(['low', 'medium', 'high', 'max', 'none', null])], format: [50, () => ({ type: 'json_schema', schema: oneOf(SCHEMAS) })] })],
      speed: [15, () => oneOf(['fast', 'standard'])], service_tier: [25, () => oneOf(['auto', 'standard_only', 'fast', 'priority'])],
      metadata: [25, () => ({ user_id: 'u', ...some({ other: [30, () => null], third: [30, () => 'x'], odd: [4, () => 5] }) })],
    }),
  };
};

const count = () => oneOf([0, 1, 7, 10, 25]);
const usage = () => some({
  input_tokens: [97, () => chance(4) ? null : 25 + count()], output_tokens: [95, count], cache_read_input_tokens: [50, () => oneOf([count(), null])], cache_creation_input_tokens: [40, () => oneOf([count(), null])],
  cache_creation: [15, () => oneOf<unknown>([{ ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: 0 }, null])],
  output_tokens_details: [30, () => oneOf<unknown>([{ thinking_tokens: 3 }, null])], service_tier: [25, () => oneOf(['standard', 'priority', null])], speed: [20, () => oneOf(['fast', 'standard', null])],
});
const citation = () => oneOf<() => unknown>([
  () => ({ type: 'char_location', cited_text: word(), document_index: 0, document_title: oneOf(['D', null]), start_char_index: 0, end_char_index: 3, ...some({ file_id: [50, () => oneOf(['file_1', null])] }) }),
  () => ({ type: 'page_location', cited_text: 'page', document_index: 0, document_title: 'D', start_page_number: 1, end_page_number: 3 }),
  () => ({ type: 'web_search_result_location', cited_text: 'web', url: 'https://a.example', title: oneOf(['A', null]), encrypted_index: 'e' }),
  () => ({ type: 'search_result_location', cited_text: 'found', source: 'kb', title: 'K', search_result_index: 0, start_block_index: 0, end_block_index: 1 }),
  () => ({ type: 'content_block_location', cited_text: '', document_index: 0, document_title: null, start_block_index: 0, end_block_index: 1 }),
])();

let answers = 0;
const block = (index: number, tools: readonly Tool[], truncated: boolean): unknown[] => {
  const tool = oneOf(tools.length === 0 ? [{ name: 'f', kind: 'function' as const }] : tools);
  const kind = oneOf(['text', 'text', 'text', 'thinking', 'thinking', 'tool_use', 'tool_use', 'tool_use', 'redacted_thinking', 'server_tool_use', ...chance(5) ? ['fallback', 'compaction'] : []]);
  const start: Record<string, unknown> = { type: kind };
  const deltas: unknown[] = [];
  switch (kind) {
    case 'text':
      Object.assign(start, { text: chance(90) ? '' : prose() }, some({ citations: [40, () => oneOf<unknown>([null, [], [citation()]])] }));
      for (const text of pieces(prose())) {
        deltas.push({ type: 'text_delta', text });
        if (chance(15)) deltas.push({ type: 'citations_delta', citation: citation() });
      }
      break;
    case 'thinking':
      Object.assign(start, { thinking: chance(90) ? '' : prose(), signature: '' });
      deltas.push(...pieces(prose()).map(thinking => ({ type: 'thinking_delta', thinking })), ...chance(80) ? [{ type: 'signature_delta', signature: 'c2lnbmF0dXJl' }] : []);
      break;
    case 'tool_use': {
      const plain = chance(92) ? oneOf(ARGUMENTS) : oneOf(BROKEN_ARGUMENTS);
      const input = chance(8) ? plain
        : tool.kind === 'custom' ? JSON.stringify({ input: prose() })
          : tool.kind === 'enveloped' ? `{"arguments":${plain}}` : plain;
      Object.assign(start, { id: `toolu_up_${++answers}`, name: tool.name, input: chance(92) ? {} : { given: 'The quick brown fox jumps over the lazy dog.' } });
      deltas.push(...pieces(truncated && chance(50) ? input.slice(0, pick(input.length)) : input).map(partial_json => ({ type: 'input_json_delta', partial_json })));
      break;
    }
    case 'redacted_thinking': start.data = 'ZW5jcnlwdGVk'; break;
    case 'server_tool_use': Object.assign(start, { id: 'srvtoolu_1', name: 'web_search', input: { query: 'q' } }); break;
    case 'fallback': Object.assign(start, { from: { model: 'a' }, to: { model: 'claude-other' } }); break;
    default: start.content = null;
  }
  if (chance(2)) deltas.push(oneOf<unknown>([{ type: 'odd_delta' }, { type: 'text_delta', text: 'x' }, { type: 'citations_delta', citation: citation() }]));
  return [
    ...chance(99) ? [{ type: 'content_block_start', index, content_block: start }] : [],
    ...deltas.map(delta => ({ type: 'content_block_delta', index, delta })),
    ...chance(99) ? [{ type: 'content_block_stop', index }] : [],
  ];
};
const stream = (_target: any, tools: readonly Tool[]): any[] => {
  const truncated = chance(15);
  const blocks = many(pick(5), index => block(index, tools, truncated));
  const flat: unknown[] = [];
  if (chance(15)) {
    // Blocks may be open at the same time.
    const queues = blocks.map(events => [...events]);
    while (queues.some(queue => queue.length > 0)) flat.push(oneOf(queues.filter(queue => queue.length > 0)).shift()!);
  } else {
    flat.push(...blocks.flat());
  }
  const reason = truncated ? oneOf(['max_tokens', 'model_context_window_exceeded']) : oneOf(['end_turn', 'tool_use', 'stop_sequence', 'pause_turn', 'refusal', null, ...chance(5) ? ['compaction'] : []]);
  const events = [
    ...chance(99) ? [{ type: 'message_start', message: { id: chance(97) ? 'msg_up' : '', type: 'message', role: 'assistant', content: [], model: 'claude-up', stop_reason: null, stop_sequence: null, usage: usage() } }] : [],
    ...chance(10) ? [{ type: 'ping' }] : [],
    ...flat,
    ...chance(3) ? [{ type: 'error', error: { type: 'overloaded_error', message: 'busy' }, request_id: 'req_1' }] : [],
    ...many(chance(90) ? 1 : 2, () => ({ type: 'message_delta', delta: { stop_reason: reason, stop_sequence: null, ...reason === 'refusal' ? some({ stop_details: [70, () => ({ type: 'refusal', category: 'cyber', ...some({ explanation: [50, () => 'no'] }) })] }) : {} }, usage: usage() })),
    ...chance(98) ? [{ type: 'message_stop' }] : [],
  ];
  return [...events.map(event => ({ type: 'event', event })), ...chance(1) ? [{ type: 'done' }] : []];
};

/** What a client keeps of a response: its blocks as they add up. */
const next = (payload: any, frames: any[]) => {
  const blocks: any[] = [];
  const inputs: string[] = [];
  let stopped = false;
  for (const { event } of frames) {
    if (event?.type === 'content_block_start') blocks[event.index] = structuredClone(event.content_block);
    if (event?.type === 'content_block_delta') {
      const [target, delta] = [blocks[event.index], event.delta];
      if (target === undefined) return undefined;
      if (delta.type === 'text_delta') target.text += delta.text;
      if (delta.type === 'thinking_delta') target.thinking += delta.thinking;
      if (delta.type === 'signature_delta') target.signature += delta.signature;
      if (delta.type === 'input_json_delta') inputs[event.index] = (inputs[event.index] ?? '') + delta.partial_json;
    }
    if (event?.type === 'message_stop') stopped = true;
  }
  if (!stopped) return undefined;
  try {
    inputs.forEach((input, index) => { blocks[index].input = JSON.parse(input); });
  } catch {
    return undefined;
  }
  const content = blocks.filter(block => block !== undefined);
  const texts = content.filter(block => block.type === 'text' || block.type === 'thinking');
  if (chance(12) && texts.length > 0) {
    const changed = oneOf(texts);
    changed[changed.type] += '!';
  }
  // Two texts are one to some clients, and one is two.
  if (chance(15)) {
    const at = content.findIndex((block, index) => block.type === 'text' && content[index + 1]?.type === 'text');
    if (at >= 0) content.splice(at, 2, { type: 'text', text: content[at].text + content[at + 1].text, citations: [] });
  }
  const answer = { role: 'assistant', content };
  return { ...payload, messages: [...payload.messages, answer, user(usedTools(answer))] };
};

const tools = (target: any): Tool[] => (target.tools ?? []).map((tool: any) => ({
  name: tool.name,
  kind: tool.input_schema?.properties?.arguments !== undefined ? 'enveloped' : tool.input_schema?.required?.[0] === 'input' ? 'custom' : 'function',
}));

const errors = [
  null, 'x', {}, { type: 'error' }, { type: 'error', error: { type: 'rate_limit_error', message: 'slow down' } }, { type: 'error', error: { type: 'odd', message: 'm', extra: 1 }, request_id: 'req_1' },
  { type: 'error', error: { type: 'invalid_request_error', message: 'prompt is too long: 5 tokens > 4 maximum' } }, { type: 'error', error: { type: 'invalid_request_error', message: "This model's maximum context length is 5 tokens" } },
  { error: { message: 'm', code: 'context_length_exceeded', param: 'messages' } }, { error: { msg: 'm', type: 5, code: null } }, { message: 'top', type: 'not_found_error', provider_specific_fields: { a: 1 } }, { type: 'error', error: { message: 5 } },
];

export const anthropic: ProtocolCases = { payload, next, stream, tools, errors };
