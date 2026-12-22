// Generates crates/libs/translate/tests/images.generated.json: image requests
// and answers as `libs/translate/src/images` takes them between OpenAI's image
// API and Gemini's GenerateContent.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/images.mts [cases per kind] [seed] [file]
//
// The Rust test reads the file FLOWAY_IMAGES_VECTORS names instead, if any.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chat } from './translate/chat.mts';
import { gemini } from './translate/gemini.mts';
import { PIXEL, chance, many, oneOf, pick, prose, realize, reseed, some } from './translate/random.mts';
import { describe, parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const images = await ts('translate/src/images/index.ts');
const count = Number(process.argv[2] ?? 80);
reseed(Number(process.argv[3] ?? 47));
const copy = (value: unknown): any => JSON.parse(JSON.stringify(value));
/** Mostly what goes together, sometimes what an API refuses. */
const rarely = <T,>(percent: number, values: readonly T[]): T[] => chance(percent) ? [...values] : [];

const SIZES = ['auto', ' AUTO ', '', ' ', '1024x1024', '1536x1024', '1024X1536', ' 512x512 ', '300x1000', '3000x1000', '1920x1080', '1080x1920', '800x600', '1000x800', '640x960', '7x3'];
const BAD_SIZES = ['big', '0x5', '10x', 'x10', '1.5x2', '1x2x3', '1024*1024', `${'9'.repeat(400)}x1`, '-1x5'];
const RATIOS = ['1:1', '16:9', ' 9:16 ', '3_2', '1.5:1', 'ASPECT_RATIO_ONE_BY_ONE', 'aspect_ratio_twenty_one_by_nine', 'ASPECT_RATIO_16:9', 'Aspect_Ratio_4_3', 'ASPECT_RATIO_UNSPECIFIED', '', 'ASPECT_RATIO_FIVE_BY_FOUR', 'ASPECT_RATIO_ONE_BY_EIGHT', '1:4'];
const BAD_RATIOS = ['wide', '0:1', '1:', '1.:2', '4_3_2', 'ASPECT_RATIO_TWO_BY_TWO', '1:2:3'];
const MIMES = ['image/png', 'IMAGE/JPEG', 'image/webp; q=1', 'image/x-png', 'image/pjpeg', 'image/jpg', 'IMAGE_PNG', ' image_jpeg', 'Image_WebP'];
const text = () => ({ text: prose() });
const inline = (mimeType = oneOf(['image/png', 'IMAGE/JPEG', 'image/webp', 'image/gif', 'image/png; a=b'])) => ({ inlineData: { mimeType, data: PIXEL.slice(0, 8 + pick(20)) } });

const geminiPart = () => oneOf<() => any>([text, text, text, inline, () => ({ text: prose(), thought: true }), () => ({ ...inline(), thought: true }), () => ({ thoughtSignature: 'x' }),
  ...rarely(4, [() => inline(oneOf(['text/plain', 'png', ''])), () => ({ functionCall: { name: 'f' } }), () => ({ fileData: { fileUri: 'x' } }), () => ({ executableCode: { code: 'x' } }), () => ({ odd: 1 }), () => ({ text: 'a', fileData: {} })])])();
const geminiRequest = () => {
  const stated = () => some({ imageSize: [50, () => oneOf([...SIZES, '1K', '2k', 'image_size_four_k', '0.5K', '512px', ...rarely(10, BAD_SIZES)])], aspectRatio: [50, () => oneOf([...RATIOS, ...rarely(10, BAD_RATIOS)])] });
  const mimeType = () => oneOf([...MIMES, ...rarely(5, ['image/gif', 'png', ''])]);
  return {
    contents: many(1 + pick(3), () => ({ ...some({ role: [90, () => oneOf(['user', 'user', 'model'])] }), parts: many(1 + pick(3), geminiPart) })),
    ...some({
      systemInstruction: [20, () => ({ parts: many(pick(3), chance(90) ? text : geminiPart) })],
      tools: [5, () => oneOf<unknown>([[], [{ googleSearch: {} }]])],
      generationConfig: [90, () => some({
        candidateCount: [20, () => oneOf<unknown>([1, 2, 3, ...rarely(20, [0, -1, 1.5, '1', null])])],
        imageConfig: [80, () => ({ ...stated(), ...some({ background: [30, () => oneOf(['AUTO', 'transparent', 'Opaque', 'BACKGROUND_UNSPECIFIED', ...rarely(10, ['red', ''])])], imageOutputOptions: [40, () => some({ mimeType: [70, mimeType], compressionQuality: [50, () => oneOf<unknown>([0, 80, 100, ...rarely(10, [101, -1, 5.5, '80', null])])] })] }) })],
        responseFormat: [30, () => ({ image: { ...stated(), ...some({ mimeType: [50, mimeType] }) } })],
      })],
    }),
  };
};

const openaiParameters = (isForm: boolean) => {
  const spelled = (value: unknown) => isForm && chance(70) ? oneOf([String(value), ` ${value} `]) : value;
  return {
    model: 'image', ...some({
      prompt: [98, () => oneOf<unknown>([prose() + 'a cat', ' a dog\n', ...rarely(5, ['', '  ', 5, null])])],
      n: [40, () => oneOf<unknown>([spelled(1), spelled(1), ...rarely(15, [spelled(2), spelled(0), -3, 1.5, '1.5', 'x', '', null, 1e21, '9007199254740993'])])],
      size: [60, () => oneOf<unknown>([...SIZES, ...rarely(5, [...BAD_SIZES, 5])])],
      response_format: [30, () => oneOf<unknown>(['b64_json', ' B64_JSON', ...rarely(15, ['url', 'jpg', null])])],
      stream: [40, () => oneOf<unknown>([spelled(true), spelled(false), ...rarely(10, ['TRUE', 'yes', 1, null])])],
      background: [40, () => oneOf<unknown>(['auto', 'transparent', ' OPAQUE', ...rarely(10, ['red', '', false])])],
      output_format: [40, () => oneOf<unknown>(['png', 'JPEG', 'jpg', ' webp', 'image/png', 'image/jpeg', ...rarely(10, ['gif', '', null])])],
      output_compression: [30, () => oneOf<unknown>([spelled(0), spelled(80), 100, ...rarely(10, [101, -1, '-1', 0.5, 'x'])])],
      quality: [40, () => oneOf<unknown>(['auto', ' high ', 'low', 'AUTO', '', ...rarely(5, [1])])],
    }),
  };
};

const tokens = () => oneOf([0, 1, 7, 100, 2500]);
const modalities = () => many(pick(4), () => ({ ...some({ modality: [90, () => oneOf(['TEXT', 'IMAGE', 'image', 'AUDIO'])], tokenCount: [90, tokens] }) }));
const geminiUsage = () => some({ promptTokenCount: [80, tokens], candidatesTokenCount: [80, tokens], totalTokenCount: [70, tokens], thoughtsTokenCount: [30, tokens], toolUsePromptTokenCount: [15, tokens], promptTokensDetails: [50, modalities], candidatesTokensDetails: [50, modalities] });
const geminiEvents = () => {
  if (chance(15)) return gemini.stream({}, [], 'openaiResponses').filter(frame => frame.type !== 'done').map(frame => frame.event);
  const isEmpty = chance(30);
  const part = () => oneOf<() => any>([text, ...isEmpty ? [() => inline('text/plain'), () => ({ inlineData: { mimeType: 'image/png', data: '' } })] : [inline, inline, inline], () => ({ ...inline(), thought: true })])();
  const candidates = () => many(chance(10) ? 2 : 1, index => ({ index, content: { role: 'model', parts: many(pick(3), part) }, ...some({ finishReason: [40, () => oneOf(['STOP', 'STOP', 'SAFETY', 'IMAGE_SAFETY', 'NO_IMAGE', 'MAX_TOKENS'])] }) }));
  return many(1 + pick(3), () => chance(3) ? { error: oneOf<any>([{ code: 429, message: 'slow down', status: 'RESOURCE_EXHAUSTED' }, { code: 500, message: 'x', details: [{ a: 1 }] }, { message: 'x' }]) }
    : { modelVersion: 'g', ...some({ candidates: [90, candidates], usageMetadata: [60, geminiUsage], promptFeedback: [isEmpty ? 15 : 3, () => ({ ...some({ blockReason: [80, () => oneOf(['SAFETY', 'OTHER', ''])] }) })] }) });
};

const openaiUsage = () => some({
  input_tokens: [80, () => oneOf<unknown>([tokens(), tokens(), null])], output_tokens: [80, tokens], total_tokens: [80, tokens],
  input_tokens_details: [60, () => some({ text_tokens: [80, tokens], image_tokens: [80, tokens] })], output_tokens_details: [40, () => oneOf<unknown>([some({ text_tokens: [80, tokens], image_tokens: [80, tokens] }), null])],
});
const openaiEvent = (operation: string) => {
  const image = () => ({ b64_json: chance(5) ? oneOf<unknown>(['', null]) : PIXEL.slice(0, 8 + pick(20)), created_at: 5, ...some({ output_format: [60, () => oneOf(['png', 'JPEG', 'jpg', 'webp', 'gif'])], size: [30, () => '1024x1024'] }) });
  return oneOf<() => any>([
    () => ({ type: `${operation}.partial_image`, partial_image_index: pick(3), ...image() }),
    () => ({ type: `${operation}.completed`, ...image(), ...some({ usage: [60, openaiUsage] }) }), () => ({ type: `${operation}.completed`, ...image(), ...some({ usage: [60, openaiUsage] }) }),
    ...rarely(10, [() => ({ type: 'odd' }), () => ({ type: 'error', error: { message: 'no', type: 'image_generation_user_error', code: 'moderation_blocked', param: null } }), () => ({ type: 'error', message: 'flat', code: 'rate_limit_exceeded' }), () => ({ error: { message: 'x'.repeat(5), more: 1 } })]),
  ])();
};
const openaiResult = () => ({
  ...some({ created: [90, () => 5], background: [40, () => 'opaque'], output_format: [60, () => 'webp'], size: [60, () => '1024x1024'], quality: [60, () => 'high'], usage: [70, openaiUsage] }),
  ...chance(97) ? { data: many(pick(4), () => oneOf<any>([{ b64_json: PIXEL }, { b64_json: PIXEL, revised_prompt: 'x' }, { url: 'https://a.example' }, { b64_json: '' }])) } : {},
});

async function* frames(events: any[], isDone: boolean) {
  for (const event of events) yield { type: 'event', event };
  if (isDone) yield { type: 'done' };
}
const respond = async (trip: any, events: any[], isDone: boolean) => {
  const out: any[] = [];
  try {
    for await (const frame of trip.events(frames(copy(events), isDone))) out.push(frame.type === 'done' ? null : copy(frame.event));
    return { frames: out };
  } catch (error) {
    return { frames: out, ...describe(error) };
  }
};
const failure = ({ type: _, ...inputError }: any) => ({ inputError });
const CREATED = { created: 1_700_000_000 };
const ERRORS = [400, 429, 503];

const cases: any[] = [];
for (let index = 0; index < count; index++) {
  {
    const payload = JSON.parse(realize(geminiRequest()));
    const parsed = images.parseGeminiGenerateContentImageRequest(copy(payload));
    const entry: any = { kind: 'geminiRequest', payload };
    cases.push(entry);
    if (parsed.type === 'input-error') entry.result = failure(parsed);
    else {
      const operation = parsed.value.request.operation;
      const trip = operation === 'edit' ? images.routeCanonicalImageViaOpenAIImagesEdits(parsed.value.request, 'a cat', [], { modelVersion: 'm' }) : images.routeCanonicalImageViaOpenAIImagesGenerations(parsed.value.request, 'a cat', { modelVersion: 'm' });
      entry.result = { operation, prompt: parsed.value.promptSegments, images: parsed.value.inputImages, parameters: operation === 'edit' ? trip.target.parameters : trip.target };
    }
  }
  for (const operation of ['generate', 'edit']) {
    const parameters = openaiParameters(operation === 'edit');
    const inputs = operation === 'generate' ? [] : many(chance(95) ? 1 + pick(2) : 0, () => ({ mimeType: 'image/png', data: PIXEL }));
    const mask = operation === 'edit' && chance(5);
    const entry: any = { kind: 'openaiRequest', operation, parameters: copy(parameters), images: inputs, mask };
    cases.push(entry);
    let trip: any;
    if (operation === 'generate') trip = images.routeOpenAIImagesGenerationsViaGeminiGenerateContent(copy(parameters), CREATED);
    else {
      const request = { images: inputs.map(() => ({ type: 'reference', reference: { file_id: 'f' } })), ...mask ? { mask: { type: 'reference', reference: { file_id: 'm' } } } : {}, parameters: copy(parameters) };
      const parsed = images.parseOpenAIImagesEditsForGeminiGenerateContent(request);
      if (parsed.type === 'ok') entry.stream = parsed.value.stream;
      trip = parsed.type === 'ok' ? images.routeOpenAIImagesEditsViaGeminiGenerateContent(parsed.value, inputs, CREATED) : parsed;
    }
    if (trip.type === 'input-error') {
      entry.result = failure(trip);
      continue;
    }
    entry.result = { payload: copy(trip.target) };
    entry.upstream = copy(geminiEvents());
    entry.isDone = chance(50);
    entry.response = await respond(trip, entry.upstream, entry.isDone);
  }
  {
    const operation = oneOf(['generate', 'edit']);
    const entry: any = { kind: 'openaiResponse', operation };
    cases.push(entry);
    const trip = images.routeCanonicalImageViaOpenAIImagesGenerations({ operation, n: 1 }, 'a cat', { modelVersion: 'm' });
    if (chance(40)) {
      entry.scalar = copy(openaiResult());
      const scalar = images.openAIImagesResultToProtocolFrames(copy(entry.scalar), operation);
      entry.upstream = scalar?.map((frame: any) => frame.type === 'done' ? null : copy(frame.event)) ?? null;
      if (scalar === null) continue;
      entry.isDone = true;
      entry.response = await respond(trip, entry.upstream.slice(0, -1), true);
    } else {
      entry.upstream = many(1 + pick(4), () => copy(openaiEvent(operation === 'edit' ? 'image_edit' : 'image_generation')));
      entry.isDone = chance(50);
      entry.response = await respond(trip, entry.upstream, entry.isDone);
    }
  }
}
const toOpenAI = images.routeOpenAIImagesGenerationsViaGeminiGenerateContent({ prompt: 'a' }, CREATED);
const toGemini = images.routeCanonicalImageViaOpenAIImagesGenerations({ operation: 'generate', n: 1 }, 'a', { modelVersion: 'm' });
for (const [kind, trip, bodies] of [['geminiError', toOpenAI, gemini.errors], ['openaiError', toGemini, chat.errors]] as const) {
  for (const body of bodies) cases.push({ kind, body, statuses: ERRORS.map(status => trip.error(status, copy(body)) ?? null) });
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/images.generated.json');
writeFileSync(file, `[\n${cases.map(value => JSON.stringify(value)).join(',\n')}\n]\n`);
const outcomes: Record<string, number> = {};
for (const { kind, result, response } of cases) {
  const error = result?.inputError?.message ?? response?.error ?? (response?.frames.some((event: any) => event?.error) ? 'error event' : 'ok');
  const key = `${kind} ${error}`.slice(0, 110);
  outcomes[key] = (outcomes[key] ?? 0) + 1;
}
console.log(Object.entries(outcomes).sort().map(([key, value]) => `${value} ${key}`).join('\n'));
