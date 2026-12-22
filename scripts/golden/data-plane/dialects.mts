// Audio transcription, and the APIs of several vendors for rerank and for
// decisions, each to upstreams of all of them.

import * as decisions from '../translate/decision.mts';
import { raw, realize } from '../translate/random.mts';
import * as reranks from '../translate/rerank.mts';
import { answerEvents, answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, PRICING, prose, RATES, refusal, some, sse, word, type Answer, type Suite } from './harness.mts';

type Any = any;

const LARGE = 'large '.repeat(6_000);
const pricing = (rates: object) => ({ options: some({ emptyToolsToolChoiceNone: [50, () => true] }), ...some({ pricing: [80, () => oneOf<unknown>([...PRICING, { entries: [{ rates: { ...RATES, ...rates } }] }])] }) });

interface Part { name: string; value: string | Uint8Array; type?: string; file?: string }
const form = (parts: readonly Part[]): { body: Uint8Array; headers: [string, string][] } => {
  const boundary = oneOf(['b', '----formdata-1']);
  const pieces = parts.flatMap(({ name, value, type, file }) => [
    Buffer.from(`--${boundary}\r\nContent-Disposition: form-data; name="${name}"${file === undefined ? '' : `; filename="${file}"`}${type === undefined ? '' : `\r\nContent-Type: ${type}`}\r\n\r\n`),
    Buffer.from(value as string), Buffer.from('\r\n'),
  ]);
  if (chance(98)) pieces.push(Buffer.from(`--${boundary}--\r\n`));
  return { body: Buffer.concat(pieces), headers: [['content-type', chance(98) ? `multipart/form-data; boundary=${chance(98) ? boundary : 'other'}` : 'text/plain']] };
};

// --- audio ---

const count = () => oneOf<unknown>([0, 3, 12, 250, ...chance(6) ? [-1, 1.5, null, '3'] : []]);
const seconds = () => oneOf<unknown>([3, 0, 12.25, raw('4.50'), raw('1e1'), raw('0.1000000000000000055511151231257827'), ...chance(8) ? [-1, null, '3', raw('1e400')] : []]);
const audioUsage = () => oneOf<() => unknown>([
  () => ({ type: 'duration', ...chance(95) ? { seconds: seconds() } : {} }),
  () => {
    const [input, output] = [oneOf([14, 250]), oneOf([0, 40])];
    return {
      type: 'tokens', input_tokens: input, output_tokens: output, total_tokens: chance(94) ? input + output : count(),
      ...some({ input_token_details: [70, () => chance(95) ? some({ text_tokens: [80, () => chance(90) ? 4 : count()], audio_tokens: [80, () => chance(90) ? 10 : count()] }) : oneOf<unknown>([null, [], 'x'])] }),
    };
  },
  () => ({ type: 'tokens', input_tokens: count(), output_tokens: count(), total_tokens: count() }),
  () => oneOf<unknown>([{ type: 'other', input_tokens: 5 }, {}, null, 'x', []]),
])();
const transcription = () => ({ text: prose(), ...some({ usage: [60, audioUsage], duration: [40, seconds], language: [20, () => 'en'] }) });
const SOUND = [Buffer.from('ID3 sound'), Buffer.alloc(0), Buffer.from([0xff, 0xfb, 0x90, 0]), Buffer.alloc(40_000, 'long')];

export const audio: Suite = {
  models: [
    ...['whisper', 'transcribe'].map(id => ({ id, kind: 'transcription', endpoints: { openaiAudioTranscriptions: {} } })),
    { id: 'deaf', kind: 'transcription', endpoints: {} }, { id: 'chat', kind: 'generation', endpoints: { openaiChatCompletions: {} } },
  ],
  vary: () => pricing({ input_audio_seconds: '0.0001', input_audio_tokens: '0.000006' }),
  request: () => {
    const path = '/v1/audio/transcriptions';
    if (chance(3)) return { path, body: { model: 'whisper', file: 'x' } };
    const model = chance(92) ? oneOf(['whisper', 'transcribe', 'alias']) : oneOf(['deaf', 'chat', 'gone', '']);
    const parts: Part[] = [];
    if (chance(98)) parts.push({ name: 'model', value: model, ...chance(1) ? { file: 'model.txt' } : {} });
    if (chance(98)) parts.push({ name: 'file', value: SOUND[chance(5) ? 3 : pick(3)]!, ...chance(99) ? { file: oneOf(['a.mp3', 'ä.wav', '']) } : {}, ...some({ type: [80, () => oneOf(['audio/mpeg', 'audio/wav', 'application/octet-stream', ''])] }) });
    if (chance(50)) parts.push({ name: 'stream', value: oneOf(['true', 'true', 'true', 'false', 'True', ' true']) });
    if (chance(40)) parts.push({ name: 'response_format', value: oneOf(['json', 'text', 'verbose_json', 'srt']) });
    for (const _ of many(pick(3), () => 0)) parts.push({ name: 'timestamp_granularities[]', value: chance(3) ? LARGE : oneOf(['word', 'segment']) });
    if (chance(3)) parts.push({ name: 'file', value: 'twice', ...chance(50) ? { file: 'b.mp3' } : {} });
    if (chance(3)) parts.push({ name: 'model', value: 'transcribe' });
    return { path, ...form(chance(80) ? parts : parts.reverse()) };
  },
  answer: (sent): Answer => {
    if (chance(12)) return refusal(OPENAI_ERRORS);
    if (/name="stream"\r\n\r\ntrue\r\n/.test(sent.body) && chance(95)) {
      const events: unknown[] = many(pick(4), () => ({ type: 'transcript.text.delta', delta: word(), ...some({ logprobs: [20, () => [{ token: 'a', logprob: -0.1 }]] }) }));
      if (chance(6)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n', 'data: [1]\n\n']));
      if (chance(90)) events.push({ type: 'transcript.text.done', text: prose(), ...some({ usage: [85, () => JSON.parse(realize(audioUsage()))] }) });
      else if (chance(60)) events.push(oneOf<unknown>([{ error: { message: 'late', type: 'server_error' } }, { type: 'error', message: 'x' }, { error: 'x' }, { type: 'transcript.text.done' }]));
      return { ...answerEvents(sse(events, chance(50))), ...some({ status: [10, () => 201] }) };
    }
    if (chance(20)) {
      const type = oneOf(['text/plain; charset=utf-8', 'application/x-subrip', 'text/vtt', '']);
      const answer = answerJson(oneOf<unknown>(['plain wörds', '1\n00:00 --> 00:01\nhi', '', '{"text":"looks like it","duration":3}', '[1]']));
      return { ...answer, headers: [...type === '' ? [] : [['content-type', type]] as [string, string][], ...answer.headers!.slice(1)] };
    }
    const answer = chance(5) ? answerJson(oneOf(['', 'null', '[1]', '7', '{"broken":'])) : answerJson(transcription());
    return chance(4) ? { ...answer, fails: 'connection reset' } : answer;
  },
};

// --- rerank and decisions ---

const BAD = ['', '{', 'null', '[]', '{}', '{"model":7}', '{"model":""}', '"text"'];
const failing = () => chance(4) ? answerJson(oneOf(['', 'null', '[1]', '{"broken":', '{}'])) : undefined;
const errors = [...OPENAI_ERRORS, { message: 'cohere says no' }, { detail: [{ loc: ['body'], msg: 'x' }] }, { error: { code: 400, message: 'm', status: 'INVALID_ARGUMENT' } }];

const RERANK_PATHS: Record<string, string> = { 'cohere-v1': '/v1/rerank', 'cohere-v2': '/v2/rerank', 'jina-v1': '/jina/v1/rerank', 'voyage-v1': '/voyage/v1/rerank' };
export const rerank: Suite = (() => {
  // An upstream is told by what it is sent.
  const paths = new Map(reranks.TARGETS.map((protocol: string) => [`/own/${protocol}`, protocol]));
  const target = () => { const protocol = oneOf(reranks.TARGETS); return { rerankTarget: { protocol, path: `/own/${protocol}` } }; };
  return {
    models: [
      ...['rank-a', 'rank-b', 'rank-c'].map(id => ({ id, kind: 'rerank', endpoints: { rerank: {} }, rerankTarget: { protocol: 'cohere-v2' } })),
      { id: 'aimless', kind: 'rerank', endpoints: { rerank: {} } }, { id: 'chat', kind: 'generation', endpoints: { openaiChatCompletions: {} } },
    ],
    vary: model => ({ ...pricing({ rerank_searches: '0.002' }), ...model.id.startsWith('rank') && chance(90) ? target() : {} }),
    request: () => {
      const source = oneOf(reranks.SOURCES);
      const path = RERANK_PATHS[source]!;
      if (chance(4)) return { path, body: oneOf(BAD) };
      const body = reranks.request(source) as Any;
      if (body.model === 'rerank') body.model = chance(94) ? oneOf(['rank-a', 'rank-b', 'rank-c', 'alias']) : oneOf(['aimless', 'chat', 'gone']);
      if (chance(4)) body.query = LARGE;
      if (chance(4) && Array.isArray(body.documents)) body.documents.push(LARGE);
      return { path, body };
    },
    answer: (sent, body): Answer => {
      if (chance(12)) return refusal(errors);
      const protocol = [...paths].find(([path]) => sent.url.endsWith(path))?.[1] ?? 'cohere-v2';
      const documents = body?.documents ?? body?.input?.documents;
      return failing() ?? answerJson(reranks.response(protocol, Array.isArray(documents) ? documents.length : 1));
    },
  };
})();

const DECISION_PATHS: Record<string, string> = { 'typesafe-systemone': '/v1/systemone', 'openai-decisions': '/v1/decisions', 'gemini-decisions': '/v1beta/decisions' };
export const decision: Suite = {
  models: [
    ...['judge-a', 'judge-b', 'judge-c'].map(id => ({ id, kind: 'decision', endpoints: { decision: {} }, decisionTarget: { protocol: 'openai-decisions' } })),
    { id: 'aimless', kind: 'decision', endpoints: { decision: {} } }, { id: 'chat', kind: 'generation', endpoints: { openaiChatCompletions: {} } },
  ],
  vary: model => {
    const protocol = oneOf(decisions.PROTOCOLS);
    return { ...pricing({ input_cache_write_tokens: '0.000003' }), ...model.id.startsWith('judge') && chance(90) ? { decisionTarget: { protocol, path: `/own/${protocol}` } } : {} };
  },
  request: () => {
    const name = () => chance(94) ? oneOf(['judge-a', 'judge-b', 'judge-c', 'alias']) : oneOf(['aimless', 'chat', 'gone']);
    if (chance(15)) {
      const parts = decisions.multipart().map(({ name: part, contentType, text, bytes }: Any): Part => ({
        name: part, value: Buffer.from(text ?? bytes, text === undefined ? 'latin1' : 'utf8'), ...contentType === undefined ? {} : { type: contentType }, ...text === undefined ? { file: 'file' } : {},
      }));
      if (parts.length > 0) parts[0]!.value = parts[0]!.value.toString().replace(/"model":"model"/, `"model":"${name()}"`);
      return { path: '/v1/systemone', ...form(parts) };
    }
    const source = oneOf(decisions.PROTOCOLS);
    const path = DECISION_PATHS[source]!;
    if (chance(4)) return { path, body: oneOf(BAD) };
    const body = decisions.request(source) as Any;
    if (body?.model === 'model') body.model = name();
    if (chance(4) && body !== null && typeof body === 'object') body[source === 'typesafe-systemone' ? 'state' : 'input'] = LARGE;
    return { path, body: body ?? null };
  },
  answer: (sent): Answer => {
    if (chance(12)) return refusal(errors);
    const protocol = decisions.PROTOCOLS.find(known => sent.url.endsWith(known)) ?? 'openai-decisions';
    return failing() ?? answerJson(decisions.answer(protocol) ?? 'null');
  },
};
