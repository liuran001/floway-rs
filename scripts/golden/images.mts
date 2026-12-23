// Generates crates/libs/translate/tests/images.generated.json: image requests
// and answers as `libs/translate/src/images` takes them between OpenAI's image
// API and Gemini's GenerateContent.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/images.mts [cases per kind] [seed] [file]
//
// The Rust test reads the file FLOWAY_IMAGES_VECTORS names instead, if any.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chat } from './translate/chat.mts';
import { gemini } from './translate/gemini.mts';
import { geminiEvents, geminiRequest, openaiEvent, openaiParameters, openaiResult } from './translate/images.mts';
import { PIXEL, chance, many, oneOf, pick, realize, reseed } from './translate/random.mts';
import { describe, parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const images = await ts('translate/src/images/index.ts');
const count = Number(process.argv[2] ?? 80);
reseed(Number(process.argv[3] ?? 47));
const copy = (value: unknown): any => JSON.parse(JSON.stringify(value));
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
