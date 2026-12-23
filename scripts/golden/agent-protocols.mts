// Generates crates/libs/protocols/tests/agent-protocols.generated.json: the
// Anthropic Messages and OpenAI Responses protocols, as `libs/protocols` does
// them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/agent-protocols.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../floway.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) throw new Error('FLOWAY_TS_DIR is not at FLOWAY_COMMIT');

const protocol = (path: string) => import(pathToFileURL(join(tsDir, 'libs/protocols/src', path)).href);
const common = { ...await protocol('common/index.ts'), ...await protocol('common/decode-stream.ts') };
const messages = { ...await protocol('anthropic-messages/index.ts'), ...await protocol('anthropic-messages/error.ts'), ...await protocol('anthropic-messages/usage.ts') };
const responses: Record<string, any> = {};
for (const file of ['index', 'error', 'from-result', 'web-search-lifecycle', 'image-generation-lifecycle', 'canonicalize-payload', 'compact', 'websocket', 'tools', 'assistant-items', 'history', 'canonical-history', 'reassemble', 'to-result', 'to-sse', 'stream', 'terminal-event']) {
  Object.assign(responses, await protocol(`openai-responses/${file}.ts`));
}

let seed = 23;
const pick = (n: number) => {
  seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0;
  return Math.floor((seed / 2 ** 32) * n);
};
const oneOf = <T,>(values: readonly T[]): T => values[pick(values.length)]!;
const chance = (percent: number) => pick(100) < percent;
const many = <T,>(count: number, make: (index: number) => T): T[] => Array.from({ length: count }, (_, index) => make(index));
const some = (members: Record<string, [number, () => unknown]>): Record<string, unknown> =>
  Object.fromEntries(Object.entries(members).filter(([, [percent]]) => chance(percent)).map(([key, [, make]]) => [key, make()]));
const copy = <T,>(value: T): T => JSON.parse(JSON.stringify(value)) as T;

// The engine's own words for malformed JSON are not part of the contract.
const describe = (error: unknown) => ({ error: error instanceof SyntaxError ? 'SyntaxError' : (error as Error).message });
const attempt = (run: () => unknown) => {
  try {
    return { value: run() };
  } catch (error) {
    return describe(error);
  }
};
async function* iterate<T>(items: readonly T[]) {
  yield* items;
}
const plainFrame = (frame: any) => frame && { type: frame.type, data: frame.data, ...frame.event == null ? {} : { event: frame.event } };
const word = () => oneOf(['He', 'llo', ' ', 'w\u00f6rld', '', '\n', '\u{1f600}']);
const extra = () => oneOf<unknown>([null, 'v', 1, true, { a: 1 }, [1], []]);

// ---- Anthropic Messages.

const betaHeaders = ['', ' ', 'a', 'a,b', ' a , ,b,', ',', '\u00a0a\u00a0,b c'].map(header => ({ header, names: messages.parseAnthropicBetaHeader(header) }));
const errorValues = [
  null, 'x', [], {}, { type: 'error' }, { type: 'error', error: {} }, { type: 'error', error: { type: 't' } }, { type: 'error', error: { message: 'm' } }, { type: 'error', error: { type: 't', message: 'm' } }, { type: 'other', error: { type: 't', message: 'm' } }, { error: { type: 't', message: 'm' } },
  { type: 'error', message: 'm' }, { type: 'error', message: 5 }, { message: 'm' }, { error: { message: 'm' } }, { type: 'error', message: 5, error: { message: 'm' } }, { type: 'error', message: 'top', error: { message: 'm' } }, { type: '' }, { type: 'x' }, { type: 5 }, { type: 'response.completed' }, { type: 'response.failed' }, { type: 'response.incomplete' }, { type: 'response.queued' },
].map(value => ({
  value,
  anthropic: messages.isAnthropicErrorBody(value),
  anthropicDecoded: messages.decodeAnthropicError({ kind: 'json', value }) !== null,
  responses: responses.isOpenAIResponsesErrorBody(value),
  responsesDecoded: responses.decodeOpenAIResponsesError({ kind: 'json', value }) !== null,
  responsesEvent: responses.isOpenAIResponsesErrorEvent(value),
  streamEvent: responses.isOpenAIResponsesStreamEvent(value),
  terminal: value !== null && responses.isOpenAIResponsesTerminalEvent(value),
}));

const count = () => oneOf([0, 1, 7, 10, 25]);
const cacheCreation = () => some({ ephemeral_5m_input_tokens: [70, count], ephemeral_1h_input_tokens: [70, count] });
const usage = (extended = true) => ({
  ...some({
    input_tokens: [85, () => oneOf([count(), count(), null])], output_tokens: [95, count], cache_read_input_tokens: [60, () => oneOf([count(), null])], cache_creation_input_tokens: [60, () => oneOf([count(), null])],
    output_tokens_details: [30, () => oneOf<unknown>([{ thinking_tokens: 3 }, null])], server_tool_use: [30, () => oneOf<unknown>([{ web_search_requests: 1 }, null])], iterations: [25, () => oneOf<unknown>([[{ type: 'message', input_tokens: 1 }], [], null])], fallback_credit: [15, () => oneOf<unknown>([{ a: 1 }, null])],
  }),
  ...extended ? some({ cache_creation: [40, () => oneOf<unknown>([cacheCreation(), cacheCreation(), null])], service_tier: [40, () => oneOf(['standard', 'priority', null])], speed: [30, () => oneOf(['fast', 'standard', null])], inference_geo: [30, () => oneOf(['us', null])], vendor: [15, extra] }) : {},
});
const usages = many(120, () => {
  const [current, delta] = [usage(), { output_tokens: 1, ...usage() }];
  const snapshot = messages.anthropicMessagesUsageSnapshot(copy(current));
  return { current, delta, toDelta: messages.toAnthropicMessagesUsageDelta(current), toDeltaEx: messages.toAnthropicMessagesUsageDeltaEx(current), snapshot, merged: messages.mergeAnthropicMessagesUsageSnapshot(snapshot, copy(delta)) };
});
const splitCounts = [undefined, 0, 3, 5, 8, 1.5, -1];
const splits = splitCounts.flatMap(total => splitCounts.flatMap(five => splitCounts.map(hour => ({
  args: [total ?? null, five ?? null, hour ?? null],
  ...attempt(() => messages.splitAnthropicMessagesCacheCreationTokens({ ...total === undefined ? {} : { cache_creation_input_tokens: total }, cache_creation: { ...five === undefined ? {} : { ephemeral_5m_input_tokens: five }, ...hour === undefined ? {} : { ephemeral_1h_input_tokens: hour } } })),
}))));

const toolInputs = ['{"a":1,"b":[true,null,"x\\"y"]}', '{"city":"Paris","days":3.5}', '{}', '{"n":1.0,"big":12345678901234567890}', '[1,2,{"a":-3}]', 'abc', '{"a":}', '{"a" 1}'];
const pieces = (text: string) => {
  const out: string[] = [];
  for (let at = 0; at < text.length;) {
    const end = at + 1 + pick(8);
    out.push(text.slice(at, end));
    at = end;
  }
  return out;
};
const messagesBlock = (index: number): unknown[] => {
  const kind = oneOf(['text', 'text', 'tool_use', 'tool_use', 'server_tool_use', 'thinking', 'thinking', 'redacted_thinking', 'compaction', 'web_search_tool_result', 'vendor']);
  const unknown = some({ vendor: [15, extra], caller: [15, () => ({ type: 'direct' })] });
  const block: Record<string, unknown> = { type: kind };
  if (kind === 'text') Object.assign(block, { text: oneOf(['', 'pre']) }, some({ citations: [50, () => oneOf<unknown>([null, [], [{ type: 'char_location' }]])] }));
  if (kind.endsWith('tool_use')) Object.assign(block, { id: 'toolu_1', name: 'f', input: oneOf<unknown>([{}, { given: 1 }]) });
  if (kind === 'thinking') Object.assign(block, { thinking: oneOf(['', 'pre']) }, some({ signature: [60, () => ''] }));
  if (kind === 'redacted_thinking') Object.assign(block, { data: 'enc' });
  if (kind === 'compaction') Object.assign(block, { content: null });
  if (kind === 'web_search_tool_result') Object.assign(block, { tool_use_id: 'x', content: [] });
  const input = chance(85) ? toolInputs[pick(5)]! : oneOf(toolInputs);
  const parts = pieces(chance(20) ? input.slice(0, pick(input.length)) : input);
  const own = (): unknown[] => {
    switch (kind) {
      case 'text': return many(pick(4), () => chance(75) ? { type: 'text_delta', ...some({ text: [95, word] }) } : { type: 'citations_delta', citation: { type: 'page_location', cited_text: word() } });
      case 'tool_use': case 'server_tool_use': return chance(20) ? [] : parts.map(partial_json => ({ type: 'input_json_delta', partial_json }));
      case 'thinking': return [...many(pick(4), () => ({ type: 'thinking_delta', thinking: word() })), ...chance(60) ? [{ type: 'signature_delta', signature: 'sig' }] : []];
      case 'compaction': return [{ type: 'compaction_delta', content: 'sum', ...some({ encrypted_content: [50, () => oneOf(['enc', null])] }) }];
      default: return [];
    }
  };
  const stray = () => oneOf<unknown>([{ type: 'text_delta', text: 'x' }, { type: 'input_json_delta', partial_json: '{' }, { type: 'thinking_delta', thinking: 'x' }, { type: 'signature_delta', signature: 's' }, { type: 'citations_delta', citation: {} }, { type: 'compaction_delta', content: 'x' }, { type: 'vendor_delta' }]);
  const deltas = [...own(), ...chance(15) ? [stray()] : []];
  return [
    ...chance(97) ? [{ type: 'content_block_start', index, content_block: { ...block, ...unknown } }] : [],
    ...deltas.map(delta => ({ type: 'content_block_delta', index, delta })),
    ...chance(85) ? [{ type: 'content_block_stop', index }] : [],
  ];
};
const messagesStart = () => ({
  type: 'message_start',
  message: {
    id: 'msg_1', type: 'message', role: 'assistant', content: [], model: 'claude', stop_reason: null, stop_sequence: null, usage: usage(),
    ...some({ stop_details: [50, () => null], container: [30, () => oneOf<unknown>([null, { id: 'c' }])], diagnostics: [20, extra], context_management: [20, () => ({ applied_edits: [] })], vendor: [20, extra] }),
  },
});
const messagesDelta = () => ({
  type: 'message_delta',
  delta: some({ stop_reason: [80, () => oneOf(['end_turn', 'tool_use', 'refusal', null])], stop_details: [40, () => oneOf<unknown>([null, { type: 'refusal', category: 'c' }])], stop_sequence: [60, () => oneOf([null, 'STOP'])], container: [20, () => null] }),
  ...some({ usage: [85, () => usage(chance(50))] }),
});
const messagesStream = (): unknown[] => [
  ...chance(95) ? [messagesStart()] : [],
  ...many(pick(4), index => messagesBlock(chance(90) ? index : index + 2)).flat(),
  ...chance(20) ? [{ type: 'ping' }] : [],
  ...chance(10) ? [oneOf<unknown>([{ type: 'error', error: { type: 'overloaded_error', message: 'busy' } }, { type: 'error', error: 'odd' }, { type: 'vendor_event', index: 0 }])] : [],
  ...many(1 + pick(2), messagesDelta),
  ...chance(90) ? [{ type: 'message_stop' }] : [],
];

// ---- OpenAI Responses.

const outputText = () => ({ type: 'output_text', text: word(), ...some({ annotations: [70, () => []], logprobs: [30, () => []], parsed: [20, () => ({ a: 1 })], id: [10, () => 'p'] }) });
const outputItem = (index = 0): Record<string, unknown> => {
  const kind = oneOf(['message', 'message', 'message', 'reasoning', 'function_call', 'function_call', 'custom_tool_call', 'web_search_call', 'image_generation_call', 'shell_call_output', 'computer_call_output', 'custom_tool_call_output', 'compaction', 'vendor_item']);
  const common = { type: kind, ...some({ id: [97, () => `${kind}_${index}`], created_by: [15, () => 'x'], status: [70, () => oneOf(['completed', 'completed', 'in_progress', 'incomplete', 'failed'])], vendor: [10, extra] }) };
  switch (kind) {
    case 'message': return { ...common, role: 'assistant', content: many(pick(3), () => chance(75) ? outputText() : { type: 'refusal', refusal: word(), ...some({ parsed: [30, () => null] }) }) };
    case 'reasoning': return { ...common, summary: many(pick(3), () => ({ type: 'summary_text', text: word() })), ...some({ encrypted_content: [50, () => 'enc'] }) };
    case 'function_call': return { ...common, call_id: 'c', name: 'f', arguments: oneOf(['', '{"a":1}']), ...some({ parsed_arguments: [30, () => null], namespace: [20, () => null] }) };
    case 'custom_tool_call': return { ...common, call_id: 'c', name: 'f', input: word() };
    case 'web_search_call': return { ...common, ...some({ action: [70, () => ({ type: 'search', query: 'q' })], results: [30, () => []] }) };
    case 'image_generation_call': return { ...common, result: 'aW1n' };
    case 'shell_call_output': return { ...common, output: many(pick(3), () => ({ stdout: 'x', ...some({ created_by: [50, () => 'y'] }) })) };
    case 'custom_tool_call_output': return { ...common, call_id: 'c', output: 'o' };
    default: return { ...common, data: index };
  }
};
const resultOf = (status: string | undefined) => ({
  id: 'resp_1', object: 'response', ...some({ created_at: [80, () => 5], error: [50, () => null], incomplete_details: [50, () => oneOf<unknown>([null, { reason: 'max_output_tokens' }])] }), ...status === undefined ? {} : { status },
  model: 'gpt', output: many(pick(4), outputItem), ...some({ usage: [60, () => ({ input_tokens: 1 })], vendor: [20, extra] }),
});
const items = many(200, index => outputItem(index)).map(item => ({
  item, input: responses.toOpenAIResponsesInputItem(copy(item)), assistant: responses.isOpenAIResponsesAssistantInputItem(item), boundary: responses.isOpenAIResponsesOutputBoundaryItem(item),
  webSearch: responses.webSearchCallLifecycleEvents(item, 3), image: responses.imageGenerationCallLifecycleEvents(item, 3),
}));
const itemTypes = [
  { type: 'message', role: 'user' }, { type: 'message', role: 'assistant' }, { type: 'message' }, { type: 'function_call_output' }, { type: 'item_reference' }, {},
  ...['reasoning', 'function_call', 'custom_tool_call', 'web_search_call', 'file_search_call', 'computer_call', 'tool_search_call', 'program', 'agent_message', 'multi_agent_call', 'image_generation_call', 'code_interpreter_call', 'local_shell_call', 'shell_call', 'apply_patch_call', 'mcp_call', 'mcp_list_tools', 'mcp_approval_request', 'mcp_approval_response', 'compaction', 'compaction_summary', 'context_compaction', 'compaction_trigger'].map(type => ({ type })),
].map(item => ({ item, assistant: responses.isOpenAIResponsesAssistantInputItem(item), boundary: responses.isOpenAIResponsesOutputBoundaryItem(item) }));
const eventsOf = (frames: any[]) => frames.map(frame => frame.event);
const expansions = many(150, () => resultOf(oneOf(['completed', 'completed', 'completed', 'completed', 'failed', 'incomplete', 'queued', 'in_progress', 'cancelled', undefined, 'odd']))).map(response => ({
  response, ...attempt(() => eventsOf(responses.openaiResponsesResultToEvents(response))), compaction: eventsOf(responses.openaiResponsesCompactionToEvents(response)),
}));

const numbered = (event: Record<string, unknown>, numbers: 'none' | 'all' | 'some', index: number) => numbers === 'none' || numbers === 'some' && chance(50) ? event : { ...event, sequence_number: index + (chance(10) ? 5 : 0) };
const responsesStream = (): Array<{ event?: string; data: unknown }> => {
  const response = resultOf(oneOf(['completed', 'completed', 'completed', 'failed', 'incomplete', 'in_progress']));
  const terminal = { type: `response.${response.status === 'in_progress' ? 'completed' : response.status}`, ...chance(97) ? { response } : {} };
  const fast = chance(45);
  const events: Record<string, unknown>[] = [
    ...chance(20) ? [{ type: 'response.queued', response: { id: 'resp_1' } }] : [],
    ...chance(80) ? [{ type: 'response.created', response: { id: 'resp_1' } }] : [],
    ...chance(60) ? [{ type: 'response.in_progress', response: { id: 'resp_1' } }] : [],
    ...chance(15) ? [{ type: 'ping' }] : [],
    ...fast ? [] : response.output.flatMap((item, index) => [{ type: 'response.output_item.added', output_index: index, item: {} }, ...chance(50) ? [{ type: 'response.output_text.delta', output_index: index, delta: word() }] : [], ...chance(20) ? [{ type: 'response.in_progress', response: {} }] : [], { type: 'response.output_item.done', output_index: index, item }]),
    ...chance(12) ? [oneOf<Record<string, unknown>>([{ type: 'error', message: 'boom', code: null }, { type: 'error', error: { message: 'nested', type: 't' } }, { type: 'error', code: 'odd' }])] : [],
    ...chance(8) ? [oneOf<Record<string, unknown>>([{ type: 'vendor.event' }, { odd: true }, { type: '' }, { type: null, x: 1 }])] : [],
    ...chance(92) ? [terminal] : [],
    ...chance(15) ? [{ type: 'response.output_text.delta', delta: 'late' }] : [],
  ];
  const numbers = oneOf(['none', 'none', 'all', 'all', 'some'] as const);
  return events.map((event, index) => {
    const data = numbered(event, numbers, index);
    const { type, ...untyped } = data;
    if (typeof type === 'string' && chance(10)) return { event: type, data: untyped };
    return { data, ...chance(50) && typeof type === 'string' ? { event: type } : chance(10) ? { event: '' } : {} };
  });
};

// ---- Streams of both.

const oddFrames = [{ type: 'sse', data: 'nope' }, { type: 'sse', data: '[1]', event: 'named' }, { type: 'sse', data: ' [DONE]' }, { type: 'sse', data: '' }, { type: 'sse-raw', data: '{"error":{}}' }];
const streams: unknown[] = [];
const outcomes: Record<string, number> = {};
const runStream = async (name: string, frames: any[], decode: any, collect: any, toSse: any) => {
  const events: unknown[] = [];
  let error: Record<string, unknown> | null = null;
  for await (const item of decode(iterate(frames.map(frame => common.streamOk(frame))))) {
    if (!item.ok) {
      error = { kind: item.error.kind, message: item.error.message, raw: item.error.raw };
      break;
    }
    events.push(item.value);
  }
  const input = copy(events);
  const protocolFrames = [...events.map(event => common.eventFrame(event)), common.doneFrame()];
  const sse = protocolFrames.map(frame => plainFrame(toSse(frame)));
  let collected;
  try {
    // As text, since a tool's input keeps the source of its numbers.
    collected = { value: JSON.stringify(await collect(iterate(protocolFrames))) ?? 'undefined' };
  } catch (failure) {
    collected = describe(failure);
  }
  // Where TypeScript reads a response that is not there, Rust reports it.
  if (name === 'openai-responses' && (collected.value === 'undefined' || collected.error?.startsWith('Cannot read properties of'))) {
    collected = { error: 'OpenAI Responses stream ended with an event that carries no response.' };
  }
  streams.push({ protocol: name, frames, events: input, error, sse, collected });
  const outcome = `${name} ${error ? error.kind : 'error' in collected ? 'collect error' : 'result'}`;
  outcomes[outcome] = (outcomes[outcome] ?? 0) + 1;
};
for (let round = 0; round < 220; round++) {
  const frames: any[] = messagesStream().map(event => ({ type: 'sse', data: JSON.stringify(event), ...chance(70) ? { event: (event as { type: string }).type } : {} }));
  if (chance(8)) frames.splice(pick(frames.length + 1), 0, oneOf(oddFrames));
  await runStream('anthropic-messages', frames, messages.decodeAnthropicMessagesStream, messages.collectAnthropicMessagesProtocolEventsToResult, messages.anthropicMessagesProtocolFrameToSSEFrame);
}
for (let round = 0; round < 220; round++) {
  const frames: any[] = responsesStream().map(({ event, data }) => ({ type: 'sse', data: JSON.stringify(data), ...event === undefined ? {} : { event } }));
  if (chance(8)) frames.splice(pick(frames.length + 1), 0, oneOf(oddFrames));
  await runStream('openai-responses', frames, responses.decodeOpenAIResponsesStream, responses.collectOpenAIResponsesProtocolEventsToResult, responses.openaiResponsesProtocolFrameToSSEFrame);
}

// ---- Requests.

const breakpoint = () => some({ prompt_cache_breakpoint: [30, () => oneOf<unknown>([null, { mode: 'explicit' }, { mode: 5 }, {}, 'x'])] });
const inputPart = () => oneOf<() => unknown>([
  () => ({ type: 'input_text', text: 'a', ...breakpoint() }), () => ({ type: 'output_text', text: 'a' }), () => ({ type: 'input_text', text: 5 }), () => ({ type: 'input_text' }), () => ({ type: 'input_audio', audio_url: 5 }), () => ({ type: 'input_audio', file_id: 5 }), () => ({ type: 'odd', text: 'a' }), () => ({ type: 'input_image', image_url: 'u', ...breakpoint() }), () => ({ type: 'input_image', file_id: 'f' }), () => ({ type: 'input_image' }),
  () => ({ type: 'input_file' }), () => ({ type: 'input_audio', audio_url: 'u' }), () => ({ type: 'input_audio', file_id: 'f' }), () => ({ type: 'input_audio', file_id: 'f', audio_url: 'u' }), () => ({ type: 'input_audio' }), () => ({ type: 'refusal', refusal: 'x' }), () => 'text', () => null, () => ({}),
])();
const goodPart = () => oneOf<unknown>([{ type: 'input_text', text: 'a' }, { type: 'input_image', image_url: 'u' }, { type: 'input_file', file_id: 'f' }]);
const requestItem = () => oneOf<() => unknown>([
  () => ({ role: oneOf(['user', 'assistant', 'system', 'developer']), content: 'hi', ...some({ phase: [30, () => oneOf<unknown>([null, 'commentary', 5])] }) }), () => ({ role: 'user', content: many(1 + pick(2), chance(70) ? goodPart : inputPart) }), () => ({ role: 'user', content: many(1 + pick(2), inputPart) }), () => ({ type: 'message', role: 'user', content: 'hi' }),
  () => ({ type: 'function_call_output', call_id: 'c', output: 'o' }), () => ({ type: 'web_search_call', ...some({ results: [30, () => null] }) }), () => ({ type: null, x: 1 }), () => ({ type: 'item_reference', id: 'x' }),
  () => oneOf<unknown>([{}, { role: 'tool', content: 'x' }, { role: 'user' }, null, 'x', 5, [], { role: 'user', content: {} }]),
])();
const functionTool = (name: string) => ({ type: 'function', name, parameters: {} });
const namespaceTool = () => ({ type: 'namespace', name: oneOf(['ns', 'files']), ...some({ description: [85, () => oneOf(['', '', 'd'])] }), tools: [functionTool('inner')] });
const tool = () => oneOf<() => unknown>([() => functionTool('f'), namespaceTool, namespaceTool, () => ({ type: 'web_search' })])();
const requests = many(420, () => ({
  ...some({ model: [95, () => oneOf<unknown>(['gpt', 'gpt', 'gpt', 'gpt', 'gpt', 'gpt', '', 5])], instructions: [40, () => 'be nice'], stream: [40, () => true], stream_options: [20, () => ({})], background: [20, () => false], store: [30, () => false], previous_response_id: [20, () => 'resp_0'] }),
  ...some({ input: [96, () => oneOf<unknown>(['hi', 'hi', many(pick(4), requestItem), [requestItem()], [requestItem()], [requestItem()], [requestItem()], [requestItem()], null, 5])] }),
  ...some({ tool_choice: [40, () => oneOf<unknown>(['auto', { type: 'function', name: 'f' }, { type: 'function', name: 'f', namespace: 'n' }, { type: 'custom', name: 'f', namespace: null }, { type: 'allowed_tools', tools: [{ type: 'function', name: 'f' }] }, { type: 'allowed_tools', tools: [{ type: 'mcp' }, { type: 'function', namespace: 'n' }] }, { type: 'mcp', namespace: 'x' }, { type: 'other', tools: [{ type: 'function', namespace: 'n' }] }, null])], prompt_cache_key: [20, () => 'k'], prompt_cache_options: [10, () => ({})], prompt_cache_retention: [10, () => null], service_tier: [20, () => 'flex'], temperature: [20, () => 1] }),
}));
const canonicalized = [...[null, 'x', 5, [], {}].map(value => value as unknown), ...requests].map(value => {
  const input = copy(value);
  const result = responses.canonicalizeOpenAIResponsesPayload(value);
  return { value: input, result, ...'payload' in result ? { compact: responses.toCompactPayloadShape(result.payload), websocket: responses.buildOpenAIResponsesWebSocketBody(result.payload, 'served') } : {} };
});
const toolPayloads = many(80, () => ({
  model: 'x', input: many(pick(4), () => oneOf<() => unknown>([() => ({ type: 'additional_tools', tools: many(pick(3), tool) }), () => ({ type: 'tool_search_output', id: 't', tools: many(pick(3), tool) }), () => ({ type: 'message', role: 'user', content: 'x', tools: [namespaceTool()] })])()),
  ...some({ tools: [80, () => many(pick(4), tool)], other: [30, extra] }),
})).map(payload => ({ payload: copy(payload), entries: responses.collectOpenAIResponsesToolEntries(payload), filled: responses.fillEmptyNamespaceDescriptions(payload) }));

// ---- Fingerprints of histories, under a hash whose checkpoints are the bytes
// themselves. FNV-1a makes a short text of them.

const fnv1a = (bytes: Uint8Array) => {
  let hash = 0xcbf29ce484222325n;
  for (const byte of bytes) hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
  return hash.toString(16);
};
const hasher = {
  create(initial: Uint8Array = new Uint8Array()) {
    let bytes = [...initial];
    const write = (more: Uint8Array) => { for (const byte of more) bytes.push(byte); };
    return { writeBytes: write, writeUtf8: (text: string) => write(new TextEncoder().encode(text)), writeBlob: () => { throw new Error('nothing is spilled'); }, writeCheckpoint: write, checkpoint: () => Uint8Array.from(bytes), finalize: () => fnv1a(Uint8Array.from(bytes)) };
  },
  finalize: fnv1a,
};
const historyText = () => oneOf(['', 'a', 'bc', '\u00e9', '\ud83d', '\ude00', '\u{1f600}']);
const historyPart = () => {
  const type = oneOf(['input_text', 'input_text', 'output_text', 'output_text', 'refusal', 'input_image', 'vendor']);
  const content = type === 'refusal' ? { refusal: historyText() } : type === 'input_image' ? some({ image_url: [90, () => 'u'], detail: [70, () => oneOf(['auto', null, 'high'])] }) : { text: historyText() };
  if (chance(4)) return oneOf<unknown>(['plain', null, 5, { type, text: 5 }]);
  return { type, ...content, ...some({ id: [10, () => 'x'], status: [10, () => oneOf(['completed', 'incomplete'])], annotations: [15, () => []], logprobs: [10, () => []], parsed: [10, () => 1], prompt_cache_breakpoint: [8, () => ({ mode: 'explicit' })], created_at: [4, () => 1], created_by: [4, () => 'u'], incomplete_details: [4, () => null] }) };
};
const envelope = () => some({ id: [40, () => `i${pick(9)}`], status: [40, () => oneOf(['completed', 'completed', 'in_progress'])], created_at: [8, () => 1], created_by: [8, () => 'u'], incomplete_details: [8, () => null] });
const historyItem = (): Record<string, unknown> => {
  const type = oneOf(['message', 'message', 'message', 'message', 'message', 'message', 'reasoning', 'function_call', 'function_call_output', 'custom_tool_call', 'custom_tool_call_output', 'web_search_call', 'file_search_call', 'code_interpreter_call', 'shell_call_output', 'item_reference', 'vendor']);
  const caller = () => some({ caller: [25, () => oneOf<unknown>([null, { type: 'program' }])], namespace: [25, () => oneOf([null, 'ns'])], results: [20, () => oneOf<unknown>([null, []])], outputs: [20, () => oneOf<unknown>([null, []])], phase: [15, () => 'commentary'] });
  const base = { ...envelope(), type };
  switch (type) {
    case 'message': return { ...base, role: oneOf(['assistant', 'assistant', 'assistant', 'user', 'system']), content: chance(35) ? historyText() : chance(95) ? many(pick(4), historyPart) : oneOf<unknown>([null, 5]), ...some({ phase: [20, () => 'final'], zz: [8, () => oneOf([1, 2])], author: [8, () => 'x'], '\u00fc': [4, () => 1], pp: [4, () => ({ b: 1, a: 2 })] }) };
    case 'function_call': return { ...base, ...caller(), call_id: 'c', name: 'f', arguments: oneOf(['{"b":1,"a":[1.0,1e2]}', '{ "a": [1, 100], "b": 1 }', '{"b":', '', '"x"', '12345678901234567890', '-0', 'null']), ...some({ parsed_arguments: [20, () => ({})] }) };
    case 'function_call_output': case 'custom_tool_call_output': return { ...base, ...caller(), call_id: 'c', output: chance(40) ? historyText() : many(pick(4), historyPart) };
    case 'shell_call_output': return { ...base, output: chance(80) ? many(pick(3), () => oneOf<unknown>([{ stdout: 'x', created_by: 'y' }, { stdout: 'x', id: 'i' }, 'x'])) : 'x' };
    default: return { ...base, ...caller(), arguments: '{"a":1.0}', output: [{ type: 'input_text', text: '' }], content: [{ type: 'input_text', text: '' }] };
  }
};
const withHoles = (item: Record<string, unknown>) => {
  if (chance(4)) delete item.type;
  if (chance(4)) delete item.role;
  return item;
};
const histories = many(340, () => many(1 + pick(6), () => withHoles(historyItem()))).map(history => {
  const cursor = responses.createOpenAIResponsesCanonicalHistoryCursor(hasher, responses.createOpenAIResponsesCanonicalHistoryState(new TextEncoder().encode('seed')));
  const hashes = [];
  for (const item of history) {
    cursor.feed(item);
    hashes.push(responses.finalizeOpenAIResponsesCanonicalHistory(hasher, cursor.state()));
  }
  return { history, hashes };
});

const out = {
  betaHeaders, promptTooLong: new TextDecoder().decode(messages.buildPromptTooLongBody()), errorValues, createdUsage: messages.createAnthropicMessagesUsage(1, 2), usages, splits, webSearchErrorCodes: messages.ANTHROPIC_MESSAGES_WEB_SEARCH_ERROR_CODES, fallbackMaxTokens: messages.ANTHROPIC_MESSAGES_FALLBACK_MAX_TOKENS,
  items, itemTypes, expansions, canonicalized, toolPayloads, webSearchTypes: responses.WEB_SEARCH_HOSTED_TYPE_NAMES, histories, streams,
};
writeFileSync(join(repoRoot, 'crates/libs/protocols/tests/agent-protocols.generated.json'), `${JSON.stringify(out)}\n`);
console.log(outcomes, 'canonical', canonicalized.filter(entry => 'compact' in entry).length, 'of', canonicalized.length, 'bytes', Buffer.byteLength(JSON.stringify(out)), 'distinct hashes', new Set(histories.flatMap(entry => entry.hashes)).size);
