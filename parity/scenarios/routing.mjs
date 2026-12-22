// Requests that reach no handler of their own: unknown paths, other methods,
// preflights.

import { API_KEY, bearer, createApiKey, createCustomUpstream, modelList } from '../lib/fixtures.mjs';

const upstream = req => (req.method === 'GET' && req.path === '/v1/models' ? modelList('mock-model') : undefined);

const send = (method, path, headers = {}) => ({ name: `${method} ${path} ${Object.keys(headers).join(' ')}`.trim(), method, path, headers });
const admin = { 'x-floway-admin-key': 'parity-admin' };
const preflight = { origin: 'https://app.example', 'access-control-request-method': 'POST' };

export default [
  {
    name: 'routing/unmatched',
    upstream,
    seed: async (client, { mockUrl }) => {
      await createCustomUpstream(client, mockUrl);
      await createApiKey(client);
    },
    steps: [
      send('POST', '/nowhere'),
      send('POST', '/nowhere', bearer()),
      send('POST', '/nowhere', bearer('sk-unknown')),
      send('POST', '/nowhere', admin),
      send('POST', '/nowhere', { 'x-floway-admin-key': 'wrong' }),
      send('POST', '/nowhere', { 'x-floway-session': 'unknown' }),
      send('GET', '/v1/nowhere'),
      send('GET', '/v1/nowhere', bearer()),
      send('GET', `/v1/nowhere?key=${API_KEY}`),
      send('GET', '/v1/chat/completions'),
      send('GET', '/v1/chat/completions', bearer()),
      send('DELETE', '/v1/models', bearer()),
      send('PATCH', '/v1/responses', admin),
      send('GET', '/v1/models/', bearer()),
      send('GET', '/v1//models', bearer()),
      send('HEAD', '/v1/models', bearer()),
      send('HEAD', '/v1/chat/completions', bearer()),
      send('HEAD', '/api/health'),
      send('POST', '/api/health'),
      send('GET', '/v1/responses', bearer()),
      send('OPTIONS', '/v1/chat/completions', preflight),
      send('OPTIONS', '/v1/messages', { ...preflight, 'access-control-request-headers': 'authorization, x-api-key ,content-type' }),
      send('OPTIONS', '/nowhere'),
      send('OPTIONS', '/v1/models', bearer()),
    ],
  },
];
