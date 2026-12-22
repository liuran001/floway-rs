// Upstream failures reaching the client: status and headers pass through,
// JSON error bodies stay JSON, non-JSON bodies are wrapped in the client
// protocol's error envelope with the original text preserved.

import { bearer, createApiKey, createCustomUpstream, modelList } from '../lib/fixtures.mjs';

const MODELS = ['err-429', 'err-500-text', 'err-400-json', 'err-mid-stream'];

const upstream = req => {
  if (req.method === 'GET' && req.path === '/v1/models') return modelList(...MODELS);
  if (req.method !== 'POST' || req.path !== '/v1/chat/completions') return undefined;
  switch (req.body?.model) {
    case 'err-429':
      return {
        status: 429,
        headers: { 'retry-after': '7', 'x-ratelimit-remaining-requests': '0' },
        json: { error: { message: 'Rate limit reached for requests', type: 'requests', code: 'rate_limit_exceeded' } },
      };
    case 'err-500-text':
      return { status: 500, text: 'upstream exploded: database unavailable' };
    case 'err-400-json':
      return { status: 400, json: { error: { message: "Invalid value for 'temperature'", type: 'invalid_request_error', param: 'temperature', code: null } } };
    case 'err-mid-stream':
      return {
        chunks: [
          `data: ${JSON.stringify({ id: 'chatcmpl-x', object: 'chat.completion.chunk', created: 1_700_000_000, model: 'err-mid-stream', choices: [{ index: 0, delta: { role: 'assistant', content: 'partial' }, finish_reason: null }] })}\n\n`,
          'data: {"truncated":',
        ],
        headers: { 'content-type': 'text/event-stream' },
      };
    default:
      return undefined;
  }
};

const seed = async (admin, { mockUrl }) => {
  await createCustomUpstream(admin, mockUrl);
  await createApiKey(admin);
};

const chat = (model, stream = false) => ({
  name: `chat ${model}${stream ? ' stream' : ''}`,
  method: 'POST',
  path: '/v1/chat/completions',
  headers: bearer(),
  body: { model, stream, messages: [{ role: 'user', content: 'hi' }] },
});

const messages = model => ({
  name: `messages ${model}`,
  method: 'POST',
  path: '/v1/messages',
  headers: { 'x-api-key': 'sk-parity-key', 'anthropic-version': '2023-06-01' },
  body: { model, max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] },
});

export default [
  {
    name: 'upstream-errors/chat',
    upstream,
    seed,
    // How a runtime describes a failure of its own: stacks, the names and
    // texts of its JSON parser's errors, and how long that makes the answer.
    volatile: ['**.error.provider_specific_fields', 'db.request_logs.4.admin_meta_json'],
    steps: [chat('err-429'), chat('err-500-text'), chat('err-400-json'), chat('err-429', true), chat('err-mid-stream', true)],
  },
  {
    name: 'upstream-errors/translated',
    upstream,
    seed,
    steps: [messages('err-429'), messages('err-500-text'), messages('err-400-json')],
  },
];
