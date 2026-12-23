// Generates crates/libs/http/tests/fetch-on-stream.generated.json from
// libs/http/src/fetch-on-stream.ts with the Node runtime's content decoders:
// the request bytes Floway writes for a request, and the response it hands
// back (or the error it throws) for raw upstream response bytes.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/http.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { brotliCompressSync, deflateRawSync, deflateSync, gzipSync, zstdCompressSync } from 'node:zlib';
import { flowayCommit } from '../floway.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) {
  throw new Error(`FLOWAY_TS_DIR is at ${head(tsDir)}, FLOWAY_COMMIT is ${flowayCommit}`);
}
const { fetchOnStream } = await import(pathToFileURL(join(tsDir, 'libs/http/src/fetch-on-stream.ts')).href);
const { nodeHttpContentDecoders } = await import(pathToFileURL(join(tsDir, 'platforms/node/src/http-content-decoders.ts')).href);

const hex = (bytes: Uint8Array) => Buffer.from(bytes).toString('hex');
const utf8 = (text: string) => new Uint8Array(Buffer.from(text, 'utf8'));

// A duplex whose readable answers one read per element of `reads` and
// whose writable records every write.
const fakeStream = (reads: Uint8Array[]) => {
  const written: Uint8Array[] = [];
  return {
    written,
    stream: {
      readable: new ReadableStream<Uint8Array>({
        start(controller) {
          for (const chunk of reads) controller.enqueue(chunk.slice());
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
    name: 'large bytes body',
    method: 'POST',
    path: '/',
    headers: [['Host', 'h']],
    body: { bytes: 'x'.repeat(40000) },
  },
  {
    name: 'large replayable chunks',
    method: 'POST',
    path: '/',
    headers: [['Host', 'h']],
    body: { chunks: ['a'.repeat(20000), '', 'b'.repeat(5), 'c'.repeat(16384)], contentLength: 36389 },
  },
  { name: 'prefix with body', method: 'POST', path: '/', headers: [['Host', 'h']], prefix: 'PFX', body: { bytes: 'body' } },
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
  const { stream, written } = fakeStream([emptyOk]);
  let body: Uint8Array | ReturnType<typeof replayable> | undefined;
  if (c.body && 'bytes' in c.body) body = utf8(c.body.bytes);
  else if (c.body) body = replayable(c.body.chunks, c.body.contentLength);
  const request = { method: c.method, path: c.path, headers: c.headers, ...(body === undefined ? {} : { body }) };
  let outcome;
  try {
    const response = await fetchOnStream(stream, request, c.prefix === undefined ? undefined : utf8(c.prefix), nodeHttpContentDecoders);
    await response.arrayBuffer();
    outcome = { written: hex(Buffer.concat(written)), writes: written.map(chunk => chunk.byteLength) };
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
  { name: 'not modified with length', raw: utf8(responseHead('304 Not Modified', [['Content-Length', '5']])) },
  { name: 'custom reason', raw: withBody('429 Slow Down Please', [['Retry-After', '3']], utf8('{"error":"rate"}')) },
  { name: 'empty reason', raw: withBody('502 ', [], utf8('bad')) },
  { name: 'interim continue', raw: new Uint8Array(Buffer.concat([utf8('HTTP/1.1 100 Continue\r\n\r\n'), withBody('201 Created', [], utf8('made'))])) },
  {
    name: 'repeated headers',
    raw: withBody('200 OK', [['Set-Cookie', 'a=1'], ['X-Multi', 'one'], ['Set-Cookie', 'b=2'], ['X-Multi', 'two']], utf8('ok')),
  },
  { name: 'until eof', raw: utf8('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nstreamed until close') },
  { name: 'status 600', raw: withBody('600 Weird', [], utf8('x')) },
  { name: 'http/1.0', raw: utf8('HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok') },
  { name: 'not http', raw: utf8('FOO 200 OK\r\n\r\n') },
  { name: 'http/2 status line', raw: utf8('HTTP/2 200 OK\r\n\r\n') },
  { name: 'http/1.2 status line', raw: utf8('HTTP/1.2 200 OK\r\n\r\n') },
  { name: 'status without reason separator', raw: utf8('HTTP/1.1 200\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason leading space', raw: utf8('HTTP/1.1 200  OK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason trailing whitespace', raw: utf8('HTTP/1.1 200 OK \t \r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason control byte', raw: utf8('HTTP/1.1 200 O\u0001K\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason del byte', raw: utf8('HTTP/1.1 200 O\u007fK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason leading vt', raw: utf8('HTTP/1.1 200 \u000bOK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason lone lf', raw: utf8('HTTP/1.1 200 O\nK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'reason tab inside', raw: utf8('HTTP/1.1 200 O\tK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'two digit status', raw: utf8('HTTP/1.1 20 OK\r\n\r\n') },
  { name: 'status 199', raw: utf8('HTTP/1.1 199 Odd\r\n\r\n') },
  { name: 'status 101 then final', raw: utf8('HTTP/1.1 101 Switching\r\nUpgrade: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nz') },
  { name: 'early hints then final', raw: utf8('HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nz') },
  { name: 'empty response', raw: new Uint8Array(0) },
  { name: 'partial head', raw: utf8('HTTP/1.1 200 OK\r\nX-A: 1\r\n') },
  { name: 'head overflow', raw: utf8(`HTTP/1.1 200 OK\r\nX-Big: ${'a'.repeat(65600)}`) },
  { name: 'non-ascii in head', raw: new Uint8Array(Buffer.concat([utf8('HTTP/1.1 200 OK\r\nX-A: caf'), Buffer.from([0xc3, 0xa9]), utf8('\r\nContent-Length: 0\r\n\r\n')])) },
  { name: 'nul in status line', raw: utf8('HTTP/1.1 200 \u0000\r\nContent-Length: 0\r\n\r\n') },
  { name: 'obs fold', raw: utf8('HTTP/1.1 200 OK\r\nX-A: 1\r\n  continued\r\nContent-Length: 0\r\n\r\n') },
  { name: 'header missing colon', raw: utf8('HTTP/1.1 200 OK\r\nNoColon\r\n\r\n') },
  { name: 'header name space', raw: utf8('HTTP/1.1 200 OK\r\nBad Name: v\r\n\r\n') },
  { name: 'header name empty', raw: utf8('HTTP/1.1 200 OK\r\n: v\r\n\r\n') },
  { name: 'header name space before colon', raw: utf8('HTTP/1.1 200 OK\r\nX-A : v\r\n\r\n') },
  { name: 'header value control', raw: utf8('HTTP/1.1 200 OK\r\nX-A: a\u0001b\r\n\r\n') },
  { name: 'header value lone lf', raw: utf8('HTTP/1.1 200 OK\r\nX-A: a\nb\r\n\r\n') },
  { name: 'header value ows', raw: utf8('HTTP/1.1 200 OK\r\nX-A:\t  spaced out \t\r\nX-Empty:\r\nContent-Length: 0\r\n\r\n') },
  { name: '100 header lines', raw: utf8(`HTTP/1.1 200 OK\r\n${Array.from({ length: 99 }, (_, i) => `X-${i}: ${i}\r\n`).join('')}Content-Length: 0\r\n\r\n`) },
  { name: '101 header lines', raw: utf8(`HTTP/1.1 200 OK\r\n${Array.from({ length: 100 }, (_, i) => `X-${i}: ${i}\r\n`).join('')}Content-Length: 0\r\n\r\n`) },
  { name: 'cl and te', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n') },
  { name: 'two cl', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc') },
  { name: 'te gzip only', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nabc') },
  { name: 'te chunked then gzip', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked, GZIP\r\n\r\nabc') },
  { name: 'te gzip then chunked', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n') },
  { name: 'te split lines', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n') },
  { name: 'te chunked twice', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n') },
  { name: 'te empty tokens', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: ,\r\n\r\nrest') },
  { name: 'cl plus sign', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: +3\r\n\r\nabc') },
  { name: 'cl leading zero', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 03\r\n\r\nabc') },
  { name: 'cl negative', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\nabc') },
  { name: 'cl empty', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length:\r\n\r\nabc') },
  { name: 'cl exponent', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 1e3\r\n\r\nabc') },
  { name: 'cl huge', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999\r\n\r\nabc') },
  { name: 'cl past safe integer', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 9007199254740993\r\n\r\nabc') },
  { name: 'cl padded', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length:  3 \r\n\r\nabc') },
  { name: 'cl zero', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n') },
  { name: 'cl short body', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc') },
  { name: 'cl trailing bytes', raw: utf8('HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcdef') },
  { name: 'chunk extension', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;name=val\r\nhello\r\n0\r\n\r\n') },
  { name: 'chunk upper hex and padding', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n A \r\n0123456789\r\n0\r\n\r\n') },
  { name: 'chunk trailers', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-T: 1\r\nX-U: 2\r\n\r\ngarbage') },
  { name: 'chunk bad size', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n') },
  { name: 'chunk 0x size', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0x3\r\nabc\r\n0\r\n\r\n') },
  { name: 'chunk size 17 digits', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n00000000000000003\r\nabc\r\n0\r\n\r\n') },
  { name: 'chunk size 16 digits', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0000000000000003\r\nabc\r\n0\r\n\r\n') },
  { name: 'chunk size line too long', raw: utf8(`HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;${'e'.repeat(1100)}\r\nabc\r\n0\r\n\r\n`) },
  { name: 'chunk size line no crlf', raw: utf8(`HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;${'e'.repeat(1100)}`) },
  { name: 'chunk size line utf8', raw: new Uint8Array(Buffer.concat([utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n'), Buffer.from([0xef, 0xbb, 0xbf]), utf8('3\r\nabc\r\n'), Buffer.from([0xe2, 0x98]), utf8('x\r\n')])) },
  { name: 'chunk bom bad size', raw: new Uint8Array(Buffer.concat([utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n'), Buffer.from([0xef, 0xbb, 0xbf]), utf8('zz\r\n')])) },
  { name: 'chunk missing crlf after data', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXY0\r\n\r\n') },
  { name: 'chunk eof in size', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3') },
  { name: 'chunk eof mid data', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab') },
  { name: 'chunk eof before crlf', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc') },
  { name: 'chunk eof in trailers', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-T: 1') },
  { name: 'chunk trailers too long', raw: utf8(`HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n${'X-T: 0123456789abcdef\r\n'.repeat(3000)}\r\n`) },
  { name: 'chunk empty body', raw: utf8('HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n') },
  { name: 'until eof empty', raw: utf8('HTTP/1.1 200 OK\r\n\r\n') },
  { name: 'no content with body bytes', raw: utf8('HTTP/1.1 204 No Content\r\nContent-Length: 3\r\n\r\nabc') },
  { name: 'no content chunked', raw: utf8('HTTP/1.1 204 No Content\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\r\n') },
];

// How the response is split into reads: one read; one byte per read, which
// moves every boundary the parser scans across; or the first head in one
// read and the rest in another, as a server that flushes its head does.
const headEnd = (raw: Uint8Array) => {
  const at = Buffer.from(raw).indexOf('\r\n\r\n');
  return at < 0 ? raw.byteLength : at + 4;
};
const deliveries: [string, (raw: Uint8Array) => Uint8Array[]][] = [
  ['whole', raw => (raw.byteLength > 0 ? [raw] : [])],
  ['bytewise', raw => Array.from(raw, b => Uint8Array.of(b))],
  ['head then rest', raw => [raw.subarray(0, headEnd(raw)), raw.subarray(headEnd(raw))].filter(p => p.byteLength > 0)],
];

const responses = [];
for (const c of responseCases) for (const [delivery, split] of deliveries) {
  const { stream } = fakeStream(split(c.raw));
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
  responses.push({ name: c.name, delivery, raw: hex(c.raw), ...outcome });
}

const out = join(repoRoot, 'crates/libs/http/tests/fetch-on-stream.generated.json');
writeFileSync(out, `${JSON.stringify({ requests, responses }, null, 2)}\n`);
console.log(`wrote ${requests.length} request and ${responses.length} response vectors to ${out}`);
