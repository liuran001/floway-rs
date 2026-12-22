// Responses both sides of the fetch_on_stream micro-benchmark read. The
// Rust side reads the same bytes from files this module writes when run
// directly: `node bench/micro/scenarios.mts <out-dir>`.

import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export const READ_SIZE = 16 * 1024;
export const RUNS = 9;

const enc = (s: string) => new Uint8Array(Buffer.from(s, 'utf8'));
const cat = (...parts: Uint8Array[]) => new Uint8Array(Buffer.concat(parts));
const catAll = (parts: Uint8Array[]) => new Uint8Array(Buffer.concat(parts));

// An SSE-shaped body: 20 MiB of `data:` lines.
const sse = () => {
  const line = enc(`data: {"choices":[{"delta":{"content":"${'token '.repeat(12)}"}}]}\n\n`);
  const count = Math.ceil((20 * 1024 * 1024) / line.byteLength);
  return catAll(Array.from({ length: count }, () => line));
};

const chunked = (body: Uint8Array, size: number) => {
  const parts: Uint8Array[] = [enc('HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n')];
  for (let at = 0; at < body.byteLength; at += size) {
    const piece = body.subarray(at, at + size);
    parts.push(enc(`${piece.byteLength.toString(16)}\r\n`), piece, enc('\r\n'));
  }
  parts.push(enc('0\r\n\r\n'));
  return catAll(parts);
};

export const scenarios = (gzip: (b: Uint8Array) => Uint8Array) => {
  const body = sse();
  return [
    { name: 'content-length 20MiB', raw: cat(enc(`HTTP/1.1 200 OK\r\nContent-Length: ${body.byteLength}\r\n\r\n`), body) },
    { name: 'chunked 512B chunks', raw: chunked(body, 512) },
    { name: 'chunked 4KiB chunks', raw: chunked(body, 4096) },
    { name: 'gzip chunked 4KiB', raw: (() => {
      const zipped = gzip(body);
      const head = chunked(zipped, 4096);
      return cat(enc('HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n'), head.subarray(Buffer.from(head).indexOf('Transfer-Encoding')));
    })() },
  ];
};

if (process.argv[1]?.endsWith('scenarios.mts')) {
  const { gzipSync } = await import('node:zlib');
  const out = process.argv[2]!;
  mkdirSync(out, { recursive: true });
  for (const { name, raw } of scenarios(gzipSync)) writeFileSync(join(out, `${name.replaceAll(' ', '_')}.bin`), raw);
}
