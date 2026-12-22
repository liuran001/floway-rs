// Requests that a real server dumped, answered as their upstream did then. The
// dumps are private: the file that `FLOWAY_DUMPS` names, and the vectors made of
// it, stay on this computer. It is a list of
// `{ meta, upstream: { kind }, models: rows of upstream_models, requestHeaders, request, exchange }`,
// where the last two are `{ data }`, a file of the dump in base64.

import { readFileSync } from 'node:fs';
import { gunzipSync } from 'node:zlib';

import { chance, chunked, oneOf, pick, type Answer, type Suite } from './harness.mts';
import { vendor } from './vendors.mts';

type Any = any;

/** The first exchange of a dump: a line about the bodies, and they one after another. */
const exchangeOf = (file: Buffer) => {
  const line = file.indexOf('\n');
  const [exchange] = JSON.parse(file.subarray(0, line).toString()).capture.exchanges;
  const response = line + 1 + exchange.request.body.byteLength;
  return { status: exchange.response.status, headers: exchange.response.headers, body: file.subarray(response, response + exchange.response.body.byteLength).toString() };
};

export const dumps = (path: string): Suite => {
  const open = ({ data }: Any) => gunzipSync(Buffer.from(data, 'base64'));
  const dumped = (JSON.parse(readFileSync(path, 'utf8')) as Any[]).filter(({ exchange, models }) => exchange?.data !== undefined && models.length > 0);
  const { kind } = dumped[0].upstream;
  const turns = dumped.filter(({ upstream }) => upstream.kind === kind).map(({ meta, models, requestHeaders, request, exchange }) => {
    const body = open(request).toString();
    const { id: _, upstreamModelId: __, ...model } = JSON.parse(models[0].model_json);
    return { path: meta.path, headers: requestHeaders, body, model: { ...model, id: JSON.parse(body).model }, answer: exchangeOf(open(exchange)) };
  });
  let asked = turns[0]!;
  const { registrations, upstream } = vendor(kind);
  return {
    models: [...new Map(turns.map(({ model }) => [model.id, model])).values()], registrations: registrations!, upstream: upstream!,
    vary: () => ({}),
    request: () => {
      asked = oneOf(turns);
      return { path: asked.path, body: asked.body, headers: asked.headers.filter(([name]: [string]) => !['host', 'connection', 'content-length'].includes(name.toLowerCase())) };
    },
    answer: (): Answer => {
      const { status, headers, body } = asked.answer;
      const cut = chance(90) ? body : body.slice(0, pick(body.length));
      return { status, headers: headers.filter(([name]: [string]) => !['content-encoding', 'content-length', 'transfer-encoding'].includes(name.toLowerCase())), chunks: chunked(cut) };
    },
  };
};
