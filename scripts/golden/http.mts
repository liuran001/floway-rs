// Generates crates/libs/http/tests/fetch-on-stream.generated.json from
// libs/http/src/fetch-on-stream.ts with the Node runtime's content decoders:
// the request bytes Floway writes for a request, and the response it hands
// back (or the error it throws) for raw upstream response bytes.
//
//   FLOWAY_TS_DIR=E:/floway node scripts/golden/http.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { brotliCompressSync, deflateRawSync, deflateSync, gzipSync, zstdCompressSync } from 'node:zlib';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== head(join(repoRoot, 'floway'))) {
  throw new Error(`FLOWAY_TS_DIR is at ${head(tsDir)}, the submodule pin is ${head(join(repoRoot, 'floway'))}`);
}
const { fetchOnStream } = await import(pathToFileURL(join(tsDir, 'libs/http/src/fetch-on-stream.ts')).href);
const { nodeHttpContentDecoders } = await import(pathToFileURL(join(tsDir, 'platforms/node/src/http-content-decoders.ts')).href);

const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString('hex');
const utf8 = (text: string) => new Uint8Array(Buffer.from(text, 'utf8'));

// A duplex whose readable replays `response` and whose writable records.
const fakeStream = (response: Uint8Array) => {
  const written: Uint8Array[] = [];
  return {
    written,
    stream: {
      readable: new ReadableStream<Uint8Array>({
        start(controller) {
          if (response.byteLength > 0) controller.enqueue(response);
          controller.close();
        },
      }),
      writable: new WritableStream<Uint8Array>({ write(chunk) { written.push(chunk.slice()); } }),
    },
  };
};

const describeError = (error: unknown) => {
  const e = error as Error & { code?: string };
  return { name: e.name, code: e.code ?? null, message: e.message };
};

const replayable = (chunks: string[], contentLength: number) => ({
  contentLength,
  open: () => new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(utf8(chunk));
      controller.close();
    },
  }),
});

type RequestCase = {
  name: string;
  method: string;
  path: string;
  headers: [string, string][];
  prefix?: string;
  body?: { bytes: string } | { chunks: string[]; contentLength: number };
};

const requestCases: RequestCase[] = [
  { name: 'get', method: 'GET', path: '/v1/models', headers: [['Host', 'api.example.com'], ['authorization', 'Bearer sk-1']] },
  {
    name: 'post bytes',
    method: 'POST',
    path: '/v1/chat/completions?x=1',
    headers: [['Host', 'api.example.com:8443'], ['content-type', 'application/json'], ['authorization', 'Bearer sk-1']],
    body: { bytes: '{"model":"m","stream":true}' },
  },
  {
    name: 'caller framing headers dropped',
    method: 'POST',
    path: '/',
    headers: [
      ['Host', 'h'],
      ['Content-Length', '999'],
      ['transfer-encoding', 'chunked'],
      ['CONNECTION', 'keep-alive'],
      ['x-keep', 'yes'],
    ],
    body: { bytes: 'abc' },
  },
  { name: 'empty bytes body', method: 'POST', path: '/', headers: [['Host', 'h']], body: { bytes: '' } },
  {
    name: 'replayable body',
    method: 'PUT',
    path: '/upload',
    headers: [['Host', 'h']],
    body: { chunks: ['hello ', 'world'], contentLength: 11 },
  },
  { name: 'utf8 header value', method: 'GET', path: '/', headers: [['Host', 'h'], ['x-note', 'café ☕']] },
  { name: 'obs-text and tab value', method: 'GET', path: '/', headers: [['Host', 'h'], ['x-tab', 'a\tb']] },
  { name: 'prefix', method: 'GET', path: '/', headers: [['Host', 'h']], prefix: 'PREFIX' },
  { name: 'head rejected', method: 'HEAD', path: '/', headers: [] },
  { name: 'head lowercase rejected', method: 'head', path: '/', headers: [] },
  { name: 'method not token', method: 'GE T', path: '/', headers: [] },
  { name: 'method empty', method: '', path: '/', headers: [] },
  { name: 'path empty', method: 'GET', path: '', headers: [] },
  { name: 'path space', method: 'GET', path: '/a b', headers: [] },
  { name: 'path del', method: 'GET', path: '/a\u007f', headers: [] },
  { name: 'header name not token', method: 'GET', path: '/', headers: [['bad name', 'v']] },
  { name: 'header name quote', method: 'GET', path: '/', headers: [['bad"name\n', 'v']] },
  { name: 'header value crlf', method: 'GET', path: '/', headers: [['x-a', 'v\r\nInjected: 1']] },
  { name: 'header value nul', method: 'GET', path: '/', headers: [['x-a', 'v\u0000']] },
  {
    name: 'replayable overflow',
    method: 'POST',
    path: '/',
    headers: [['Host', 'h']],
    body: { chunks: ['hello', 'world'], contentLength: 6 },
  },
  {
    name: 'replayable underflow',
    method: 'POST',
    path: '/',
    headers: [['Host', 'h']],
    body: { chunks: ['hello'], contentLength: 6 },
  },
];

const emptyOk = utf8('HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n');

const requests = [];
for (const c of requestCases) {
  const { stream, written } = fakeStream(emptyOk);
  let body: Uint8Array | ReturnType<typeof replayable> | undefined;
  if (c.body && 'bytes' in c.body) body = utf8(c.body.bytes);
  else if (c.body) body = replayable(c.body.chunks, c.body.contentLength);
  const request = { method: c.method, path: c.path, headers: c.headers, ...(body === undefined ? {} : { body }) };
  let outcome;
  try {
    const response = await fetchOnStream(stream, request, c.prefix === undefined ? undefined : utf8(c.prefix), nodeHttpContentDecoders);
    await response.arrayBuffer();
    outcome = { written: hex(Buffer.concat(written)) };
  } catch (error) {
    outcome = { error: describeError(error) };
  }
  requests.push({ ...c, ...outcome });
}

const payload = utf8('{"choices":[{"delta":{"content":"héllo"}}]}\n'.repeat(8));
const responseHead = (status: string, headers: [string, string][]) =>
  `HTTP/1.1 ${status}\r\n${headers.map(([k, v]) => `${k}: ${v}\r\n`).join('')}\r\n`;
const withBody = (status: string, headers: [string, string][], body: Uint8Array) =>
  new Uint8Array(Buffer.concat([utf8(responseHead(status, [...headers, ['Content-Length', String(body.byteLength)]])), body]));
const chunked = (status: string, headers: [string, string][], body: Uint8Array) => {
  const half = Math.floor(body.byteLength / 2);
  const parts = [body.subarray(0, half), body.subarray(half)].filter(p => p.byteLength > 0);
  const chunks = parts.map(p => Buffer.concat([utf8(`${p.byteLength.toString(16)}\r\n`), p, utf8('\r\n')]));
  return new Uint8Array(Buffer.concat([utf8(responseHead(status, [...headers, ['Transfer-Encoding', 'chunked']])), ...chunks, utf8('0\r\n\r\n')]));
};

type ResponseCase = { name: string; raw: Uint8Array };
const responseCases: ResponseCase[] = [
  { name: 'identity length', raw: withBody('200 OK', [['Content-Type', 'application/json']], payload) },
  { name: 'chunked', raw: chunked('200 OK', [['Content-Type', 'text/event-stream']], payload) },
  { name: 'gzip', raw: withBody('200 OK', [['Content-Encoding', 'gzip']], gzipSync(payload)) },
  { name: 'gzip chunked', raw: chunked('200 OK', [['Content-Encoding', 'gzip']], gzipSync(payload)) },
  { name: 'deflate zlib', raw: withBody('200 OK', [['Content-Encoding', 'deflate']], deflateSync(payload)) },
  { name: 'br', raw: withBody('200 OK', [['Content-Encoding', 'br']], brotliCompressSync(payload)) },
  { name: 'zstd', raw: withBody('200 OK', [['Content-Encoding', 'zstd']], zstdCompressSync(payload)) },
  { name: 'upper case coding', raw: withBody('200 OK', [['Content-Encoding', 'GZIP']], gzipSync(payload)) },
  { name: 'identity coding', raw: withBody('200 OK', [['Content-Encoding', 'identity']], payload) },
  { name: 'stacked gzip then br', raw: withBody('200 OK', [['Content-Encoding', 'gzip, br']], brotliCompressSync(gzipSync(payload))) },
  {
    name: 'repeated coding lines',
    raw: withBody('200 OK', [['Content-Encoding', 'gzip'], ['Content-Encoding', 'identity, zstd']], zstdCompressSync(gzipSync(payload))),
  },
  { name: 'unsupported coding', raw: withBody('200 OK', [['Content-Encoding', 'compress']], payload) },
  { name: 'unsupported among supported', raw: withBody('200 OK', [['Content-Encoding', 'gzip, x-custom']], payload) },
  { name: 'corrupt gzip', raw: withBody('200 OK', [['Content-Encoding', 'gzip']], utf8('not gzip at all')) },
  { name: 'raw deflate is not zlib', raw: withBody('200 OK', [['Content-Encoding', 'deflate']], deflateRawSync(payload)) },
  { name: 'no content', raw: utf8(responseHead('204 No Content', [['X-A', '1']])) },
  { name: 'not modified', raw: utf8(responseHead('304 Not Modified', [['ETag', '"x"']])) },
  { name: 'custom reason', raw: withBody('429 Slow Down Please', [['Retry-After', '3']], utf8('{"error":"rate"}')) },
  { name: 'empty reason', raw: withBody('502 ', [], utf8('bad')) },
  { name: 'interim continue', raw: new Uint8Array(Buffer.concat([utf8('HTTP/1.1 100 Continue\r\n\r\n'), withBody('201 Created', [], utf8('made'))])) },
  {
    name: 'repeated headers',
    raw: withBody('200 OK', [['Set-Cookie', 'a=1'], ['X-Multi', 'one'], ['Set-Cookie', 'b=2'], ['X-Multi', 'two']], utf8('ok')),
  },
  { name: 'until eof', raw: utf8('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nstreamed until close') },
  { name: 'status 600', raw: withBody('600 Weird', [], utf8('x')) },
];

const responses = [];
for (const c of responseCases) {
  const { stream } = fakeStream(c.raw);
  const request = { method: 'GET', path: '/', headers: [['Host', 'h']] as [string, string][] };
  let outcome;
  try {
    const response: Response = await fetchOnStream(stream, request, undefined, nodeHttpContentDecoders);
    let body;
    try {
      body = { hex: hex(new Uint8Array(await response.arrayBuffer())) };
    } catch (error) {
      body = { error: describeError(error) };
    }
    outcome = {
      status: response.status,
      statusText: response.statusText,
      headers: [...response.headers],
      body,
    };
  } catch (error) {
    outcome = { error: describeError(error) };
  }
  responses.push({ name: c.name, raw: hex(c.raw), ...outcome });
}

const out = join(repoRoot, 'crates/libs/http/tests/fetch-on-stream.generated.json');
writeFileSync(out, `${JSON.stringify({ requests, responses }, null, 2)}\n`);
console.log(`wrote ${requests.length} request and ${responses.length} response vectors to ${out}`);
