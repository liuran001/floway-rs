// Requests and responses of Gemini's generateContent.

import { PIXEL, type ProtocolCases, SCHEMAS, type Tool, chance, many, oneOf, pick, pieces, prose, raw, some, word } from './random.mts';

export const ARGUMENTS: any[] = [{ city: 'Paris' }, { a: raw('1.0'), b: ['p', 'q'] }, {}, { text: 'The quick brown fox jumps over the lazy dog, twice.', deep: { n: [1, 2, { x: null }] } }, { big: raw('12345678901234567890'), e: raw('1e400') }, null];
const text = () => ({ text: prose() });
const inlineData = () => oneOf<any>([
  { mimeType: 'image/png', data: PIXEL }, { mimeType: 'image/png', data: PIXEL }, { mimeType: 'application/pdf', data: 'JVBERi0x' },
  { mimeType: oneOf(['audio/wav', 'audio/mp3', 'video/mp4', 'image/tiff', 'text/plain']), data: 'UklGRg==' },
]);
const userPart = () => oneOf<() => unknown>([
  text, text, text, () => ({ inlineData: inlineData() }),
  ...chance(8) ? [() => ({ thoughtSignature: 'only' }), () => ({ text: prose(), thought: true })] : [],
  ...chance(4) ? [() => ({ fileData: { fileUri: 'gs://a' } }), () => ({ text: 'a', inlineData: inlineData() }), () => ({ odd: 1 }), () => ({}), () => ({ executableCode: { code: '1' } })] : [],
])();
const user = () => ({ ...chance(90) ? { role: 'user' } : chance(50) ? { role: null } : {}, ...chance(96) ? { parts: many(chance(90) ? 1 + pick(3) : 0, userPart) } : {} });

const output = () => oneOf<() => unknown>([() => ({ output: prose() }), () => ({ result: { n: raw('1.0'), list: [1, null] } }), () => ({}), () => ({ error: prose() })])();
/** What answers the calls of the model's contents. */
const results = (contents: any[]) => {
  const calls = contents.flatMap(content => content.parts ?? []).filter((part: any) => part.functionCall !== undefined);
  if (calls.length === 0) return [];
  const parts = calls.map(({ functionCall: { id, name } }: any) => ({ functionResponse: {
    ...id === undefined ? {} : { id }, name, response: output(),
    ...chance(15) ? { parts: many(pick(3), () => ({ inlineData: inlineData() })) } : {},
  } }));
  if (chance(15)) parts.reverse();
  return [{ role: oneOf(['user', 'user', 'user', 'function', 'model']), parts: chance(6) ? [...parts, text()] : parts }];
};

let calls = 0;
const modelPart = (names: readonly string[]) => oneOf<() => unknown>([
  text, text, () => ({ text: prose(), thought: true }),
  () => ({ functionCall: { ...some({ id: [60, () => chance(95) ? `call_${++calls}` : ''] }), name: oneOf(names), ...some({ args: [92, () => oneOf(ARGUMENTS)] }) }, ...some({ thoughtSignature: [40, () => 'opaque'] }) }),
  ...chance(10) ? [() => ({ thoughtSignature: 'only' })] : [],
  ...chance(2) ? [() => ({ inlineData: inlineData() }), () => ({ codeExecutionResult: { output: '1' } })] : [],
])();
const model = (names: readonly string[]) => ({ role: 'model', ...chance(97) ? { parts: many(chance(92) ? 1 + pick(4) : 0, () => modelPart(names)) } : {} });

const DIALECT = [
  { type: 'OBJECT', properties: { city: { type: 'STRING', description: 'd', maxLength: '12' } }, required: ['city'] },
  { type: 'OBJECT', nullable: true, properties: { a: { type: 'INTEGER', nullable: false }, b: { type: 'ARRAY', items: { type: 'NUMBER' }, minItems: 1, maxItems: '99999999999999999999' }, c: { type: 'BOOLEAN' } }, propertyOrdering: ['c', 'x', 'a'] },
  { type: 'OBJECT' },
  { anyOf: [{ type: 'STRING', enum: ['p'] }, { type: 'NULL' }, { type: 'ODD', minProperties: '007' }] },
];
const schemas = (native: string, json: string) => oneOf<() => unknown>([
  () => ({ [native]: oneOf(DIALECT) }), () => ({ [json]: oneOf(SCHEMAS) }), () => ({}),
  ...chance(6) ? [() => ({ [native]: DIALECT[0], [json]: SCHEMAS[0] }), () => ({ [json]: oneOf<unknown>([true, false, 'odd', null]) }), () => ({ [native]: { type: 'ARRAY', minItems: oneOf([-1, '1.5']) } }), () => ({ [native]: null })] : [],
])() as object;

const payload = () => {
  const names = ['get_weather', 'f', 'list-files'];
  const declaration = (index: number) => ({ name: names[index], ...some({ description: [60, prose] }), ...schemas('parameters', 'parametersJsonSchema') });
  const contents: any[] = [];
  for (let turn = 1 + pick(4); turn > 0; turn--) {
    if (contents.at(-1)?.role === 'model' && chance(95)) contents.push(...results(contents.slice(-1)));
    if (contents.length === 0 || chance(70)) contents.push(user());
    if (chance(15)) contents.push(user());
    if (turn > 1 || chance(20)) {
      contents.push(model(names));
      if (chance(10)) contents.push(model(names));
    }
  }
  if (chance(2)) contents.push(oneOf<any>([{ role: 'system', parts: [text()] }, { role: 'function', parts: [text()] }, { role: 'user', parts: [{ functionResponse: { name: 'nobody', response: {} } }] }]));
  const declared = many(pick(4), declaration);
  return {
    contents,
    ...some({
      systemInstruction: [40, () => ({ parts: many(pick(3), text) })],
      tools: [85, () => chance(20) ? declared.map(entry => ({ functionDeclarations: [entry] })) : [{ functionDeclarations: declared }, ...chance(2) ? [{ googleSearch: {} }] : []]],
      toolConfig: [35, () => ({ functionCallingConfig: { mode: oneOf(['AUTO', 'ANY', 'NONE', 'VALIDATED', 'ODD']), ...some({ allowedFunctionNames: [50, () => many(pick(3), () => oneOf(names))] }) } })],
      serviceTier: [20, () => oneOf(['standard', 'priority', 'flex', 'odd'])],
      generationConfig: [80, () => ({
        ...some({
          temperature: [30, () => oneOf<unknown>([0, null, raw('0.70')])], topP: [20, () => 0.9], topK: [20, () => oneOf([40, null])], stopSequences: [20, () => oneOf<unknown>([['END'], [], null])], seed: [15, () => 7],
          maxOutputTokens: [40, () => oneOf([2048, null])], candidateCount: [10, () => oneOf([1, 2])], presencePenalty: [10, () => 0.5], frequencyPenalty: [10, () => raw('0.10')],
          responseMimeType: [25, () => oneOf(['application/json', 'text/plain'])], responseModalities: [6, () => oneOf([['TEXT'], ['TEXT'], ['Image']])],
          thinkingConfig: [50, () => some({ includeThoughts: [70, () => chance(80)], ...chance(50) ? { thinkingBudget: [80, () => oneOf([0, 1024, 5000, -1, null])] } : { thinkingLevel: [80, () => oneOf(['LOW', 'MEDIUM', 'HIGH', 'XHIGH', 'EXTRA_HIGH', 'MAX', 'MINIMAL', 'THINKING_LEVEL_UNSPECIFIED', 'odd', ''])] }, ...chance(2) ? { thinkingBudget: [100, () => 9], thinkingLevel: [100, () => oneOf(['LOW', ''])] } : {} })],
        }),
        ...chance(25) ? schemas('responseSchema', 'responseJsonSchema') : {},
      })],
    }),
  };
};

const count = () => oneOf([0, 1, 7, 10, 25]);
const modalities = () => many(pick(4), () => ({ modality: oneOf(['TEXT', 'IMAGE', 'AUDIO', 'VIDEO']), ...some({ tokenCount: [90, count] }) }));
const usage = () => some({
  promptTokenCount: [95, () => 60 + count()], candidatesTokenCount: [90, count], totalTokenCount: [80, () => 100 + count()], thoughtsTokenCount: [40, count], toolUsePromptTokenCount: [15, count],
  cachedContentTokenCount: [30, () => oneOf([count(), null])], promptTokensDetails: [30, modalities], toolUsePromptTokensDetails: [10, modalities], candidatesTokensDetails: [20, modalities],
  serviceTier: [20, () => oneOf(['standard', 'priority', 'flex'])],
});
const chosen = (spelled: string) => ({ token: spelled, logProbability: -0.5 });
const logprobs = () => {
  const tokens = many(pick(4), () => chance(95) ? chosen(word()) : { token: 'x' });
  return { chosenCandidates: tokens, ...chance(80) ? { topCandidates: tokens.slice(0, 2).map(() => ({ candidates: many(pick(3), () => chosen(word())) })) } : {} };
};
const sources = () => many(1 + pick(3), () => oneOf<any>([
  { web: { uri: 'https://a.example', title: 'A' } }, { web: { uri: 'https://b.example' } }, { web: {} },
  { retrievedContext: some({ uri: [60, () => 'gs://doc'], title: [60, () => 'Doc'], text: [60, () => 'quote'], pageNumber: [50, () => pick(3)] }) }, { maps: {} },
]));

let answers = 0;
/** The parts of one candidate, some of them with what else comes with them. */
const candidateOf = (tools: readonly Tool[], truncated: boolean): any[] => {
  const out: any[] = [];
  let bytes = 0;
  const speak = () => {
    for (const piece of pieces(prose())) {
      bytes += Buffer.byteLength(piece);
      out.push({ parts: [{ text: piece, ...chance(3) ? { thought: false } : {}, ...chance(3) ? { thoughtSignature: 'opaque' } : {} }] });
      // Whole texts only, so that no segment cuts a character.
      if (chance(8)) out.at(-1).groundingMetadata = {
        groundingChunks: sources(),
        groundingSupports: many(1 + pick(2), () => ({ ...chance(95) ? { segment: { ...some({ startIndex: [40, () => 0], partIndex: [10, () => pick(4)] }), ...chance(92) ? { endIndex: chance(90) ? bytes : bytes + 5 } : {} } } : {}, groundingChunkIndices: many(1 + pick(2), () => pick(4)) })),
      };
    }
  };
  const think = () => { for (const piece of pieces(prose(), 60)) out.push({ parts: [{ text: piece, thought: true, ...chance(10) ? { thoughtSignature: 'opaque' } : {} }] }); };
  const call = () => {
    const tool = oneOf(tools.length === 0 ? [{ name: 'f', kind: 'function' as const }] : tools);
    // TypeScript fails on arguments of null.
    const plain = oneOf(ARGUMENTS.filter(args => args !== null));
    const args = tool.kind === 'custom' ? { input: chance(95) ? prose() : 5 } : tool.kind === 'enveloped' && chance(90) ? { arguments: chance(90) ? plain : oneOf<unknown>([5, [1], 'x']) } : plain;
    out.push({ parts: [{ functionCall: { ...some({ id: [50, () => chance(95) ? `call_up_${++answers}` : ''] }), name: chance(99) ? tool.name : '', ...chance(95) ? { args } : {} }, ...some({ thoughtSignature: [40, () => 'opaque'] }) }] });
  };
  const show = () => { out.push({ parts: [{ inlineData: { mimeType: oneOf(['image/png', 'image/png', 'audio/wav', 'Audio/L16;rate=24000', 'video/mp4']), data: oneOf([PIXEL, '']) }, ...some({ audioTranscription: [30, () => oneOf<any>([{ text: prose() }, {}])] }) }] }); };
  const other = () => { out.push({ parts: [oneOf<any>([{ executableCode: { code: '1' } }, { codeExecutionResult: { output: '1' } }, { thoughtSignature: 'only' }, { text: '' }])] }); };
  for (const part of many(pick(5), () => oneOf([speak, speak, speak, think, think, ...chance(12) ? [show] : [], ...chance(10) ? [other] : []]))) part();
  if (chance(45)) for (const part of many(1 + pick(3), () => call)) part();
  if (chance(5)) speak();
  const merged: any[] = [];
  for (const entry of out) {
    if (merged.length > 0 && chance(12) && entry.groundingMetadata === undefined && merged.at(-1).groundingMetadata === undefined) merged.at(-1).parts.push(...entry.parts);
    else merged.push(entry);
  }
  const entries = merged.map(({ parts, ...more }) => ({ content: { role: 'model', parts }, ...more, ...chance(5) ? { logprobsResult: logprobs() } : {} }));
  const finish = { finishReason: truncated ? 'MAX_TOKENS' : oneOf(['STOP', 'STOP', 'STOP', 'STOP', 'STOP', oneOf(['SAFETY', 'RECITATION', 'OTHER', 'LANGUAGE', 'MALFORMED_FUNCTION_CALL', 'MALFORMED_RESPONSE'])]), ...some({ finishMessage: [15, () => oneOf(['why', ''])] }) };
  if (entries.length > 0 && chance(40)) Object.assign(entries.at(-1)!, finish);
  else if (chance(97)) entries.push({ ...chance(50) ? { content: { role: 'model', parts: chance(50) ? [{ text: '' }] : [] } } : {}, ...finish } as any);
  return entries;
};
const stream = (_target: any, tools: readonly Tool[]): any[] => {
  if (chance(2)) return [{ type: 'event', event: { promptFeedback: { blockReason: 'SAFETY', ...some({ blockReasonMessage: [50, () => 'no'] }) }, modelVersion: 'gemini-up', responseId: 'resp-up', usageMetadata: usage() } }];
  const truncated = chance(12);
  const queues = many(chance(6) ? 2 : 1, index => candidateOf(tools, truncated).map(entry => ({ ...entry, ...index > 0 || chance(80) ? { index } : {} })));
  const events: any[] = [];
  while (queues.some(queue => queue.length > 0)) {
    const queue = oneOf(queues.filter(queue => queue.length > 0));
    events.push({ candidates: [queue.shift()], modelVersion: 'gemini-up', responseId: 'resp-up', ...some({ usageMetadata: [30, usage] }) });
  }
  if (events.length > 0) events.at(-1).usageMetadata = usage();
  if (chance(4)) events.unshift({ modelVersion: 'gemini-up', responseId: 'resp-up', candidates: [] });
  if (chance(4)) for (const event of events) { if (chance(50)) delete event.modelVersion; else event.modelVersion = ''; delete event.responseId; }
  if (chance(2)) events.splice(pick(events.length + 1), 0, { error: { code: 503, message: 'busy', status: 'UNAVAILABLE' } });
  if (chance(2)) events.push({ candidates: [{ index: 0, content: { parts: [{ text: 'late' }] } }], modelVersion: 'gemini-up' });
  return [...events.map(event => ({ type: 'event', event })), ...chance(20) ? [{ type: 'done' }] : []];
};

/** What a client keeps of the first candidate. */
const next = (payload: any, frames: any[]) => {
  const parts: any[] = [];
  let stopped = false;
  const joins = chance(70);
  const isText = (part: any) => part !== undefined && typeof part.text === 'string' && Object.keys(part).length === 1;
  for (const { event } of frames) for (const candidate of event?.candidates ?? []) {
    if ((candidate.index ?? 0) !== 0) continue;
    for (const part of candidate.content?.parts ?? []) {
      if (joins && isText(part) && isText(parts.at(-1))) parts.at(-1).text += part.text;
      else parts.push({ ...part });
    }
    if (candidate.finishReason !== undefined) stopped = true;
  }
  if (!stopped) return undefined;
  const contents: any[] = [{ role: 'model', parts: chance(30) ? parts.filter(part => part.thought !== true) : parts }];
  if (chance(12)) contents[0].parts.unshift({ text: '!' });
  if (chance(8) && parts.length > 1) contents.push({ role: 'model', parts: contents[0].parts.splice(1) });
  const answered = results(contents);
  return { ...payload, contents: [...payload.contents, ...contents, ...answered, ...answered.length === 0 && chance(97) || chance(60) ? [user()] : []] };
};

const tools = (target: any): Tool[] => (target.tools ?? []).flatMap((group: any) => group.functionDeclarations ?? []).map(({ name, parametersJsonSchema }: any) => ({
  name, kind: parametersJsonSchema?.properties?.arguments !== undefined ? 'enveloped' : parametersJsonSchema?.properties?.input !== undefined ? 'custom' : 'function',
}));

const errors = [
  null, 'x', {}, [], { error: 'text' }, { error: { code: 429, message: 'slow down', status: 'RESOURCE_EXHAUSTED' } }, [{ error: { code: 400, message: 'bad', status: 'INVALID_ARGUMENT', details: [{ '@type': 'x', reason: 'r' }] } }], [{ error: { message: 'a' } }, {}],
  { error: { code: 400, message: 'The input token count (5) exceeds the maximum number of tokens allowed (1).', status: 'INVALID_ARGUMENT' } }, { error: { code: 418, message: 'odd', status: 'ODD', type: 'own', param: null } }, { error: { code: 404, msg: 'm' }, request_id: 'r' },
  { error: { message: 'm', status: 'UNAUTHENTICATED' } }, { error: { message: 'm', status: 'ODD', code: 'text' } }, { error: { code: 500, status: 'INTERNAL' } }, { message: 'top', code: 503 },
];

export const gemini: ProtocolCases = { payload, next, stream, tools, errors };
