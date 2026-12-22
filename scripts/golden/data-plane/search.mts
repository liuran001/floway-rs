// OpenAI Codex' search.

import { raw } from '../translate/random.mts';
import { outside, SEARCH_CONFIGS } from './chat.mts';
import { answerJson, chance, many, oneOf, OPENAI_ERRORS, pick, prose, refusal, some, type Answer, type Suite } from './harness.mts';

const url = () => oneOf(['https://a.example/p', 'https://a.example/p', 'https://b.example/#x', 'HTTP://B.example/q?x=1', 'ftp://x', 'turn0search1', '']);
const entries = (made: () => unknown) => () => chance(4) ? oneOf<unknown>([null, 'x', {}, 7]) : chance(6) ? [oneOf<unknown>([null, 5, 'x', {}])] : many(1 + pick(3), made);
/** What a model or Codex asks for. */
export const commands = () => some({
  search_query: [60, entries(() => ({ q: oneOf([prose(), 'weather', 'x', '']), ...some({ recency: [30, () => oneOf<unknown>([7, 0, -1, 1.5, '7'])], domains: [30, () => oneOf<unknown>([['a.example'], ['a.example', 'b.example'], [], 'a.example', [5]])] }) }))],
  open: [30, entries(() => ({ ref_id: url(), ...some({ lineno: [15, () => 4] }) }))],
  find: [30, entries(() => ({ ref_id: url(), pattern: oneOf(['the', 'fox', 'ö', '', 'nothing here']) }))],
  image_query: [3, () => [{ q: 'cat' }]], click: [3, () => [{ ref_id: 'x', id: 1 }]], weather: [3, () => []], time: [2, () => [{ utc_offset: '+03:00' }]],
  response_length: [30, () => oneOf(['short', 'medium', 'long', 'huge'])],
});
const wrong = <T>(value: () => T) => () => chance(4) ? oneOf<unknown>([null, 7, 1.5, 'x', true, {}, [], [7]]) : value();
const settings = () => some({
  filters: [50, wrong(() => some({ allowed_domains: [50, wrong(() => oneOf([['a.example'], ['b.example', 'c.example'], []]))], blocked_domains: [40, wrong(() => ['b.example'])], other: [10, () => 1] }))],
  user_location: [40, wrong(() => some({ type: [80, wrong(() => 'approximate')], city: [50, wrong(() => 'Paris')], region: [20, wrong(() => 'IDF')], country: [70, wrong(() => 'FR')], timezone: [30, wrong(() => 'Europe/Paris')] }))],
  search_context_size: [50, wrong(() => oneOf(['low', 'medium', 'high']))],
  image_settings: [20, wrong(() => some({ max_results: [80, wrong(() => oneOf([3, 0, -1, -1.5]))], caption: [50, wrong(() => true)] }))],
  allowed_callers: [20, wrong(() => oneOf([['direct'], ['direct', 'shell'], ['me']]))],
  external_web_access: [30, wrong(() => oneOf([true, false, 'cached', 'live', 'dead']))],
  more: [10, () => ({ a: raw('1.0') })],
});

const BAD = ['', '{', 'null', '[]', '7', '{}', '"text"'];
const pass = (upstream: string, model: string) => `passthrough_openai_search = 1, alpha_search_upstream_id = '${upstream}', alpha_search_model = '${model}'`;
export const search: Suite = {
  models: [
    { id: 'to-search', kind: 'generation', endpoints: { openaiResponses: {} } },
    { id: 'to-other', kind: 'generation', endpoints: { openaiChatCompletions: {} } },
    { id: 'to-embed', kind: 'embedding', endpoints: { openaiEmbeddings: {} } },
  ],
  before: () => chance(15) ? [`UPDATE search_config SET ${chance(80) ? SEARCH_CONFIGS[0] : oneOf(SEARCH_CONFIGS)}, ${chance(50) ? 'passthrough_openai_search = 0' : pass(oneOf(['u1', 'u2', 'u2', 'u3', 'u4', 'gone']), oneOf(['to-search', 'to-search', 'to-search', 'to-other', 'to-embed', 'gone', 'u1/to-search']))}`] : [],
  request: () => ({
    path: oneOf(['/v1/alpha/search', '/alpha/search']),
    body: chance(5) ? oneOf(BAD) : some({
      // TypeScript puts the fields it knows first.
      id: [60, wrong(() => 'session')], commands: [92, wrong(commands)], settings: [60, wrong(settings)],
      model: [40, () => 'gpt-5'], input: [30, () => [{ type: 'message', role: 'user', content: prose() }]], more: [10, () => raw('1.50')],
    }),
    headers: chance(30) ? [['X-Codex-Turn-Metadata', '{"turn":1}']] : [],
  }),
  answer: (sent, body): Answer => {
    if (/^https:\/\/api\.tavily\.com\//.test(sent.url)) return outside(sent.url, body);
    if (chance(20)) return refusal(OPENAI_ERRORS);
    return chance(12) ? answerJson(oneOf(['', 'null', '[1]', '7', 'text', '{"broken":']))
      : chance(8) ? { headers: [['content-type', oneOf(['text/plain', 'image/png'])]], chunks: ['cGxhaW4='] }
        : answerJson({ encrypted_output: oneOf([null, 'x']), output: prose(), ...some({ n: [20, () => raw('1.0')] }) });
  },
};
