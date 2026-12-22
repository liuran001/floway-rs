// Generates crates/libs/translate/tests/decision.generated.json: decision
// requests and answers as `libs/translate/src/decision` takes them between its
// APIs.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/decision.mts [cases per pair] [seed] [file]
//
// The Rust test reads the file FLOWAY_DECISION_VECTORS names instead, if any.
// Array indices come first among the keys of every object here, as they do in
// a JavaScript object; the test has its own case for other orders.

import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

import { chance, many, oneOf, pick, prose, raw, realize, reseed, some } from './translate/random.mts';
import { parseJSONWithRawNumbers, repoRoot, ts } from './translate/setup.mts';

const { parseDecisionRequest, parseSystemOneMultipartRequest, decisionRequestIncompatibility, serializeDecisionRequest, parseDecisionResponse, renderDecisionResponse } = await ts('translate/src/decision/index.ts');
const count = Number(process.argv[2] ?? 30);
reseed(Number(process.argv[3] ?? 59));
const copy = (value: unknown): any => parseJSONWithRawNumbers(JSON.stringify(value));
const rarely = <T,>(percent: number, values: readonly T[]): T[] => chance(percent) ? [...values] : [];
const draw = (options: readonly (() => unknown)[]): unknown => oneOf(options)();

const PROTOCOLS = ['typesafe-systemone', 'openai-decisions', 'gemini-decisions'] as const;
type Protocol = (typeof PROTOCOLS)[number];
const text = () => prose() || 'x';
const PNG = 'iVBORw0KGgo=';
const REFERENCES = ['img', 'img-1', 'photo', '图', 'g-1', ' a b '];
const structure = (): unknown => draw([() => ({ about: text(), n: raw('1.0') }), () => ({ 0: 'a', 2: text(), b: ['img'] }), () => [text(), 5, null], () => ({}), () => [], () => ({ deep: [{ see: 'img-1 and photo' }], more: 'img' })]);

// --- requests ---

const mention = (): string => draw([text, text, () => oneOf(REFERENCES), () => `see ${oneOf(REFERENCES)}, then ${oneOf(REFERENCES)}`, () => `${oneOf(REFERENCES)}${oneOf(REFERENCES)} ${text()}`, () => ' img-1img', () => '']) as string;
const description = () => draw([mention, text, text, structure]);
const badly = (value: unknown) => chance(2) ? oneOf<unknown>([null, 5, true, 'x', [], {}, undefined, '']) : value;
const NAMES = ['q', 'is it?', 'is_ok', 'b-2', '0', '10', '2', 'q', 'x'.repeat(65), '名'];
const names = (safe: boolean) => {
  const list = [...new Set(many(1 + pick(3), () => chance(safe ? 97 : 80) ? oneOf(NAMES.slice(2, 7)) : oneOf(NAMES)))];
  const isIndex = (name: string) => /^\d+$/.test(name);
  return [...list.filter(isIndex).sort((a, b) => Number(a) - Number(b)), ...list.filter(name => !isIndex(name))];
};
const options = () => chance(98)
  ? [...new Set(many(3 + pick(3), () => oneOf(['0', '1', '7', 'yes', 'no', 'true', 'false', 'in between', '好', ...rarely(4, ['', ' x', 'x ', 'a\tb', 'a\u00a0b', 'a\u3000b', 'y'.repeat(129), '好'.repeat(128), '😀'.repeat(128), '😀'.repeat(129), 'a\u0085'])])))].sort((a, b) => /^\d$/.test(a) && /^\d$/.test(b) ? Number(a) - Number(b) : Number(/^\d$/.test(b)) - Number(/^\d$/.test(a)))
  : many(pick(2) ? 1 : 256, index => `o${index}`);
const levels = () => chance(94) ? 2 + pick(4) : oneOf([1, 10, 11, 200, 256]);

const systemOne = () => {
  const instructions = () => badly(draw([mention, mention, text, structure, () => null]));
  const question = () => badly(draw([
    () => ({ type: 'noul', ...some({ instructions: [85, instructions], criteria: [50, () => badly(draw([() => some({ true: [60, () => badly(description())], false: [60, () => badly(description())] }), () => null, () => ({})]))] }) }),
    () => ({ type: 'choice', ...some({ instructions: [85, instructions] }), criteria: badly(Object.fromEntries(options().map(option => [option, chance(30) ? null : badly(description())]))) }),
    () => ({ type: 'score', ...some({ instructions: [85, instructions] }), criteria: badly(many(levels(), () => badly(description()))) }),
    ...rarely(3, [() => ({ type: 'predicate', instructions: 'x' }), () => ({})]),
  ]));
  const asset = () => badly(chance(97) ? { ...some({ type: [70, () => 'image'], format: [85, () => oneOf<unknown>(['png', 'jpg', 'jpeg', 'jpeg', ...rarely(8, ['webp', 5])])] }), data_base64: oneOf<unknown>([PNG, 'aGVs\nbG8=', '/9j/ 4A', ...rarely(4, [5, ''])]) } : { type: oneOf(['video', 'image']), part: 'a' });
  return {
    ...some({ state: [98, () => badly(draw([mention, mention, text, structure, structure]))], assets: [70, () => badly(Object.fromEntries([...new Set(many(1 + pick(4), () => oneOf([...REFERENCES, ...rarely(1, ['', '  '])])))].map(reference => [reference, asset()])))] }),
    questions: badly(Object.fromEntries(names(false).map(name => [name, question()]))),
    ...chance(2) ? { extra: 1, temperature: 0 } : {},
  };
};

const openAI = () => {
  const part = () => badly(draw([
    () => ({ type: 'input_text', text: badly(text()) }),
    () => ({ type: 'input_text', text: text() }),
    () => ({ type: 'input_image', ...some({ detail: [40, () => oneOf<unknown>(['low', 'auto', 'original', null, ...rarely(5, ['x'])])] }), image_url: badly(oneOf([`data:image/png;base64,${PNG}`, 'data:image/jpeg;charset=a;x=y;BASE64,/9j/\n4A,b', 'data:image/JPG;base64,', 'https://a.example/i.png', 'HTTP://a.example/i.png', ...rarely(8, ['data:image/webp;base64,AA', 'file-1', 'data:,x', 'data:;base64,x', 'data:image/png;;base64,x', 'data:image/png,x', 'DATA:image/png;base64,x', 'data:text/plain;base64,x'])])) }),
    () => ({ type: 'input_json', data: badly(structure()) }),
    ...rarely(2, [() => ({ type: 'input_audio' }), () => ({}), () => ({ type: raw('1.0') })]),
  ]));
  const content = () => badly(chance(40) ? text() : many(1 + pick(3), part));
  const instructions = () => chance(75) ? badly(text()) : chance(60) ? [{ type: 'input_text', text: text() }, { type: 'input_json', data: structure() }] : content();
  const described = () => some({ description: [50, () => badly(text())] });
  const question = (name: string) => badly({
    name: badly(name),
    instructions: instructions(),
    ...draw([
      () => ({ type: 'predicate' }),
      () => ({ type: 'choice', choices: badly([...options().map(value => badly({ value: badly(value), ...described() })), ...rarely(15, [{ value: true }, { value: false, description: 'no' }])]) }),
      () => ({ type: 'score', levels: badly(many(levels(), () => badly({ label: badly(text()), ...described() }))) }),
      ...rarely(3, [() => ({ type: 'noul' }), () => ({})]),
    ]) as object,
  });
  return {
    ...some({ input: [98, () => badly(chance(35) ? text() : chance(15) ? [{ role: 'user', content: [{ type: 'input_json', data: structure() }] }] : many(1 + pick(3), () => badly({ role: badly(oneOf(['user', 'user', 'developer', 'system', 'assistant'])), content: content() })))] }),
    questions: badly(names(true).map(question)),
    ...some({ prompt_cache_key: [10, () => 'k'], safety_identifier: [5, () => 5] }),
    ...chance(2) ? { other: 1 } : {},
  };
};

const gemini = () => {
  const block = (): unknown => badly({ type: 'text', text: badly(prose()) });
  const media = () => badly({ type: oneOf(['image', 'image', 'image', 'audio', 'video', 'document', ...rarely(2, ['blob'])]), ...oneOf([{ data: PNG, mime_type: oneOf(['image/png', 'image/jpeg', 'image/png', 'audio/wav']) }, { uri: oneOf(['https://a.example/i.png', 'gs://a/b', '']) }, { data: PNG, mime_type: 'image/png' }, ...rarely(4, [{ data: 'x', uri: 'y' }, {}, { data: 'x' }, { data: '', mime_type: 'a' }])]) });
  const question = () => badly({
    ...some({ instructions: [98, () => badly(draw([text, text, () => ({ type: 'text', text: text() }), () => many(1 + pick(3), block)]))] }),
    ...draw([
      () => ({ type: 'noul', ...some({ criteria: [50, () => badly(some({ true_description: [70, () => badly(text())], false_description: [70, () => badly(text())] }))] }) }),
      () => ({ type: 'choice', criteria: badly(Object.fromEntries(options().map(option => [option, badly(chance(30) ? '' : text())]))) }),
      () => ({ type: 'score', criteria: badly(many(levels(), () => badly(text()))) }),
      ...rarely(3, [() => ({ type: 'predicate' }), () => ({})]),
    ]) as object,
  });
  return {
    ...some({ input: [98, () => badly(draw([text, block, media, () => many(1 + pick(4), () => chance(60) ? block() : media())]))] }),
    questions: badly(count > 100 && chance(1) ? Object.fromEntries(many(1001, index => [`q${index}`, { type: 'noul', instructions: 'x' }])) : Object.fromEntries(names(true).map(name => [name, question()]))),
    ...chance(2) ? { extra: 1 } : {},
  };
};
const REQUESTS: Record<Protocol, () => object> = { 'typesafe-systemone': systemOne, 'openai-decisions': openAI, 'gemini-decisions': gemini };
const request = (source: Protocol): unknown => badly({ ...some({ model: [98, () => badly('model')] }), ...REQUESTS[source]() });

// --- answers ---

const probability = () => oneOf<unknown>([0.5, 0.07, 0.123456789, 0, 1, raw('0.90'), raw('1e-7'), raw('1.0'), raw('0.300'), ...rarely(3, ['0.5', null, raw('1e400'), -1, 2])]);
const tokens = () => oneOf<unknown>([12, 0, raw('5.0'), ...rarely(5, [-1, null, 'x', raw('1e400')])]);
const answer = (protocol: Protocol) => {
  const keyed = (keys: readonly string[]) => badly(Object.fromEntries(keys.map(key => [key, badly(probability())])));
  const isOpenAI = protocol === 'openai-decisions';
  const isGemini = protocol === 'gemini-decisions';
  const levelKeys = () => many(1 + pick(4), index => `${index}`);
  const confidence = () => some({ confidence: [98, probability] });
  const response = (name: string) => badly({
    ...isOpenAI ? { name: badly(name) } : {},
    ...draw([
      () => isOpenAI ? { type: 'predicate', probability: probability() } : { type: 'noul', noul: probability(), ...isGemini ? confidence() : {} },
      () => ({ type: 'choice', ...confidence(), choice: badly(isOpenAI ? oneOf<unknown>(['yes', true, false]) : 'yes'), probabilities: isOpenAI ? badly(many(1 + pick(4), () => badly({ value: badly(oneOf<unknown>(['yes', 'no', true, 'true', 'c', false])), probability: probability() }))) : keyed(options().slice(0, 4)) }),
      () => {
        const keys = chance(95) ? levelKeys() : [...levelKeys(), ...chance(50) ? ['1.0', ' 7 ', '1e1', '', '-1'] : ['x']];
        return { type: 'score', ...confidence(), score: badly(probability()), ...isOpenAI
          ? { probabilities: badly(keys.map((_, index) => badly({ value: chance(97) ? index : oneOf<unknown>([1.5, '1', 7]), ...some({ label: [80, () => badly(text())] }), probability: probability() }))) }
          : { probabilities: keyed(keys), ...some({ legend: [isGemini ? 96 : 70, () => badly(Object.fromEntries(keys.filter(() => chance(90)).map(key => [key, isGemini ? badly(text()) : oneOf<unknown>([text(), structure(), null])])))] }) } };
      },
      ...isOpenAI ? rarely(25, [() => ({ type: 'refusal' })]) : [],
      ...rarely(2, [() => ({}), () => ({ type: 'other', confidence: 1 })]),
    ]) as object,
  });
  const usage = () => badly(isGemini
    ? some({ total_input_tokens: [90, tokens], total_cached_tokens: [50, tokens], total_output_tokens: [90, tokens] })
    : some({ input_tokens: [90, tokens], output_tokens: [90, tokens], input_tokens_details: [50, () => badly(some({ cached_tokens: [80, tokens], cache_write_tokens: [50, tokens] }))] }));
  const blocked = isGemini && chance(12);
  const answers = names(true).map(name => [name, response(name)] as const);
  return {
    ...some({ model: [80, () => badly('upstream-model')], usage: [80, usage] }),
    ...blocked ? { prompt_feedback: { block_reason: badly('SAFETY'), ...some({ block_reason_message: [50, () => badly('too bold')] }) } } : some({ prompt_feedback: [5, () => oneOf<unknown>([{}, null])] }),
    ...blocked && chance(90) ? some({ answers: [50, () => ({})] }) : { answers: badly(isOpenAI ? answers.map(([, value]) => value) : Object.fromEntries(answers)) },
  };
};

// --- multipart ---

const IMAGES = ['\x89PNG\r\n\x1a\nrest', '\xff\xd8\xffrest', '\xff\xd8\xff', '\x89PNG\r\n\x1a\n'];
const multipart = () => {
  const partNames = many(pick(4), index => chance(95) ? `p${index}` : oneOf(['', 'request', 'p0']));
  const asset = (part: string) => badly({ ...some({ type: [50, () => badly('image')], format: [30, () => badly(oneOf(['png', 'jpg']))], data_base64: [10, () => PNG] }), part: badly(part) });
  const entries = partNames.filter(() => chance(96)).map((name, index) => [chance(97) ? REFERENCES[index]! : ' ', asset(chance(97) ? name : 'p0')]);
  if (chance(30)) entries.push(['photo', { data_base64: PNG, format: 'png' }]);
  const { assets, ...rest } = systemOne() as any;
  const body = badly({ model: 'model', ...rest, ...partNames.length > 0 || chance(50) ? { assets: badly(Object.fromEntries(entries)) } : assets === undefined ? {} : { assets } });
  const type = (types: readonly string[]) => some({ contentType: [60, () => chance(97) ? oneOf(types) : oneOf(['text/plain', '', 'x', 'image/webp'])] });
  const bytes = chance(98) ? Buffer.from((chance(5) ? '\ufeff' : '') + realize(body ?? null), 'utf8').toString('latin1') : oneOf(['{', '"\xff"', '']);
  const isText = chance(50);
  const parts: any[] = [
    { name: chance(98) ? 'request' : 'body', ...type(['application/json', 'Application/JSON; charset=utf-8', 'application/x+json']), ...isText ? { text: Buffer.from(bytes, 'latin1').toString('utf8') } : { bytes } },
    ...partNames.map(name => ({ name, ...type(['image/png', 'image/jpeg', 'IMAGE/JPG ; a=b', 'application/octet-stream']), ...chance(97) ? { bytes: chance(98) ? oneOf(IMAGES) : 'GIF89a' } : { text: 'x' } })),
  ];
  return chance(99) ? parts : [];
};
const multipartOf = (parts: readonly any[]) => parts.map(({ name, contentType, text: value, bytes }) => ({ name, ...contentType === undefined ? {} : { contentType }, value: value ?? { name: 'file', mediaType: contentType ?? 'text/plain', bytes: new Uint8Array(Buffer.from(bytes, 'latin1')) } }));

const attempt = (run: () => any): any => {
  try {
    return { value: run() };
  } catch (error: any) {
    return { error: error.message };
  }
};
const cases: any[] = [];
const replay = (entry: any, target: Protocol, parse: () => any): void => {
  cases.push(entry);
  const parsed = attempt(parse);
  if (parsed.error !== undefined) {
    entry.error = parsed.error;
    return;
  }
  const { model, request: canonical } = parsed.value;
  entry.model = model;
  entry.incompatibility = decisionRequestIncompatibility(target, canonical);
  if (entry.incompatibility === null) entry.payload = copy(serializeDecisionRequest(target, 'other-model', canonical));
};
for (const source of PROTOCOLS) for (const target of PROTOCOLS) for (let index = 0; index < count; index++) {
  const body = parseJSONWithRawNumbers(realize(request(source) ?? null));
  replay({ source, target, body: copy(body) }, target, () => parseDecisionRequest(source, body));

  const received = parseJSONWithRawNumbers(realize(answer(target)));
  const entry: any = { upstream: target, client: source, answer: copy(received) };
  cases.push(entry);
  const read = attempt(() => parseDecisionResponse(target, received));
  if (read.error !== undefined) {
    entry.error = read.error;
    continue;
  }
  entry.usage = read.value.usage;
  entry.result = copy(attempt(() => renderDecisionResponse(source, read.value)));
}
for (const target of PROTOCOLS) for (let index = 0; index < count; index++) {
  const parts = multipart();
  replay({ target, parts }, target, () => parseSystemOneMultipartRequest(multipartOf(parts)));
}

const file = process.argv[4] ?? join(repoRoot, 'crates/libs/translate/tests/decision.generated.json');
writeFileSync(file, `[\n${cases.map(value => JSON.stringify(value)).join(',\n')}\n]\n`);
const outcomes: Record<string, number> = {};
for (const { error, incompatibility, result, upstream } of cases) {
  const key = (error ?? incompatibility ?? result?.error ?? (upstream === undefined ? 'ok request' : 'ok answer')).replaceAll(/\d+/g, 'N').replaceAll(/"[^"]*"/g, '"…"');
  outcomes[key] = (outcomes[key] ?? 0) + 1;
}
console.log(Object.entries(outcomes).sort((a, b) => b[1] - a[1]).map(([key, value]) => `${value} ${key.slice(0, 120)}`).join('\n'));
