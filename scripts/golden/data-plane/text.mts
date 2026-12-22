// Embeddings and legacy completions.

import { raw } from '../translate/random.mts';
import { answerEvents, answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, prose, refusal, some, sse, word, type Suite } from './harness.mts';

const COUNTS = [0, 3, 12, 250];
const usage = (output: boolean) => oneOf<() => unknown>([
  () => ({ prompt_tokens: oneOf(COUNTS), ...(output ? { completion_tokens: oneOf(COUNTS) } : {}), total_tokens: oneOf(COUNTS) }),
  () => ({
    prompt_tokens: oneOf([100, 20]), ...(output ? { completion_tokens: 10 } : {}), ...some({ total_tokens: [70, () => oneOf([110, 140, 30])] }),
    prompt_tokens_details: oneOf([null, {}, { cached_tokens: oneOf([0, 30, 100]) }, { cached_tokens: 30, cache_write_tokens: 5 }, { cached_tokens: 'x' }]),
  }),
  () => ({ prompt_tokens: 100, completion_tokens: 10, total_tokens: 110, prompt_cache_hit_tokens: oneOf([0, 40]), prompt_cache_miss_tokens: 60 }),
  () => null,
  () => ({}),
])();
const tier = () => some({ service_tier: [30, () => oneOf(['priority', 'default', 'flex', null])] });

const embeddings = (body: any) => chance(18) ? refusal(OPENAI_ERRORS)
  : chance(6) ? answerJson(oneOf(['', 'null', '[1]', '7', '{"broken":']))
    : answerJson({ object: 'list', model: body.model, data: [{ object: 'embedding', index: 0, embedding: oneOf([[0.1, raw('1.0e-7')], 'AAAA']) }], ...some({ usage: [85, () => usage(false)] }) });

const choice = (text: string, finish: string | null = null) => ({ text, index: 0, logprobs: null, finish_reason: finish });
const completions = (body: any) => {
  if (chance(18)) return refusal(OPENAI_ERRORS);
  const id = chance(90) ? { id: oneOf(['cmpl-up', 7, null]) } : {};
  const head = { ...id, object: 'text_completion', created: 1, model: body.model };
  if (body.stream !== true || chance(5)) {
    return chance(6) ? answerJson(oneOf(['', 'null', '[1]', '{"broken":'])) : answerJson({ ...head, choices: [choice(prose(), 'stop')], ...some({ usage: [85, () => usage(true)] }), ...tier() });
  }
  const events: unknown[] = many(pick(6), at => ({ ...head, choices: [choice(word())], ...(at === 0 ? tier() : {}), ...some({ usage: [30, () => null] }) }));
  if (chance(90)) events.push({ ...head, choices: [choice('', 'stop')], ...tier() });
  if (chance(85)) events.push({ ...head, choices: [], usage: usage(true), ...tier() });
  // What follows an error TypeScript reads as far as it gets.
  if (chance(8)) events.splice(pick(events.length + 1), events.length, oneOf<unknown>([{ error: { message: 'late', type: 'server_error' } }, { error: 'x' }]));
  if (chance(8)) events.splice(pick(events.length + 1), 0, oneOf<unknown>([': comment\n\n', 'data: nonsense\n\n', 'data: [1]\n\n']));
  return answerEvents(sse(events, chance(90)));
};

const BAD = ['', ' ', '{', 'null', '[]', '7', '{}', '{"model":null}', '{"model":7,"input":"x"}', '{"model":""}', '{"model":" embed-a "}', '\ufeff{"model":"embed-a"}', '"text"'];
export const text: Suite = {
  models: [
    ...['embed-a', 'embed-b'].map(id => ({ id, kind: 'embedding', endpoints: { openaiEmbeddings: {} } })),
    { id: 'embed-none', kind: 'embedding', endpoints: {} },
    ...['text-a', 'text-b'].map(id => ({ id, kind: 'generation', endpoints: { openaiCompletions: {}, openaiChatCompletions: {} } })),
    { id: 'chat-only', kind: 'generation', endpoints: { openaiChatCompletions: {} } },
    { id: 'image-only', kind: 'generation', endpoints: { openaiCompletions: {} }, generation: { modalities: { input: ['text'], output: ['image'] } } },
  ],
  request: () => {
    const embeds = chance(45);
    const path = embeds ? oneOf(['/v1/embeddings', '/embeddings']) : oneOf(['/v1/completions', '/completions']);
    if (chance(7)) return { path, body: oneOf(BAD) };
    const model = chance(88) ? oneOf(embeds ? ['embed-a', 'embed-b', 'alias'] : ['text-a', 'text-b']) : oneOf(['embed-none', 'chat-only', 'image-only', 'gone', 'alias', 'text-a', 'embed-a']);
    return {
      path,
      body: embeds ? { model, input: oneOf<unknown>([prose(), [prose(), 'b'], [1, 2, raw('3.0')]]), ...some({ dimensions: [30, () => raw('256.0')], encoding_format: [30, () => 'base64'], stream: [5, () => true] }) }
        : {
          model, prompt: prose(),
          ...some({
            stream: [70, () => oneOf([true, true, true, false, null, 'true'])], temperature: [30, () => raw('1.0')], n: [20, () => 2],
            stream_options: [40, () => oneOf([null, {}, { include_usage: true }, { include_usage: false, other: 1 }, { include_usage: 1 }])],
          }),
        },
    };
  },
  answer: (sent, body) => sent.url.endsWith('/embeddings') ? embeddings(body) : completions(body),
};
