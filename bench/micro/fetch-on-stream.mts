// Node side of the fetch_on_stream micro-benchmark: time to read a whole
// response body through libs/http `fetchOnStream` from an in-memory stream
// delivered in 16 KiB reads. Prints one JSON line per scenario.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node bench/micro/fetch-on-stream.mts

import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { gzipSync } from 'node:zlib';

const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const { fetchOnStream } = await import(pathToFileURL(join(tsDir, 'libs/http/src/fetch-on-stream.ts')).href);
const { nodeHttpContentDecoders } = await import(pathToFileURL(join(tsDir, 'platforms/node/src/http-content-decoders.ts')).href);
const { scenarios, READ_SIZE, RUNS } = await import('./scenarios.mts');

const stream = (raw: Uint8Array) => {
  let at = 0;
  return {
    readable: new ReadableStream<Uint8Array>({
      pull(controller) {
        if (at >= raw.byteLength) return controller.close();
        controller.enqueue(raw.subarray(at, at + READ_SIZE));
        at += READ_SIZE;
      },
    }),
    writable: new WritableStream<Uint8Array>({ write() {} }),
  };
};

for (const { name, raw } of scenarios(gzipSync)) {
  const times: number[] = [];
  let bytes = 0;
  for (let run = 0; run < RUNS; run++) {
    const start = performance.now();
    const response: Response = await fetchOnStream(stream(raw), { method: 'GET', path: '/', headers: [['Host', 'h']] }, undefined, nodeHttpContentDecoders);
    const reader = response.body!.getReader();
    bytes = 0;
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      bytes += value.byteLength;
    }
    times.push(performance.now() - start);
  }
  times.sort((a, b) => a - b);
  console.log(JSON.stringify({ runtime: 'node', name, bytes, medianMs: times[Math.floor(times.length / 2)] }));
}
