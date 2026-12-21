// Control-plane reads the dashboard performs on load, as the seed admin.

import { createApiKey, createCustomUpstream, modelList } from '../lib/fixtures.mjs';

const upstream = req => (req.method === 'GET' && req.path === '/v1/models' ? modelList('mock-model') : undefined);

const admin = { 'x-floway-admin-key': 'parity-admin' };
const get = (path, headers = admin) => ({ name: `GET ${path}`, method: 'GET', path, headers });

export default [
  {
    name: 'control-plane/public',
    upstream,
    steps: [get('/api/health', {}), get('/favicon.ico', {}), get('/api/site-settings', {}), get('/api/oauth/providers', {}), get('/auth/me', {})],
  },
  {
    name: 'control-plane/admin-reads',
    upstream,
    // Process memory readings of whichever runtime serves the request.
    volatile: ['steps.*.response.json.runtime.*'],
    seed: async (client, { mockUrl }) => {
      await createCustomUpstream(client, mockUrl);
      await createApiKey(client);
    },
    steps: [
      get('/auth/me'),
      get('/api/runtime-info'),
      get('/api/keys'),
      get('/api/upstreams'),
      get('/api/upstreams/blueprint'),
      get('/api/models'),
      get('/api/users'),
      get('/api/groups'),
      get('/api/aliases'),
      get('/api/proxies'),
      get('/api/client-settings'),
      get('/api/permissions'),
      get('/api/search-config'),
      get('/api/system/status'),
      get('/api/request-logs'),
      get('/api/token-usage/overview'),
    ],
  },
];
