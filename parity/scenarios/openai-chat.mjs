// OpenAI Chat Completions through a `custom` upstream: catalog, plain and
// streamed answers, and the authentication failures a client can hit.

import { bearer, chatCompletionStream, createApiKey, createCustomUpstream, modelList } from '../lib/fixtures.mjs';

const MODEL = 'mock-model';

const upstream = req => {
  if (req.method === 'GET' && req.path === '/v1/models') return modelList(MODEL);
  if (req.method === 'POST' && req.path === '/v1/chat/completions') {
    return chatCompletionStream({ model: MODEL, text: 'Hello from the parity mock.' });
  }
  return undefined;
};

const seed = async (admin, { mockUrl }) => {
  await createCustomUpstream(admin, mockUrl);
  await createApiKey(admin);
};

const chat = (name, body, headers = bearer()) => ({
  name,
  method: 'POST',
  path: '/v1/chat/completions',
  headers,
  body,
});

export default [
  {
    name: 'openai-chat/models',
    upstream,
    seed,
    steps: [
      { name: 'v1 models', path: '/v1/models', headers: bearer() },
      { name: 'bare models alias', path: '/models', headers: bearer() },
    ],
  },
  {
    name: 'openai-chat/non-stream',
    upstream,
    seed,
    steps: [chat('chat', { model: MODEL, messages: [{ role: 'user', content: 'hello' }] })],
  },
  {
    name: 'openai-chat/stream',
    upstream,
    seed,
    steps: [chat('chat stream', { model: MODEL, stream: true, messages: [{ role: 'user', content: 'hello' }] })],
  },
  {
    name: 'openai-chat/auth-errors',
    upstream,
    seed,
    steps: [
      chat('missing key', { model: MODEL, messages: [{ role: 'user', content: 'hi' }] }, {}),
      chat('unknown key', { model: MODEL, messages: [{ role: 'user', content: 'hi' }] }, bearer('sk-not-a-key')),
      chat('admin key on data plane', { model: MODEL, messages: [{ role: 'user', content: 'hi' }] }, bearer('parity-admin')),
      chat('unknown model', { model: 'no-such-model', messages: [{ role: 'user', content: 'hi' }] }),
    ],
  },
];
