// What clients of every kind ask, of upstreams that vendor packages serve.

import { ts } from '../translate/setup.mts';
import { connected, generation } from './chat.mts';
import { audio, decision, rerank } from './dialects.mts';
import { chance, many, oneOf, some, type Model, type Suite } from './harness.mts';
import { images } from './images.mts';
import { search } from './search.mts';
import { text } from './text.mts';

type Any = any;

export interface Vendor {
  registration: Any;
  /** The configuration of an upstream and whatever else is not as usual. */
  upstream: (id: string) => { config: unknown; [more: string]: unknown };
  /** The address of a request as suites know it, which tell operations by its end. */
  known: (url: string) => string;
}

const RULES = [
  { key: 'x-thing', value: null }, { key: 'User-Agent', value: null }, { key: 'x-thing', value: 'own' }, { key: 'x-other', value: ' caf\u00e9\t' }, { key: 'anthropic-version', value: '2020-01-01' },
  { key: 'x-other', value: '' }, { key: 'accept', value: null }, { key: 'x-goog-user-project', value: 'p' },
];
const once = (rules: { key: string; value: string | null }[]) =>
  rules.filter(({ key, value }, at) => value !== null || !rules.slice(0, at).some(other => other.key === key && other.value === null));
const PATHS: [string, string][] = [
  ['/completions', '/own/complete'], ['/chat/completions', '/v2/chat'], ['/responses', '/own/responses/'], ['/messages', '/anthropic/msg'], ['/v1beta/models', '/gemini/v1/models'],
  ['/embeddings', '/embed?x=1'], ['/alpha/search', '/find'], ['/images/generations', '/draw'], ['/images/edits', '/redraw'], ['/audio/transcriptions', '/hear'],
];
const custom: Vendor = {
  registration: (await ts('../upstreams/custom/runtime/src/index.ts')).customUpstreamRegistration,
  upstream: id => ({
    config: {
      baseUrl: `https://${id}.example${oneOf(['', '/', '/api', '/api//'])}`, apiKey: chance(80) ? ` key-${id} ` : '', endpoints: {}, ingressHeadersRules: once(many(4, () => oneOf(RULES))),
      modelsFetch: { enabled: false, authStyle: 'bearer' }, ...id === 'u3' ? { openaiResponsesRetentionSeconds: 315_360_000 } : {},
      ...some({ openaiResponsesWebSocket: [60, () => true], pathOverrides: [70, () => Object.fromEntries(PATHS.filter(() => chance(40)))] }),
    },
  }),
  known: url => {
    for (const [name, path] of PATHS) {
      const [, rest] = url.split(path);
      if (rest !== undefined) return `https://up.example/v1${name}${rest === '' || rest.startsWith('/') || rest.startsWith(':') ? rest : `/${rest}`}`;
    }
    return url;
  },
};

const azure: Vendor = {
  registration: (await ts('../upstreams/azure/runtime/src/index.ts')).azureUpstreamRegistration,
  upstream: id => ({
    config: {
      endpoint: `https://${id}.${oneOf([
        'openai.azure.com', 'openai.azure.com/', 'services.ai.azure.com', 'services.ai.azure.com/api/projects/p%20q', 'openai.azure.com/openai/v1/', 'services.ai.azure.com/anthropic/v1', 'openai.azure.com/under/openai/v1',
      ])}`,
      apiKey: `key-${id}`,
    },
  }),
  known: url => url.replace(/\?api-version=.*$/, ''),
};

const VENDORS: Record<string, Vendor> = { custom, azure };

/** Messages on a client's WebSocket to the same upstreams. */
export const connectedVendor = (name: string): Suite => {
  const { upstream, registrations } = vendor(name);
  const suite = connected();
  const known = (url: string) => VENDORS[name === 'custom' ? 'azure' : 'custom']!.known(VENDORS[name]!.known(url));
  return {
    ...suite, registrations: registrations!, upstream: upstream!,
    vary: model => ({ options: {}, ...suite.vary?.(model) }),
    answer: (sent, body) => suite.answer({ ...sent, url: known(sent.url) }, body),
  };
};

/** Requests of every suite to one set of upstreams, all but the last of which are the vendor's. */
export const vendor = (name: string): Suite => {
  const { registration, upstream, known } = VENDORS[name]!;
  const other = name === 'custom' ? 'azure' : 'custom';
  const suites = [generation('openaiChatCompletions'), generation('anthropicMessages'), generation('geminiGenerateContent'), generation('openaiResponses'), text, images, audio, rerank, decision, search];
  const owners = new Map<string, Suite>();
  const models: Model[] = [];
  for (const suite of suites) {
    for (const model of suite.models) {
      if (owners.has(model.id)) continue;
      owners.set(model.id, suite);
      models.push(model);
    }
  }
  let asked = suites[0]!;
  return {
    models,
    vary: model => ({ options: {}, ...owners.get(model.id)!.vary?.(model) }),
    rules: suites[0]!.rules!,
    before: () => {
      asked = oneOf(suites);
      return asked.before?.() ?? [];
    },
    request: () => asked.request(),
    received: response => asked.received?.(response),
    answer: (sent, body) => asked.answer({ ...sent, url: VENDORS[name]!.known === known && !sent.url.startsWith('https://u4.') ? known(sent.url) : VENDORS[other]!.known(sent.url) }, body),
    registrations: [registration, VENDORS[other]!.registration],
    upstream: id => id === 'u4' ? { kind: other, ...VENDORS[other]!.upstream(id) } : { kind: name, ...upstream(id) },
  };
};
export const vendors = Object.keys(VENDORS);
