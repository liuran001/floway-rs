// OpenAI's image generations and edits and Gemini's images, each to upstreams
// of both.

import { gemini } from '../translate/gemini.mts';
import { geminiEvents, geminiRequest, openaiEvent, openaiParameters, openaiResult } from '../translate/images.mts';
import { PIXEL } from '../translate/random.mts';
import { outside } from './chat.mts';
import { answerEvents, answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, PRICING, RATES, refusal, some, sse, type Answer, type Suite } from './harness.mts';

type Any = any;

const FILES = [
  Buffer.from(PIXEL, 'base64'), Buffer.from(PIXEL, 'base64'), Buffer.from([0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 4, 5, 6, 7, 8, 9]), Buffer.from('RIFF\x04\x00\x00\x00WEBPVP8 ', 'latin1'),
  Buffer.from('GIF89a\x01\x00\x01\x00rest', 'latin1'), Buffer.from('broken'), Buffer.from('odd one'), Buffer.alloc(0), Buffer.concat([Buffer.from(PIXEL, 'base64'), Buffer.alloc(40_000, 'padding')]), Buffer.alloc(40_001, 'large but no image'),
];
const TYPES = ['image/png', 'image/png', 'image/jpeg', 'IMAGE/PNG; a=b', 'image/gif', 'image/x-png', 'application/octet-stream', 'text/plain', ''];
/** Sometimes one so large that it is kept outside of the request. */
const file = () => chance(8) ? FILES[8 + pick(2)]! : FILES[pick(8)]!;
export const encoded = () => chance(95) ? file().toString('base64') : oneOf(['%%%', 'abc', ' aGk= ', '']);
export const dataUrl = () => `${oneOf(['data:', 'data:', 'data:', 'DATA:'])}${oneOf(['image/png', 'image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/svg+xml', ...chance(10) ? ['text/plain', ''] : []])}${chance(10) ? ';a=b' : ''}${chance(97) ? ';base64' : ''},${encoded()}`;
const url = () => oneOf(['https://img.example/1', 'https://img.example/2', 'http://img.example/3#x', 'https://u:p@img.example/', 'ftp://img.example/', 'nothing', '']);
const source = (): unknown => chance(94) ? { ...oneOf([() => ({ image_url: dataUrl() }), () => ({ image_url: dataUrl() }), () => ({ image_url: url() }), () => ({ file_id: 'file-1' })])(), ...chance(8) ? { detail: 'high' } : {} }
  : oneOf<unknown>([null, 'x', [], {}, { image_url: 5 }, { image_url: { url: 'x' } }, { image_url: 'https://img.example/1', file_id: 'file-1' }, { file_id: null }]);

const edit = (model: string) => {
  const { model: _, ...parameters } = openaiParameters(false) as Any;
  return { ...chance(97) ? { model } : {}, ...chance(97) ? { images: many(chance(95) ? 1 + pick(2) : 0, source) } : oneOf<object>([{}, { images: 'x' }, { images: null }]), ...chance(10) ? { mask: source() } : {}, ...parameters };
};
const form = (model: string): { body: Uint8Array; headers: [string, string][] } => {
  const boundary = oneOf(['b', '----formdata-1', '"a b"']);
  const parts: Buffer[] = [];
  const add = (name: string, value: string | Buffer, type = 'image/png') => {
    const about = typeof value === 'string' && !chance(1) ? '' : `; filename="${oneOf(['a.png', 'b', 'ä "1".jpg'.replaceAll('"', '%22')])}"${type === '' ? '' : `\r\nContent-Type: ${type}`}`;
    parts.push(Buffer.from(`--${boundary.replaceAll('"', '')}\r\nContent-Disposition: form-data; name="${name}"${about}\r\n\r\n`), Buffer.from(value as string), Buffer.from('\r\n'));
  };
  const { model: _, ...parameters } = openaiParameters(true) as Any;
  if (chance(97)) add('model', model);
  const name = oneOf(['image', 'image[]']);
  for (const image of many(chance(95) ? 1 + pick(2) : 0, file)) add(name, chance(98) ? image : 'text', oneOf(TYPES));
  for (const [key, value] of Object.entries(parameters)) add(key, String(value));
  if (chance(10)) add('mask', chance(90) ? file() : 'text');
  if (chance(5)) add('extra', 'one');
  if (chance(98)) parts.push(Buffer.from(`--${boundary.replaceAll('"', '')}--\r\n`));
  return { body: Buffer.concat(parts), headers: [['content-type', `multipart/form-data; boundary=${chance(98) ? boundary : 'other'}`]] };
};

const answerImages = (type: string, isStreamed: boolean, isAsAsked: boolean): Answer => {
  if (chance(14)) return refusal(OPENAI_ERRORS);
  if (chance(4)) return answerJson(oneOf(['', 'null', '[1]', '{"broken":', '{}']));
  if (isStreamed !== isAsAsked) return answerJson(openaiResult());
  const events: unknown[] = many(1 + pick(4), () => openaiEvent(type));
  if (chance(3)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n', 'data: [1]\n\n']));
  // How far Floway reads on after the last image is a matter of timing.
  const last = events.findIndex((event: Any) => event.type === `${type}.completed`);
  return answerEvents(sse(last === -1 ? events : events.slice(0, last + 1), chance(50)));
};

export const output = (...modalities: string[]) => ({ generation: { modalities: { input: ['text', 'image'], output: modalities } } });
const model = (id: string, endpoints: string[], more = {}) => ({ id, kind: 'generation', endpoints: Object.fromEntries(endpoints.map(name => [name, {}])), ...more });
const IMAGE_RATES = { ...RATES, input_image_tokens: '0.00001', output_image_tokens: '0.00004' };
const BAD = ['', '{', 'null', '[]', '{}', '{"model":7}', '{"model":""}', '"text"'];

export const images: Suite = {
  models: [
    model('image', ['openaiImagesGenerations', 'openaiImagesEdits']), model('image-new', ['openaiImagesGenerations']), model('image-edit', ['openaiImagesEdits']),
    model('banana', ['geminiGenerateContent'], output('image')), model('banana-text', ['geminiGenerateContent'], output('text', 'image')),
    model('both', ['geminiGenerateContent', 'openaiImagesGenerations'], output('image')), model('quiet', ['geminiGenerateContent']), model('chat', ['openaiChatCompletions']),
  ],
  vary: () => ({ options: some({ emptyToolsToolChoiceNone: [50, () => true] }), ...some({ pricing: [80, () => oneOf<unknown>([...PRICING, { entries: [{ rates: IMAGE_RATES }] }])] }) }),
  request: () => {
    const isGemini = chance(30);
    const name = chance(92) ? oneOf(['image', 'image', 'image-new', 'image-edit', 'banana', 'banana', 'banana-text', 'both', 'alias', 'alias']) : oneOf(['quiet', 'chat', 'gone']);
    if (isGemini) {
      const { generationConfig, ...payload } = geminiRequest() as Any;
      const contents = payload.contents.map(({ parts, ...content }: Any) => ({ ...content, parts: parts.map((part: Any) => part.inlineData === undefined || chance(30) ? part : { ...part, inlineData: { ...part.inlineData, data: encoded() } }) }));
      const responseModalities = oneOf([['IMAGE'], ['IMAGE'], ['IMAGE'], ['TEXT', 'IMAGE'], ['image'], ['TEXT']]);
      return {
        path: `/v1beta/models/${name}:${chance(50) ? 'generateContent' : 'streamGenerateContent?alt=sse'}`,
        body: { ...payload, contents, generationConfig: { ...chance(97) ? { responseModalities } : {}, ...generationConfig } },
      };
    }
    const isEdit = chance(60);
    const path = `${oneOf(['', '/v1'])}/images/${isEdit ? 'edits' : 'generations'}`;
    if (chance(4)) return { path, body: oneOf(BAD) };
    if (isEdit && chance(50)) return { path, ...form(name) };
    return { path, body: isEdit ? edit(name) : { ...openaiParameters(false), model: name } };
  },
  answer: (sent, body): Answer => {
    if (/^https?:\/\/img\.example\//.test(sent.url)) {
      const answer = outside(sent.url, body);
      // More than is read, here.
      return { ...answer, ...answer.headers === undefined ? {} : { headers: answer.headers.map(([name, value]) => [name, value === '10485761' ? '52428801' : value]) } };
    }
    if (sent.url.includes(':streamGenerateContent')) {
      if (chance(14)) return refusal(chance(50) ? OPENAI_ERRORS : gemini.errors);
      const events = geminiEvents().map((event: Any) => {
        // Floway's metering in TS fails on this.
        if (event.usageMetadata?.cachedContentTokenCount === null) delete event.usageMetadata.cachedContentTokenCount;
        return event;
      });
      if (chance(70)) events.push({ candidates: [{ index: 0, content: { role: 'model', parts: [{ inlineData: { mimeType: 'image/png', data: PIXEL } }] }, finishReason: 'STOP' }] });
      return answerEvents(sse(events, false));
    }
    const isStreamed = body?.stream === true || /name="stream"\r\n\r\n\s*true/i.test(sent.body);
    return answerImages(sent.url.endsWith('/edits') ? 'image_edit' : 'image_generation', isStreamed, chance(95));
  },
};
