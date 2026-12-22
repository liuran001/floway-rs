// Load-test upstream: an OpenAI-compatible chat endpoint that always streams.
// Usage: node bench/mock-upstream.mjs <port>
// Per-request shape comes from the request's `model`: `bench-<chunks>x<intervalMs>`
// (e.g. bench-20x0 for 20 chunks back to back, bench-50x40 for a 2 s stream).

import http from 'node:http';

const port = Number(process.argv[2] ?? 18899);
const MODELS = ['bench-20x0', 'bench-50x40'];

const chunk = (model, delta, finish = null) =>
  `data: ${JSON.stringify({ id: 'chatcmpl-bench', object: 'chat.completion.chunk', created: 1_700_000_000, model, choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`;

http.createServer((req, res) => {
  const parts = [];
  req.on('data', c => parts.push(c));
  req.on('end', async () => {
    if (req.url.endsWith('/models')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ object: 'list', data: MODELS.map(id => ({ id, object: 'model', created: 1_700_000_000, owned_by: 'bench' })) }));
      return;
    }
    const body = JSON.parse(Buffer.concat(parts).toString() || '{}');
    const [, n, interval] = /^bench-(\d+)x(\d+)$/.exec(body.model ?? '') ?? [null, '20', '0'];
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
    res.write(chunk(body.model, { role: 'assistant', content: '' }));
    for (let i = 0; i < Number(n); i++) {
      if (Number(interval) > 0) await new Promise(r => setTimeout(r, Number(interval)));
      res.write(chunk(body.model, { content: `token${i} ` }));
    }
    res.write(chunk(body.model, {}, 'stop'));
    res.write(`data: ${JSON.stringify({ id: 'chatcmpl-bench', object: 'chat.completion.chunk', created: 1_700_000_000, model: body.model, choices: [], usage: { prompt_tokens: 12, completion_tokens: Number(n), total_tokens: 12 + Number(n) } })}\n\n`);
    res.end('data: [DONE]\n\n');
  });
}).listen({ port, host: '127.0.0.1', backlog: 4096 }, () => console.log(`bench mock listening on ${port}`));
