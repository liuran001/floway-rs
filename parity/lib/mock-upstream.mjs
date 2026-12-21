// A scripted upstream LLM provider. Every request it receives is recorded;
// the scenario's handler decides the reply. Replies can be JSON, raw bytes, or
// an SSE stream emitted event by event so streaming paths stay exercised.

import http from 'node:http';

const readBody = req => new Promise((resolve, reject) => {
  const chunks = [];
  req.on('data', chunk => chunks.push(chunk));
  req.on('end', () => resolve(Buffer.concat(chunks)));
  req.on('error', reject);
});

/**
 * Reply shapes a handler may return:
 *   { status?, headers?, json }                       JSON body
 *   { status?, headers?, text }                       text body
 *   { status?, headers?, sse: [event, ...] }          event: object | string | { event?, data }
 *   { status?, headers?, chunks: [string, ...] }      raw chunks, flushed one by one
 */
const writeReply = async (res, reply) => {
  const status = reply.status ?? 200;
  if (reply.sse !== undefined) {
    res.writeHead(status, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', ...reply.headers });
    for (const event of reply.sse) {
      const frame = typeof event === 'string'
        ? `data: ${event}\n\n`
        : event !== null && typeof event === 'object' && 'data' in event
          ? `${event.event === undefined ? '' : `event: ${event.event}\n`}data: ${typeof event.data === 'string' ? event.data : JSON.stringify(event.data)}\n\n`
          : `data: ${JSON.stringify(event)}\n\n`;
      res.write(frame);
      await new Promise(resolve => setImmediate(resolve));
    }
    res.end();
    return;
  }
  if (reply.chunks !== undefined) {
    res.writeHead(status, { 'content-type': 'application/octet-stream', ...reply.headers });
    for (const chunk of reply.chunks) {
      res.write(chunk);
      await new Promise(resolve => setImmediate(resolve));
    }
    res.end();
    return;
  }
  if (reply.json !== undefined) {
    res.writeHead(status, { 'content-type': 'application/json', ...reply.headers });
    res.end(JSON.stringify(reply.json));
    return;
  }
  res.writeHead(status, { 'content-type': 'text/plain; charset=utf-8', ...reply.headers });
  res.end(reply.text ?? '');
};

export const startMockUpstream = async ({ port, handler }) => {
  const received = [];
  const server = http.createServer(async (req, res) => {
    try {
      const raw = await readBody(req);
      const url = new URL(req.url, `http://${req.headers.host}`);
      const text = raw.toString('utf8');
      let json;
      try { json = text ? JSON.parse(text) : undefined; } catch { json = undefined; }
      const request = {
        method: req.method,
        path: url.pathname,
        query: url.search,
        headers: { ...req.headers },
        body: json ?? (raw.length ? text : null),
      };
      received.push(request);
      const reply = await handler(request);
      if (reply === undefined) {
        await writeReply(res, { status: 599, text: `parity mock: no reply scripted for ${req.method} ${url.pathname}` });
        return;
      }
      await writeReply(res, reply);
    } catch (error) {
      res.writeHead(599, { 'content-type': 'text/plain' });
      res.end(`parity mock handler failed: ${error.stack}`);
    }
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, '127.0.0.1', resolve);
  });
  return {
    url: `http://127.0.0.1:${port}`,
    received,
    close: () => new Promise(resolve => { server.closeAllConnections(); server.close(() => resolve()); }),
  };
};
