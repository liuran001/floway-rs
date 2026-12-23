// Measures translating long responses and conversations in the TypeScript
// server, from the text of each frame to the text of each event. Writes the
// inputs to <dir>, where the Rust side reads them:
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs bench/micro/translate.mts <dir>
//   cargo run --release -p floway-translate --example translate_speed -- <dir>

import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const directory = process.argv[2]!;
mkdirSync(directory, { recursive: true });
const ts = (path: string) => import(pathToFileURL(join(process.env.FLOWAY_TS_DIR!, 'libs', path)).href);
const { composeTranslation } = await ts('translate/src/composition/index.ts');
const { parseJSONWithRawNumbers } = await ts('json/shared/src/json.ts');

const side = async (file: string, name: string) => {
  const [source, target] = await Promise.all(['as-source', 'as-target'].map(side => ts(`translate/src/protocols/${file}/${side}.ts`)));
  return { source: source[`${name}SourceProtocol`], target: target[`${name}TargetProtocol`] };
};
const protocols = {
  anthropicMessages: await side('anthropic-messages', 'anthropicMessages'),
  openaiChatCompletions: await side('openai-chat-completions', 'openaiChatCompletions'),
  openaiResponses: await side('openai-responses', 'openaiResponses'),
  geminiGenerateContent: await side('gemini-generate-content', 'geminiGenerateContent'),
};

const DELTAS = Number(process.env.DELTAS ?? 5_000);
const words = ['The ', 'quick ', 'brown ', '狐狸 ', 'jumps ', 'over\n'];
const deltas = Array.from({ length: DELTAS }, (_, index) => words[index % words.length]!);
const full = deltas.join('');
const args = JSON.stringify({ path: 'src/a.ts', content: full.slice(0, 4_000) });
const cuts = (text: string, size: number) => Array.from({ length: Math.ceil(text.length / size) }, (_, index) => text.slice(index * size, (index + 1) * size));

const streams = {
  openaiChatCompletions: () => {
    const chunk = (delta: unknown, finish_reason: unknown = null, more = {}) => ({ id: 'c', object: 'chat.completion.chunk', created: 1, model: 'm', choices: [{ index: 0, delta, finish_reason }], ...more });
    return [
      chunk({ role: 'assistant', content: '' }), ...deltas.map(content => chunk({ content })),
      chunk({ tool_calls: [{ index: 0, id: 'call', type: 'function', function: { name: 'f', arguments: '' } }] }), ...cuts(args, 8).map(piece => chunk({ tool_calls: [{ index: 0, function: { arguments: piece } }] })),
      chunk({}, 'tool_calls'), { ...chunk({}), choices: [], usage: { prompt_tokens: 9, completion_tokens: 9, total_tokens: 18 } }, null,
    ];
  },
  anthropicMessages: () => [
    { type: 'message_start', message: { id: 'm', type: 'message', role: 'assistant', model: 'm', content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 9, output_tokens: 1 } } },
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } }, ...deltas.map(text => ({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })), { type: 'content_block_stop', index: 0 },
    { type: 'content_block_start', index: 1, content_block: { type: 'tool_use', id: 'call', name: 'f', input: {} } }, ...cuts(args, 8).map(partial_json => ({ type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json } })), { type: 'content_block_stop', index: 1 },
    { type: 'message_delta', delta: { stop_reason: 'tool_use', stop_sequence: null }, usage: { output_tokens: 9 } }, { type: 'message_stop' },
  ],
  geminiGenerateContent: () => {
    const event = (parts: unknown[], more = {}) => ({ candidates: [{ content: { role: 'model', parts }, index: 0, ...more }], modelVersion: 'm', responseId: 'r', usageMetadata: { promptTokenCount: 9, candidatesTokenCount: 9, totalTokenCount: 18 } });
    return [...deltas.map(text => event([{ text }])), event([{ functionCall: { name: 'f', args: JSON.parse(args) } }], { finishReason: 'STOP' })];
  },
};

const pairs = [
  ['anthropicMessages', 'openaiChatCompletions'], ['openaiResponses', 'openaiChatCompletions'], ['openaiChatCompletions', 'anthropicMessages'],
  ['openaiResponses', 'anthropicMessages'], ['anthropicMessages', 'geminiGenerateContent'],
] as const;
const TURNS = 400;
const tool = { type: 'object', properties: { path: { type: 'string' }, content: { type: 'string' } } };
const turnText = full.slice(0, 2_500);
const requests: Record<string, any> = {
  anthropicMessages: { model: 'm', stream: true, max_tokens: 100, tools: [{ name: 'f', input_schema: tool }], messages: Array.from({ length: TURNS }, (_, turn) => [
    { role: 'user', content: turn === 0 ? turnText : [{ type: 'tool_result', tool_use_id: `c${turn - 1}`, content: turnText }] },
    { role: 'assistant', content: [{ type: 'text', text: turnText }, { type: 'tool_use', id: `c${turn}`, name: 'f', input: { path: 'a', content: turnText } }] },
  ]).flat() },
  openaiChatCompletions: { model: 'm', stream: true, tools: [{ type: 'function', function: { name: 'f', parameters: tool } }], messages: Array.from({ length: TURNS }, (_, turn) => [
    turn === 0 ? { role: 'user', content: turnText } : { role: 'tool', tool_call_id: `c${turn - 1}`, content: turnText },
    { role: 'assistant', content: turnText, tool_calls: [{ id: `c${turn}`, type: 'function', function: { name: 'f', arguments: JSON.stringify({ path: 'a', content: turnText }) } }] },
  ]).flat() },
  openaiResponses: { model: 'm', stream: true, tools: [{ type: 'function', name: 'f', parameters: tool }], input: Array.from({ length: TURNS }, (_, turn) => [
    turn === 0 ? { type: 'message', role: 'user', content: turnText } : { type: 'function_call_output', call_id: `c${turn - 1}`, output: turnText },
    { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: turnText }] },
    { type: 'function_call', call_id: `c${turn}`, name: 'f', arguments: JSON.stringify({ path: 'a', content: turnText }) },
  ]).flat() },
};
for (const [name, make] of Object.entries(streams)) writeFileSync(join(directory, `stream-${name}.jsonl`), make().map(event => JSON.stringify(event)).join('\n'));
for (const [name, request] of Object.entries(requests)) writeFileSync(join(directory, `request-${name}.json`), JSON.stringify(request));

const sidecarCodec = { encode: async (sidecar: unknown) => `sidecar:${JSON.stringify(sidecar, (_, value) => value instanceof Uint8Array ? Buffer.from(value).toString('hex') : value)}`, decode: async () => undefined };
const ROUNDS = 40;
/** The median, in milliseconds, once the engine has warmed up. */
const measure = async (run: () => Promise<number>) => {
  const times: number[] = [];
  let size = 0;
  for (let round = 0; round < ROUNDS; round++) {
    const start = performance.now();
    size = await run();
    if (round >= ROUNDS / 4) times.push(performance.now() - start);
  }
  times.sort((a, b) => a - b);
  return { ms: times[times.length >> 1]!, size };
};
for (const [source, target] of pairs) {
  const translate = composeTranslation(protocols[source].source, protocols[target].target);
  const requestText = JSON.stringify(requests[source]);
  const request = await measure(async () => {
    const trip = await translate(parseJSONWithRawNumbers(requestText), { sidecarCodec });
    return JSON.stringify(trip.target).length;
  });
  const trip = await translate({ ...requests[source], ...source === 'openaiResponses' ? { input: [] } : { messages: [{ role: 'user', content: 'hi' }] } }, { sidecarCodec });
  const frames = streams[target]().map(event => JSON.stringify(event));
  const response = await measure(async () => {
    async function* upstream() { for (const text of frames) yield text === 'null' ? { type: 'done' } : { type: 'event', event: parseJSONWithRawNumbers(text) }; }
    let written = 0;
    for await (const frame of trip.events(upstream())) if (frame.type === 'event') written += JSON.stringify(frame.event).length;
    return written;
  });
  console.log(`${source} <- ${target}: request ${request.ms.toFixed(2)} ms (${request.size}), response ${response.ms.toFixed(2)} ms (${response.size})`);
}
