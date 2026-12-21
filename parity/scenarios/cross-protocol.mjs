// Client protocols translated onto an upstream that only speaks OpenAI Chat
// Completions: Anthropic Messages, OpenAI Responses and Gemini
// generateContent, each plain and streamed.

import { bearer, chatCompletionStream, createApiKey, createCustomUpstream, modelList } from '../lib/fixtures.mjs';

const MODEL = 'mock-model';

const toolCallStream = {
  sse: [
    { id: 'chatcmpl-tools', object: 'chat.completion.chunk', created: 1_700_000_000, model: MODEL, choices: [{ index: 0, delta: { role: 'assistant', content: null, tool_calls: [{ index: 0, id: 'call_weather', type: 'function', function: { name: 'get_weather', arguments: '' } }] }, finish_reason: null }] },
    { id: 'chatcmpl-tools', object: 'chat.completion.chunk', created: 1_700_000_000, model: MODEL, choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: '{"city":' } }] }, finish_reason: null }] },
    { id: 'chatcmpl-tools', object: 'chat.completion.chunk', created: 1_700_000_000, model: MODEL, choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: '"Paris"}' } }] }, finish_reason: null }] },
    { id: 'chatcmpl-tools', object: 'chat.completion.chunk', created: 1_700_000_000, model: MODEL, choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] },
    { id: 'chatcmpl-tools', object: 'chat.completion.chunk', created: 1_700_000_000, model: MODEL, choices: [], usage: { prompt_tokens: 20, completion_tokens: 8, total_tokens: 28 } },
    '[DONE]',
  ],
};

const upstream = req => {
  if (req.method === 'GET' && req.path === '/v1/models') return modelList(MODEL);
  if (req.method === 'POST' && req.path === '/v1/chat/completions') {
    if (Array.isArray(req.body?.tools) && req.body.tools.length > 0) return toolCallStream;
    return chatCompletionStream({ model: MODEL, text: 'Translated answer.' });
  }
  return undefined;
};

const seed = async (admin, { mockUrl }) => {
  await createCustomUpstream(admin, mockUrl);
  await createApiKey(admin);
};

const weatherTool = {
  name: 'get_weather',
  description: 'Current weather for a city',
  input_schema: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'] },
};

const anthropic = (name, body, extra = {}) => ({
  name,
  method: 'POST',
  path: '/v1/messages',
  headers: { 'x-api-key': 'sk-parity-key', 'anthropic-version': '2023-06-01', ...extra },
  body,
});

const responses = (name, body) => ({ name, method: 'POST', path: '/v1/responses', headers: bearer(), body });

const gemini = (name, action, body) => ({
  name,
  method: 'POST',
  path: `/v1beta/models/${MODEL}:${action}`,
  headers: { 'x-goog-api-key': 'sk-parity-key' },
  body,
});

export default [
  {
    name: 'cross-protocol/anthropic-messages',
    upstream,
    seed,
    steps: [
      anthropic('plain', { model: MODEL, max_tokens: 64, system: 'Be brief.', messages: [{ role: 'user', content: 'hello' }] }),
      anthropic('stream', { model: MODEL, max_tokens: 64, stream: true, messages: [{ role: 'user', content: 'hello' }] }),
      ({ responses: earlier }) => anthropic('replay assistant content blocks', {
        model: MODEL,
        max_tokens: 64,
        messages: [
          { role: 'user', content: 'hello' },
          { role: 'assistant', content: earlier[0].json.content },
          { role: 'user', content: 'and again' },
        ],
      }),
      anthropic('tool use', { model: MODEL, max_tokens: 64, tools: [weatherTool], messages: [{ role: 'user', content: 'Weather in Paris?' }] }),
      anthropic('tool result turn', {
        model: MODEL,
        max_tokens: 64,
        tools: [weatherTool],
        messages: [
          { role: 'user', content: 'Weather in Paris?' },
          { role: 'assistant', content: [{ type: 'tool_use', id: 'toolu_1', name: 'get_weather', input: { city: 'Paris' } }] },
          { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'toolu_1', content: 'Sunny, 21C' }] },
        ],
      }),
    ],
  },
  {
    name: 'cross-protocol/anthropic-count-tokens',
    upstream,
    seed,
    steps: [
      { name: 'count tokens', method: 'POST', path: '/v1/messages/count_tokens', headers: { 'x-api-key': 'sk-parity-key', 'anthropic-version': '2023-06-01' }, body: { model: MODEL, messages: [{ role: 'user', content: 'How many tokens is this sentence?' }] } },
    ],
  },
  {
    name: 'cross-protocol/openai-responses',
    upstream,
    seed,
    steps: [
      responses('plain', { model: MODEL, input: 'hello', instructions: 'Be brief.' }),
      responses('stream', { model: MODEL, input: [{ role: 'user', content: [{ type: 'input_text', text: 'hello' }] }], stream: true }),
      ({ responses: earlier }) => responses('replay reasoning and output items', {
        model: MODEL,
        input: [
          { role: 'user', content: [{ type: 'input_text', text: 'hello' }] },
          ...earlier[0].json.output,
          { role: 'user', content: [{ type: 'input_text', text: 'and again' }] },
        ],
      }),
      responses('function call', {
        model: MODEL,
        input: 'Weather in Paris?',
        tools: [{ type: 'function', name: 'get_weather', parameters: weatherTool.input_schema }],
      }),
    ],
  },
  {
    name: 'cross-protocol/gemini',
    upstream,
    // responseId: 16 random bytes, base64url.
    idPatterns: [{ name: 'responseId', pattern: /^[A-Za-z0-9_-]{22}$/ }],
    seed,
    steps: [
      gemini('generateContent', 'generateContent', { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }),
      gemini('streamGenerateContent', 'streamGenerateContent?alt=sse', { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }),
    ],
  },
];
