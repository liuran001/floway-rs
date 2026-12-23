// Generates crates/libs/translate/tests/lowering.generated.json: requests that
// `libs/translate/src/lowering` states in terms every upstream of the protocol
// knows, and the answers it restores.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/lowering.mts [cases per kind] [seed] [file]
//
// The Rust test reads the file FLOWAY_LOWERING_VECTORS names instead, if any.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chat } from './translate/chat.mts';
import { type Tool, chance, many, oneOf, pick, prose, realize, reseed, some } from './translate/random.mts';
import { responses } from './translate/responses.mts';
import { describe, parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const { lowerOpenAIChatCompletionsCustomTools, lowerOpenAIResponsesAgentMessages, lowerOpenAIResponsesCustomTools, lowerOpenAIResponsesStandaloneToolOutputs } = await ts('translate/src/lowering/index.ts');
const count = Number(process.argv[2] ?? 30);
reseed(Number(process.argv[3] ?? 43));
const copy = (value: unknown): any => parseJSONWithRawNumbers(JSON.stringify(value));

/** Whether a function came of a custom tool. */
const isWrapped = (fn: any) => fn.parameters?.required?.[0] === 'input';
const isWrappedCall = (args: unknown) => typeof args === 'string' && args.startsWith('{"input"');
const FORMATS = { chat: (syntax: string) => ({ type: 'grammar', grammar: { definition: 'start: "a"', syntax } }), responses: (syntax: string) => ({ type: 'grammar', definition: 'start: "a"', syntax }) };
const format = (make: (syntax: string) => unknown) => some({ description: [50, prose], format: [50, () => oneOf<unknown>([{ type: 'text' }, make(''), make('lark'), make('ebnf'), ...chance(8) ? [null, 'text', { type: 'grammar' }] : []])] });

const chatPayload = () => {
  const payload = chat.payload();
  if (chance(5)) return payload;
  payload.tools = (payload.tools ?? []).map((tool: any) => tool.type === 'function' && chance(35) ? { type: 'custom', custom: { name: tool.function.name, ...format(FORMATS.chat) } } : tool);
  if (chance(10)) payload.functions = [{ name: 'patch' }];
  const selector = () => oneOf<any>([...['patch', 'f', 'f', 'get_weather'].map(name => ({ type: 'custom', custom: { name }, ...chance(20) ? { more: 1 } : {} })), { type: 'function', function: { name: 'f' } }, { type: 'custom', custom: null }, 'odd']);
  if (chance(40)) payload.tool_choice = chance(50) ? selector() : { type: 'allowed_tools', more: true, allowed_tools: { tools: many(pick(3), selector), mode: 'auto' } };
  for (const message of payload.messages) for (const call of message.tool_calls ?? []) if (chance(15)) call.more = { a: 1 };
  return payload;
};
const chatTools = (payload: any): Tool[] => [
  ...(payload.tools ?? []).filter((tool: any) => tool.type === 'function').map(({ function: fn }: any) => ({ name: fn.name, kind: isWrapped(fn) ? 'wrapped' : 'function' })),
  ...payload.messages.flatMap((message: any) => message.tool_calls ?? []).filter((call: any) => isWrappedCall(call.function?.arguments)).map((call: any) => ({ name: call.function.name, kind: 'wrapped' })),
  ...chance(5) ? [{ name: 'patch', kind: 'custom' }] : [],
];
const chatStream = (payload: any): any[] => {
  const stream = chat.stream(payload, chatTools(payload), 'anthropicMessages').filter(frame => frame.type !== 'done').map(frame => frame.event);
  for (const event of stream) for (const choice of event.choices ?? []) {
    for (const call of choice.delta?.tool_calls ?? []) {
      if (chance(8)) call.extra_content = { signature: 'opaque' };
      if (chance(4)) call.function = { ...call.function, arguments: null };
    }
    if (choice.finish_reason !== null && chance(10)) choice.delta = oneOf<any>([undefined, null, { content: 'last' }, { content: null }]);
    if (choice.finish_reason !== null && chance(15)) choice.logprobs = null;
    if (choice.finish_reason !== null && chance(5)) choice.finish_reason = '';
  }
  // Some upstreams end a call and the answer at once.
  if (chance(20)) for (const event of stream) for (const choice of event.choices ?? []) if (choice.delta?.tool_calls && chance(50)) choice.finish_reason = 'tool_calls';
  if (chance(5)) stream.splice(pick(stream.length), 0, { error: { message: 'broken' } });
  return stream;
};

const responsesPayload = () => {
  const payload = responses.payload();
  if (chance(5)) return payload;
  const change = (tools: any[]): any[] => tools.map(tool => tool.type === 'namespace' ? { ...tool, tools: change(tool.tools) }
    : tool.type === 'function' && chance(35) ? { type: 'custom', name: tool.name, ...format(FORMATS.responses), ...chance(10) ? { defer_loading: true } : {} } : tool);
  if (payload.tools) payload.tools = change(payload.tools);
  for (const item of payload.input) {
    if (item.tools) item.tools = change(item.tools);
    if (item.type.endsWith('_call') && chance(15)) item.namespace = 'mcp__files';
  }
  const names = ['patch', 'f', 'f', 'get_weather', 'mcp__files.f', 'mcp__files__read', 'mcp__files__write', 'other.f', 'other.g'];
  const selector = () => chance(90) ? { type: chance(80) ? 'custom' : 'function', name: oneOf(names), ...chance(20) ? { more: 1 } : {} } : oneOf<any>([{ type: 'custom' }, 'odd', { type: 'mcp' }]);
  if (chance(40)) payload.tool_choice = chance(50) ? selector() : { type: 'allowed_tools', tools: many(pick(3), selector), mode: 'auto' };
  return payload;
};
const responsesTools = (payload: any): Tool[] => {
  const declared = (tools: any[], namespace?: string): Tool[] => tools.flatMap(tool => tool.type === 'namespace' ? declared(tool.tools, tool.name) : tool.type !== 'function' ? [] : [
    { kind: isWrapped(tool) ? 'wrapped' : 'function', ...namespace === undefined ? { name: tool.name } : chance(60) ? { name: tool.name, namespace } : { name: `${namespace}${oneOf(['.', '__'])}${tool.name}` } } as Tool]);
  return [
    ...declared([...payload.tools ?? [], ...payload.input.flatMap((item: any) => item.tools ?? [])]),
    ...payload.input.filter((item: any) => isWrappedCall(item.arguments)).map((item: any) => ({ name: item.name, kind: 'wrapped', ...item.namespace === undefined ? {} : { namespace: item.namespace } })),
    ...chance(5) ? [{ name: 'patch', kind: 'custom' } as Tool] : [],
  ];
};
const responsesStream = (payload: any): any[] => {
  const stream = responses.stream(payload, responsesTools(payload), 'anthropicMessages').filter(frame => frame.type !== 'done').map(frame => frame.event);
  const isNumbered = chance(50);
  const starts = chance(80) ? 0 : pick(stream.length);
  const ids = stream.flatMap(event => event.item?.id ?? []);
  if (chance(15) && ids.length > 0) stream.splice(pick(stream.length), 0, { type: 'response.output_item.interrupted', item_id: oneOf(ids), output_index: pick(3) });
  if (chance(10)) stream.splice(pick(stream.length), 0, { type: 'response.output_item.done', output_index: 9, item: { type: 'tool_search_output', id: 'ts', tools: payload.tools ?? [] } });
  const echo = some({ tools: [70, () => chance(90) ? payload.tools ?? [] : null], tool_choice: [70, () => payload.tool_choice ?? 'auto'] });
  const renamed = chance(10) ? oneOf(['ctc_', 'fc_', '']) : undefined;
  return stream.map((event, index) => {
    const changed = copy({ ...event, ...isNumbered && index >= starts ? { sequence_number: index + 4 } : {} });
    if (changed.response && !changed.type.includes('error')) Object.assign(changed.response, copy(echo));
    if (changed.type === 'response.function_call_arguments.done' && chance(30)) changed.name = oneOf(['patch', 'f', 'f_2']);
    const rename = (item: any) => { if (item?.type === 'function_call' && renamed !== undefined) item.id = renamed + (item.id ?? '').replace('up_', renamed === '' ? '' : 'up_'); };
    rename(changed.item);
    changed.response?.output?.forEach?.(rename);
    if (typeof changed.item_id === 'string' && renamed !== undefined && changed.type.includes('function_call')) changed.item_id = renamed + changed.item_id.replace('up_', renamed === '' ? '' : 'up_');
    return changed;
  });
};

const LONG = 'x'.repeat(64);
const custom = (name: string) => ({ type: 'custom', name });
const fn = (name: string) => ({ type: 'function', name });
/** What the random ones never come to. */
const special = [
  { tools: [custom(LONG), fn(LONG), fn(`${LONG.slice(0, 62)}_2`)], input: [] },
  { tools: [custom(`${'x'.repeat(61)}\u{1f600}`), fn(`${'x'.repeat(61)}\u{1f600}`)], input: [] },
  { tools: [custom('a'), fn('a'), custom('a_2'), fn('a_3')], input: [] },
  { tools: [{ type: 'namespace', name: 'n', tools: [custom('s.t')] }, { type: 'namespace', name: 'n.s', tools: [custom('t')] }], tool_choice: custom('n.s.t'), input: [] },
  { tools: [{ type: 'namespace', name: 'n', tools: [custom('t'), fn('u')] }], tool_choice: custom('n__u'), input: [] },
  { tools: [custom('a')], tool_choice: { type: 'allowed_tools', tools: [custom('a'), custom('b'), custom('c.d')] }, input: [] },
];

type Kind = { name: string; lower: any; payload: () => any; stream?: (payload: any) => any[] };
const kinds: Kind[] = [
  { name: 'chatCustomTools', lower: lowerOpenAIChatCompletionsCustomTools, payload: chatPayload, stream: chatStream },
  { name: 'responsesCustomTools', lower: lowerOpenAIResponsesCustomTools, payload: () => special.shift() ?? responsesPayload(), stream: responsesStream },
  { name: 'agentMessages', lower: lowerOpenAIResponsesAgentMessages, payload: responses.payload },
  { name: 'standaloneToolOutputs', lower: lowerOpenAIResponsesStandaloneToolOutputs, payload: responses.payload },
];

const cases: any[] = [];
for (const { name, lower, payload: draw, stream } of kinds) {
  for (let index = 0; index < count; index++) {
    const payload = parseJSONWithRawNumbers(realize(draw()));
    const entry: any = { kind: name, payload: copy(payload) };
    cases.push(entry);
    let lowered: any;
    try {
      lowered = lower(payload);
    } catch (error) {
      entry.result = describe(error);
      continue;
    }
    // Most requests have nothing to lower.
    if (lowered.kind === 'unchanged' && chance(95)) {
      cases.pop();
      index--;
      continue;
    }
    if (lowered.kind === 'unchanged') entry.result = null;
    else if (lowered.kind === 'error') entry.result = { inputError: { message: lowered.message, param: lowered.param } };
    else entry.result = { payload: copy(lowered.payload) };
    if (lowered.kind !== 'rewritten' || stream === undefined) continue;
    entry.upstream = parseJSONWithRawNumbers(realize(stream(entry.result.payload)));
    const restorer = lowered.createStreamRestorer();
    entry.events = [];
    try {
      for (const event of copy(entry.upstream)) entry.events.push(copy(restorer.push(event)));
      entry.events.push(copy(restorer.flush()));
    } catch (error) {
      entry.failure = describe(error).error ?? 'input';
    }
  }
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/lowering.generated.json');
writeFileSync(file, `[\n${cases.map(value => JSON.stringify(value)).join(',\n')}\n]\n`);
const outcomes: Record<string, number> = {};
for (const { kind, result, failure } of cases) {
  const key = `${kind} ${result === null ? 'unchanged' : result.inputError?.message ?? result.error ?? 'lowered'} ${failure ?? ''}`.slice(0, 110);
  outcomes[key] = (outcomes[key] ?? 0) + 1;
}
console.log(Object.entries(outcomes).sort().map(([key, value]) => `${value} ${key}`).join('\n'));
