// Seeding helpers and upstream reply builders shared by scenarios.

export const API_KEY = 'sk-parity-key';

/** Admin client for the target being seeded (x-floway-admin-key). */
export const adminClient = (baseUrl, adminKey) => {
  const call = async (method, path, body) => {
    const response = await fetch(`${baseUrl}${path}`, {
      method,
      headers: { 'x-floway-admin-key': adminKey, ...(body === undefined ? {} : { 'content-type': 'application/json' }) },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    if (!response.ok) throw new Error(`seed ${method} ${path} failed with ${response.status}: ${text}`);
    return text ? JSON.parse(text) : null;
  };
  return {
    get: path => call('GET', path),
    post: (path, body) => call('POST', path, body),
    patch: (path, body) => call('PATCH', path, body),
    put: (path, body) => call('PUT', path, body),
    delete: path => call('DELETE', path),
  };
};

/** A `custom` upstream pointed at the parity mock. */
export const createCustomUpstream = (admin, mockUrl, overrides = {}) => admin.post('/api/upstreams', {
  kind: 'custom',
  name: overrides.name ?? 'Parity mock',
  hue: 210,
  config: {
    baseUrl: mockUrl,
    apiKey: 'sk-upstream-secret',
    endpoints: { openaiChatCompletions: {} },
    ingressHeadersRules: [],
    modelsFetch: { enabled: true, authStyle: 'bearer', endpoint: '/v1/models' },
    ...overrides.config,
  },
  option_overrides: overrides.option_overrides ?? {},
  proxy_fallback_list: [],
});

export const createApiKey = (admin, overrides = {}) => admin.post('/api/keys', {
  name: 'parity',
  key_source: 'custom',
  custom_key: API_KEY,
  ...overrides,
});

export const bearer = (key = API_KEY) => ({ authorization: `Bearer ${key}` });

export const modelList = (...ids) => ({
  json: { object: 'list', data: ids.map(id => ({ id, object: 'model', created: 1_700_000_000, owned_by: 'parity' })) },
});

/** OpenAI Chat Completions stream for a plain text answer. */
export const chatCompletionStream = ({ model, text, id = 'chatcmpl-parity', usage = { prompt_tokens: 7, completion_tokens: 3, total_tokens: 10 } }) => ({
  sse: [
    { id, object: 'chat.completion.chunk', created: 1_700_000_000, model, choices: [{ index: 0, delta: { role: 'assistant', content: '' }, finish_reason: null }] },
    ...[...text].reduce((parts, ch, i) => (i % 4 === 0 ? [...parts, ch] : [...parts.slice(0, -1), parts.at(-1) + ch]), [])
      .map(piece => ({ id, object: 'chat.completion.chunk', created: 1_700_000_000, model, choices: [{ index: 0, delta: { content: piece }, finish_reason: null }] })),
    { id, object: 'chat.completion.chunk', created: 1_700_000_000, model, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] },
    { id, object: 'chat.completion.chunk', created: 1_700_000_000, model, choices: [], usage },
    '[DONE]',
  ],
});
