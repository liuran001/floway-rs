// What clients of every kind ask, of upstreams that vendor packages serve.

import { ts } from '../translate/setup.mts';
import { connected, generation } from './chat.mts';
import { audio, decision, rerank } from './dialects.mts';
import { chance, chunked, many, oneOf, some, type Answer, type Model, type Sent, type Suite } from './harness.mts';
import { images } from './images.mts';
import { search } from './search.mts';
import { text } from './text.mts';
import { config as claudeConfig, quotaHeaders, state as claudeState, told } from '../upstreams/claude-code.mts';
import { accountAnswer as kimiAccountAnswer, state as kimiState } from '../upstreams/kimi-code.mts';
import { accountAnswer } from '../upstreams/ollama.mts';
import { credentials, tokenAnswer } from '../upstreams/vertex.mts';

type Any = any;

export interface Vendor {
  registration: Any;
  /** The configuration of an upstream and whatever else is not as usual. */
  upstream: (id: string) => { config: unknown; [more: string]: unknown };
  /** The address of a request as suites know it, which tell operations by its end. */
  known: (url: string) => string;
  /** What is not as usual about a model of the vendor's. */
  vary?: (model: Model) => object;
  /** Whether it serves nothing but generation. */
  isGeneration?: boolean;
  /** What the vendor sends instead of the answer that a suite made. */
  reshaped?: (url: string, answer: Answer) => Answer;
  /** Answers to what the vendor asks on its own. */
  aside?: (sent: Sent) => Answer | undefined;
}

const textOf = ({ chunks = [] }: Answer) => Buffer.concat(chunks.map(chunk => Buffer.from(chunk, 'base64'))).toString();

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

/** The events of a stream, each by its line. */
const respelled = (text: string, respell: (event: Any) => void) => text.split('\n').map(line => {
  if (!line.startsWith('data:') || !line.includes('{')) return line;
  try {
    const event = JSON.parse(line.slice(5));
    respell(event);
    return `data: ${JSON.stringify(event)}`;
  } catch { return line; }
}).join('\n');
const cloudflare: Vendor = {
  registration: (await ts('../upstreams/cloudflare/runtime/src/index.ts')).cloudflareUpstreamRegistration,
  upstream: id => ({ config: { accountId: oneOf([id, ` ${id}_A-1 `]), apiKey: `key-${id}` } }),
  known: url => url.replace(/\/client\/v4\/accounts\/[^/]*\/ai/, '').replace(/\/run\/.*$/, '/audio/transcriptions'),
  reshaped: (url, answer) => {
    if ((answer.status ?? 200) !== 200 || answer.chunks === undefined) return answer;
    const text = textOf(answer);
    if (url.endsWith('/chat/completions')) {
      let count = 0;
      return { ...answer, chunks: chunked(respelled(text, event => {
        if (chance(70) && Array.isArray(event.choices)) event.usage = chance(10) ? null : { prompt_tokens: 3, completion_tokens: ++count, total_tokens: 3 + count };
        for (const { delta } of event.choices ?? []) {
          for (const field of ['content', 'reasoning_content', 'reasoning']) if (delta?.[field] !== undefined && chance(30)) delta[field] = oneOf<unknown>([1, 2.5, true, -0, 1e21, delta[field]]);
        }
      })) };
    }
    if (url.endsWith('/responses') && chance(85)) {
      const last = text.split('\n').filter(line => line.startsWith('data:') && line.includes('"response":')).at(-1);
      if (last === undefined) return answer;
      let whole: string;
      try { whole = JSON.stringify(JSON.parse(last.slice(5)).response); } catch { return answer; }
      const type = oneOf(['application/json', 'application/json; charset=utf-8', 'text/plain', '']);
      return { ...answer, headers: [...type === '' ? [] : [['content-type', type]] as [string, string][], ...(answer.headers ?? []).filter(([name]) => name !== 'content-type')], chunks: chunked(whole) };
    }
    if (url.includes('/run/') && chance(70)) {
      let result: unknown;
      try { result = JSON.parse(text); } catch { return answer; }
      return { ...answer, chunks: chunked(JSON.stringify({ result: chance(90) ? result : oneOf<unknown>([null, 'text', { text: 5 }, []]), success: true, errors: [], messages: [] })) };
    }
    return answer;
  },
};

const ollama: Vendor = {
  registration: (await ts('../upstreams/ollama/runtime/src/index.ts')).ollamaUpstreamRegistration,
  upstream: id => ({ config: { baseUrl: `https://${id}.example${oneOf(['', '/', '/api//'])}`, ...some({ apiKey: [80, () => ` key-${id} `], cloudUsage: [80, () => chance(80)] }) } }),
  known: url => url,
  aside: accountAnswer,
};

const vertex: Vendor = {
  registration: (await ts('../upstreams/vertex/runtime/src/index.ts')).vertexUpstreamRegistration,
  upstream: id => ({
    config: { projectId: `project-${id}`, location: oneOf(['global', 'us', 'eu', 'us-east5']), credentials: JSON.stringify(credentials(id)) },
    state: chance(40) ? null : { accessToken: chance(20) ? null : { token: `kept-${id}`, expiresAt: Date.UTC(2026, 0, 2, 4, oneOf([0, 30]), 5.5) } },
  }),
  known: url => url.replace(/count-tokens:rawPredict$/, 'messages/count_tokens').replace(/[^/]*:streamRawPredict$/, 'messages').replace(/\/decisions$/, '/own/gemini-decisions'),
  vary: ({ id }) => some({ upstreamModelId: [20, () => `${oneOf(['google', 'anthropic', 'me ta'])}/${id}@1`] }),
  aside: tokenAnswer,
  reshaped: (_, answer) => chance(10) ? { status: 401, headers: [['content-type', 'application/json'], ['x-request-id', 'r']], chunks: chunked('{"error":{"code":401,"message":"Request had invalid authentication credentials.","status":"UNAUTHENTICATED"}}') } : answer,
};

const KIMI = ['openaiChatCompletions', 'openaiResponses', 'anthropicMessages'];
const kimiCode: Vendor = {
  registration: (await ts('../upstreams/kimi-code/runtime/src/index.ts')).kimiCodeUpstreamRegistration,
  upstream: id => ({ config: { region: oneOf(['china', 'overseas']), apiKey: chance(80) ? `key-${id}` : ` key-${id}\n` }, state: kimiState() }),
  known: url => url,
  vary: ({ id, endpoints }) => {
    const served = Object.entries(endpoints as object).filter(([key]) => KIMI.includes(key));
    const lanes = { standardModelId: id, fastModelId: `${id}-highspeed` };
    const upstreamData = oneOf<object>([lanes, lanes, { standardModelId: id }, { fastModelId: lanes.fastModelId }]);
    return { upstreamData, endpoints: served.length > 0 ? Object.fromEntries(served) : { [oneOf(KIMI)]: {} } };
  },
  isGeneration: true,
  aside: kimiAccountAnswer,
};

const JSON_TYPE: [string, string] = ['content-type', 'application/json'];
const claudeError = (status: number, type: string, message: string): Answer => ({ status, headers: [JSON_TYPE, ['request-id', 'r']], chunks: chunked(JSON.stringify({ type: 'error', error: { type, message } })) });
const CLAUDE_REFUSALS = [
  () => claudeError(401, 'authentication_error', 'Invalid bearer token'), () => claudeError(401, 'authentication_error', 'Invalid bearer token'), () => claudeError(429, 'rate_limit_error', 'Slow down'),
  () => claudeError(400, 'invalid_request_error', 'This organization has been DISABLED.'), () => claudeError(403, 'permission_error', 'OAuth authentication is currently not allowed for this organization.'),
  () => claudeError(403, 'invalid_request_error', 'This organization has been disabled.'), (): Answer => ({ status: 403, headers: [['content-type', 'text/html']], chunks: chunked('<html>blocked</html>') }),
  (): Answer => ({ status: 400, headers: [['content-type', 'text/plain']], chunks: chunked('{"error":{"type":"invalid_request_error","message":"organization has been disabled"}}') }),
];
const claudeCode: Vendor = {
  registration: (await ts('../upstreams/claude-code/runtime/src/index.ts')).claudeCodeUpstreamRegistration,
  upstream: id => ({ config: claudeConfig(), state: claudeState(`-${id}`, 95) }),
  known: url => url.replace(/\?beta=true$/, ''),
  vary: ({ id }) => ({ upstreamData: { upstreamModelId: chance(50) ? id : `${id}-20250929` }, endpoints: { anthropicMessages: {} } }),
  isGeneration: true,
  aside: sent => {
    const answer = told(sent);
    return answer?.chunks === undefined ? answer : { ...answer, chunks: answer.chunks.map(chunk => Buffer.from(chunk).toString('base64')) };
  },
  reshaped: (_, answer) => {
    const made = chance(12) ? oneOf(CLAUDE_REFUSALS)() : answer;
    return made.fails === undefined && chance(50) ? { ...made, headers: [...made.headers ?? [], ...quotaHeaders()] } : made;
  },
};

const VENDORS: Record<string, Vendor> = { custom, azure, cloudflare, ollama, vertex, 'kimi-code': kimiCode, 'claude-code': claudeCode };
/** What the upstream of a vendor answers, by the suite that asked. */
const answered = (vendor: Vendor, suite: Suite, sent: Parameters<Suite['answer']>[0], body: Any) => {
  const aside = vendor.aside?.(sent);
  if (aside !== undefined) return aside;
  const answer = suite.answer({ ...sent, url: vendor.known(sent.url) }, body);
  return vendor.reshaped?.(sent.url, answer) ?? answer;
};

/** Messages on a client's WebSocket to the same upstreams. */
export const connectedVendor = (name: string): Suite => {
  const { upstream, registrations } = vendor(name);
  const suite = connected();
  const other = VENDORS[name === 'custom' ? 'azure' : 'custom']!;
  return {
    ...suite, registrations: registrations!, upstream: upstream!,
    vary: model => ({ options: { openaiResponsesCompaction: 'native' }, ...suite.vary?.(model), ...VENDORS[name]!.vary?.(model) }),
    answer: (sent, body) => sent.url.startsWith('https://u4.') ? suite.answer({ ...sent, url: other.known(sent.url) }, body) : answered(VENDORS[name]!, suite, sent, body),
  };
};

/** Requests of every suite to one set of upstreams, all but the last of which are the vendor's. */
export const vendor = (name: string): Suite => {
  const { registration, upstream, vary, isGeneration = false } = VENDORS[name]!;
  const other = name === 'custom' ? 'azure' : 'custom';
  const suites = [generation('openaiChatCompletions'), generation('anthropicMessages'), generation('geminiGenerateContent'), generation('openaiResponses'), ...isGeneration ? [] : [text, images, audio, rerank, decision, search]];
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
    vary: model => ({ options: { openaiResponsesCompaction: 'native' }, ...owners.get(model.id)!.vary?.(model), ...vary?.(model) }),
    rules: suites[0]!.rules!,
    before: () => {
      asked = oneOf(suites);
      return asked.before?.() ?? [];
    },
    request: () => asked.request(),
    received: response => asked.received?.(response),
    answer: (sent, body) => answered(VENDORS[sent.url.startsWith('https://u4.') ? other : name]!, asked, sent, body),
    registrations: [registration, VENDORS[other]!.registration],
    upstream: id => id === 'u4' ? { kind: other, ...VENDORS[other]!.upstream(id) } : { kind: name, ...upstream(id) },
  };
};
export const vendors = Object.keys(VENDORS);
