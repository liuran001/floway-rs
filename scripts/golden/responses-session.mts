// Conversations over the Responses session of `upstreams/core/runtime`: which
// connections, HTTP requests and stored responses a turn uses, what a client
// and a capture see of it, and what is left for the next one.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/responses-session.mts [sessions] [seed] [file]
//
// The upstream is scripted while TypeScript runs. The script is part of the
// vectors, for the Rust test to replay.
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, many, oneOf, pick, reseed } from './translate/random.mts';
import { repoRoot, ts } from './translate/setup.mts';

const count = Number(process.argv[2] ?? 30);
reseed(Number(process.argv[3] ?? 5));
const file = process.argv[4] ?? join(repoRoot, 'crates/upstreams/core/runtime/tests/responses-session.generated.json');

const load = (path: string) => import(pathToFileURL(join(process.env.FLOWAY_TS_DIR!, path)).href);
const runtime = 'upstreams/core/runtime';
const { compose, createStream, defineStep, defineTerminal, err, ok, required } = await load('libs/pipeline/src/index.ts');
const { HttpTransportError, WebSocketUpgradeRejectedError, readReplayableBody, isReplayableBody } = await load('libs/http/src/index.ts');
const { toOpenAIResponsesInputItem } = await ts('protocols/src/openai-responses/index.ts');
const { createGracefulInterruptController } = await load(`${runtime}/src/graceful-interrupt.ts`);
const { OPERATION_RESPONSE, protocolOpSpaces, upstreamSpace } = await load(`${runtime}/src/pipeline/space.ts`);
const { operationOk } = await load(`${runtime}/src/pipeline/error.ts`);
const { createSendOpenAIResponsesWebSocketStage } = await load(`${runtime}/src/pipeline/stages/send-openai-responses-websocket.ts`);
const { createManageOpenAIResponsesSessionBranch } = await load(`${runtime}/src/pipeline/stages/manage-openai-responses-session.ts`);
const { classifyOpenAIResponsesPreviousResponseMismatch } = await load(`${runtime}/src/pipeline/lib/openai-responses-session.ts`);
const { runPipeline, stubUpstreamModel, stubUpstreamServices, stubUpstreamSnapshot } = await load(`${runtime}/__tests__/pipeline/helpers.ts`);
const { createOutboundWebSocketSlot } = await load('gateway/data-plane/src/pipelines/common/lib/outbound-websocket.ts');
const { createOpenAIResponsesContentHasher } = await load('gateway/repo/src/openai-responses/hash.ts');
const { deriveServerSecretSubkey } = await load('gateway/repo/src/server-secret.ts');

const SECRET = '5a'.repeat(32);
const hasher = createOpenAIResponsesContentHasher(SECRET).incrementalHasher;
const LIMIT_HEADER = 'x-codex-websocket-max-message-bytes';
const RETENTION = 3600;

// --- What an upstream answers --------------------------------------------

let ids = 0;
const nextId = (prefix: string) => `${prefix}_${ids += 1}`;
const text = () => oneOf(['Sure.', 'Größe \u{1f600}', 'one', 'two', '']);
const message = () => ({ type: 'message', id: nextId('msg'), role: 'assistant', status: 'completed', content: [{ type: 'output_text', text: text(), annotations: [] }] });
const reasoning = () => ({ type: 'reasoning', id: nextId('rs'), summary: [], encrypted_content: 'enc' });
const call = () => ({ type: 'function_call', id: nextId('fc'), call_id: nextId('call'), name: 'look', arguments: oneOf(['{}', '{ "a": 1 }', '{"a":']), status: 'completed' });
const compaction = () => ({ type: 'compaction', id: nextId('cmp'), encrypted_content: nextId('blob') });
const userOutput = () => ({ type: 'message', id: nextId('msg'), role: 'user', status: 'completed', content: [{ type: 'input_text', text: text() }] });
const unreplayable = () => ({ type: 'computer_call_output', id: 'cco', call_id: 'c', output: { type: 'computer_screenshot' }, status: 'failed' });
const output = (): any[] => oneOf([
  () => [message()], () => [message()], () => [message()], () => [reasoning(), message()], () => [message(), reasoning()], () => [reasoning(), call()], () => [message(), call(), call()],
  () => [reasoning()], () => [], () => [compaction(), message()], () => [userOutput(), compaction()], () => [call(), compaction(), message()], () => [unreplayable(), message()], () => [message(), userOutput()],
])();
const responseOf = (status: string, items: any[], more: object = {}) => ({
  id: nextId('resp'), object: 'response', model: 'gpt-5', status, output: items, error: null, incomplete_details: null,
  ...(chance(8) ? { store: false } : {}), ...(chance(10) ? { truncation: 'auto' } : {}), ...(chance(3) ? { id: '' } : {}), ...more,
});
const created = (response: any) => ({ type: 'response.created', response: { ...response, status: 'in_progress', output: [], incomplete_details: null } });
const itemsDone = (items: any[]) => items.map((item, output_index) => ({ type: 'response.output_item.done', output_index, item }));
const ending = (): any[] => {
  const kind = pick(100);
  const response = kind < 78 ? responseOf('completed', output())
    : kind < 92 ? responseOf('incomplete', oneOf([[], [reasoning()], [message()]]), { incomplete_details: { reason: oneOf(['interrupted', 'interrupted', 'max_output_tokens']) } })
    : responseOf('failed', [], { error: { code: 'server_error', message: 'broke' } });
  return [created(response), ...itemsDone(response.output), { type: `response.${response.status}`, response }];
};
const REFUSED_ID = [
  { code: 'previous_response_not_found', message: 'Previous response not found.', param: 'previous_response_id' },
  { message: 'Previous response cannot be used', type: 'invalid_request_error' },
];
const errors = (continues: boolean) => oneOf([
  ...(continues ? [
    () => ({ status: 400, error: oneOf(REFUSED_ID) }), () => ({ status: 400, error: oneOf(REFUSED_ID) }), () => ({ status: 404, error: oneOf(REFUSED_ID) }),
    () => ({ status: 400, error: { code: 'unsupported_parameter', message: "Unsupported parameter: 'previous_response_id'" } }),
  ] : []),
  () => ({ status: 400, error: { code: 'websocket_connection_limit_reached', message: '60 minutes' } }),
  () => ({ status: 400, error: { code: 'websocket_message_too_large', message: 'big' } }),
  () => ({ status: 429, error: { code: 'rate_limit_exceeded', message: 'slow down' }, headers: { 'retry-after': 12, 'x-flag': true, 'x-list': ['a', 1, 'b'], 'x-none': null } }),
  () => ({ status: oneOf([500, 502, 503]), error: { message: 'overloaded', type: 'server_error' } }),
  () => ({ status: 401, error: { code: 'invalid_api_key', message: 'expired' } }),
  () => ({ status: 400, error: { code: 'context_length_exceeded', message: 'too long' } }),
  () => ({ status: 400, error: { code: 'nonstandard_no_message' } }),
])();
// An error in place of a response, as a WebSocket has it.
const errorEvent = (continues: boolean) => {
  const { status, error, headers } = errors(continues) as any;
  const stated = oneOf([{ status }, { status }, { status_code: status }, {}, { status: 200 }, { status: 429.5 }]);
  return chance(85) ? { type: 'error', ...stated, error, ...(headers === undefined ? {} : { headers }) } : { ...stated, ...error, type: 'error' };
};

interface Reaction { frames: string[]; end?: { code: number; reason: string } | 'eof' }
const END = () => oneOf([{ code: 1000, reason: '' }, { code: 1012, reason: 'restart' }, 'eof' as const, 'eof' as const]);
const reaction = (continues: boolean): Reaction => {
  const noise = chance(25) ? [{ type: 'codex.rate_limits', limits: {} }] : [];
  if (chance(15)) noise.push({ type: 'ping' } as any);
  const kind = pick(100);
  if (kind < 58) return { frames: [...noise, ...ending()].map(frame => JSON.stringify(frame)), ...(chance(8) ? { end: END() } : {}) };
  if (kind < 80) return { frames: [...noise, errorEvent(continues)].map(frame => JSON.stringify(frame)) };
  const events = ending().map(frame => JSON.stringify(frame));
  const cut = events.slice(0, pick(events.length));
  if (kind < 88) return { frames: cut, end: END() };
  if (kind < 92) return { frames: [...cut, JSON.stringify({ type: 'error', code: 'server_error', message: 'mid-stream' })] };
  return { frames: [...cut, oneOf(['{"type":', '[1]', '{"no":"type"}', '{"type":1}', '@binary', '{"type":"response.interrupt.accepted","response_id":"none"}'])], end: 'eof' };
};
const httpReaction = (continues: boolean) => {
  if (chance(70)) return { events: ending(), ...(chance(8) ? { fails: 'reset' } : {}) };
  if (chance(15)) return { transport: 'refused' };
  const { status, error } = errors(continues) as any;
  return error.message === undefined ? { status, raw: { error } } : { status, protocol: chance(80) ? { error } : { ...error, type: 'error' } };
};

// --- The upstream --------------------------------------------------------

let turn: any;
let plan: any;
const seen = (transport: string, payload: string) => { turn.calls.push([transport, payload]); };

const fakeConnection = (headers: [string, string][]) => {
  let controller!: ReadableStreamDefaultController<any>;
  let open = true;
  let closeInfo: any = null;
  let resolveClosed!: (info: any) => void;
  const closed = new Promise(resolve => { resolveClosed = resolve; });
  const finish = (info: any, error?: Error) => {
    if (!open) return;
    open = false;
    closeInfo = info;
    resolveClosed(info);
    if (error === undefined) controller.close();
    else controller.error(error);
  };
  const answer = ({ frames, end }: Reaction) => {
    for (const frame of frames) controller.enqueue(frame === '@binary' ? { kind: 'binary', bytes: new Uint8Array([1]) } : { kind: 'text', text: frame });
    if (end !== undefined) finish(end === 'eof' ? { code: 1006, reason: 'unexpected EOF', wasClean: false } : { ...end, wasClean: true });
  };
  return {
    responseHeaders: [['Upgrade', 'websocket'], ['Connection', 'Upgrade'], ...headers],
    readable: new ReadableStream({ start(own) { controller = own; } }),
    async sendText(payload: any) {
      if (!open) throw new Error('WebSocket closed');
      const sent = typeof payload === 'string' ? payload : isReplayableBody(payload) ? new TextDecoder().decode(await readReplayableBody(payload)) : await new Response(payload).text();
      seen('ws', sent);
      const own = JSON.parse(sent);
      const reacts = own.type === 'response.interrupt' ? interruptReaction(own.response_id) : plan.interruptAt > 0 && !plan.isOpen ? openReaction() : reaction(own.previous_response_id !== undefined);
      turn.reactions.push(reacts);
      answer(reacts);
    },
    async sendBinary() {},
    get isOpen() { return open; },
    get closeInfo() { return closeInfo; },
    closed,
    async close(code = 1000, reason = '') { finish({ code, reason, wasClean: true }); },
    async abort(reason?: any) { finish({ code: 1011, reason: String(reason?.message ?? reason ?? ''), wasClean: false }, reason); },
    // TypeScript still reads what had arrived when the client leaves. Rust
    // drops the turn, so here there is nothing.
    forget: () => {
      try {
        controller.error(new Error('left'));
      } catch { /* It was read to its end. */ }
    },
    drop: () => finish({ code: 1006, reason: 'unexpected EOF', wasClean: false }),
  };
};
// A response that is still going on.
const openReaction = (): Reaction => {
  plan.isOpen = true;
  plan.response = responseOf('in_progress', []);
  const events = [created(plan.response), { type: 'response.output_item.added', output_index: 0, item: { type: 'message', id: 'msg_partial', role: 'assistant', status: 'in_progress', content: [] } }];
  return { frames: events.map(event => JSON.stringify(event)) };
};
const interruptReaction = (response_id: string): Reaction => {
  const own = { ...plan.response, status: 'incomplete', incomplete_details: { reason: 'interrupted' }, output: oneOf([[], [reasoning()]]) };
  const incomplete = { type: 'response.incomplete', response: own };
  const accepted = { type: 'response.interrupt.accepted', response_id };
  const events = oneOf([
    [accepted, { type: 'response.output_item.interrupted', response_id, item_id: 'msg_partial', output_index: 0 }, incomplete], [accepted, incomplete], [accepted, incomplete],
    [{ type: 'response.interrupt.failed', response_id }, incomplete], [{ ...accepted, response_id: 'other' }, incomplete], [incomplete, accepted], [accepted, accepted, incomplete], [incomplete],
  ]);
  return { frames: events.map(event => JSON.stringify(event)) };
};

const session = () => {
  const connections: any[] = [];
  const slot = createOutboundWebSocketSlot({
    webSocketDialer: () => async () => {
      const kind = pick(100);
      const dial = kind < 84 ? { headers: [...(chance(40) ? [['x-codex-primary-used-percent', '15']] : []), ...(chance(6) ? [[LIMIT_HEADER, '60']] : [])] as [string, string][] }
        : kind < 95 ? { rejected: oneOf([401, 404, 426, 429, 503]), type: oneOf(['application/json', 'text/plain']), body: oneOf(['{"error":{"message":"rejected"}}', 'no', '']) }
        : kind < 98 ? { transport: 'unreachable' } : { local: 'misconfigured' };
      turn.dials.push(dial);
      if (dial.rejected !== undefined) throw new WebSocketUpgradeRejectedError({ status: dial.rejected, statusText: 'No', headers: [['content-type', dial.type]], body: new TextEncoder().encode(dial.body) });
      if (dial.transport !== undefined) throw new HttpTransportError(new Error(dial.transport));
      if (dial.local !== undefined) throw new Error(dial.local);
      connections.push(fakeConnection(dial.headers!));
      return connections.at(-1);
    },
  });
  const rows = new Map<string, any>();
  const rowKey = (upstreamId: string, prefixHash: string) => `${upstreamId} ${prefixHash}`;
  const store = {
    prefixHasher: hasher,
    lookupLongestPrefix: async (upstreamId: string, hashes: string[], now: number) => {
      turn.lookups.push(hashes);
      return hashes.map(hash => rows.get(rowKey(upstreamId, hash))).find(row => row !== undefined && row.expiresAt > now) ?? null;
    },
    upsert: async (record: any) => { rows.set(rowKey(record.upstreamId, record.prefixHash), record); },
    deleteAncestors: async (upstreamId: string, prefixHash: string) => {
      for (let hash: string | null = prefixHash; hash !== null && rows.has(rowKey(upstreamId, hash));) {
        const row = rows.get(rowKey(upstreamId, hash))!;
        rows.delete(rowKey(upstreamId, hash));
        hash = row.parentPrefixHash;
      }
      return 0;
    },
  };
  return { slot, store, rows, connections };
};

// --- A turn --------------------------------------------------------------

const REQUEST = { upstream: required, model: required, payload: required, action: required };
const http = compose({
  name: 'golden:http', spaces: [upstreamSpace, protocolOpSpaces.openaiResponses], request: REQUEST, response: OPERATION_RESPONSE,
  stages: [defineTerminal({
    name: 'golden:http:terminal',
    request: { payload: required() },
    response: { response: required() },
    execute: async (req: any, scope: any) => {
      seen('http', JSON.stringify(req.payload));
      const reacts: any = httpReaction(req.payload.previous_response_id !== undefined);
      turn.http.push(reacts);
      const head = { status: reacts.status, headers: [] };
      if (reacts.transport !== undefined) return { response: err({ kind: 'transport', error: new HttpTransportError(new Error(reacts.transport)) }) };
      if (reacts.raw !== undefined) return { response: err({ kind: 'raw', head, body: { kind: 'json', value: reacts.raw } }) };
      if (reacts.protocol !== undefined) return { response: err({ kind: 'protocol', head, error: reacts.protocol }) };
      const stream = createStream(scope, (producer: any) => (async function* () {
        for (const event of reacts.events) {
          if (producer.signal.aborted) {
            yield err({ kind: 'transport', error: { kind: 'transport', error: new Error('left') } });
            return;
          }
          yield ok(event);
        }
        if (reacts.fails !== undefined) yield err({ kind: 'parse', message: reacts.fails, raw: '' });
      })());
      return { response: operationOk({ status: 200, headers: [] }, stream) };
    },
  } as any)],
} as any);
const ws = compose({
  name: 'golden:ws', spaces: [upstreamSpace, protocolOpSpaces.openaiResponses], request: { ...REQUEST, 'outbound.ws.connectionKey': required }, response: OPERATION_RESPONSE,
  stages: [
    defineStep({
      name: 'golden:headers',
      request: { needs: { upstream: required() }, provides: { 'outbound.http.headers': required() } },
      execute: async (req: any, scope: any) => await scope.next({ ...req, 'outbound.http.headers': [['authorization', 'Bearer k']] }),
    } as any),
    createSendOpenAIResponsesWebSocketStage({
      build: ({ headers, model, payload }: any) => ({ url: 'wss://up.test/v1/responses', headers, message: { type: 'response.create', model: model.upstreamModelId, ...payload } }),
      resolveMaxMessageBytes: (headers: [string, string][]) => {
        const limit = headers.find(([name]) => name.toLowerCase() === LIMIT_HEADER);
        return limit === undefined ? null : Number(limit[1]);
      },
      createControlEventHandler: () => (event: any) => event.type === 'codex.rate_limits',
      supportsGracefulInterrupt: true,
    }),
  ],
} as any);
const setting: any = {};
const root = compose({
  name: 'golden:root', spaces: [upstreamSpace, protocolOpSpaces.openaiResponses], request: REQUEST, response: OPERATION_RESPONSE,
  stages: [createManageOpenAIResponsesSessionBranch({
    name: 'golden:session',
    resolveRetentionSeconds: () => setting.retention,
    resolveScopeKey: () => setting.scope,
    resolveWebSocketEnabled: () => setting.webSocket,
  }).to({ ws, http })],
} as any);

// Values carry their JSON as text, as in the other exchanges.
const innermost = (error: any): any => error.error === undefined ? error : innermost(error.error);
const failure = (error: any) => ({ message: error.message, ...(error.bodySnippet === undefined ? {} : { snippet: error.bodySnippet }) });
const headerLines = (headers: any[]) => headers.map(([name, value]) => [name.toLowerCase(), value]);
const errorShown = ({ kind, head, error, body }: any) => ({
  [kind]: kind === 'protocol' ? JSON.stringify(error) : kind === 'raw' ? { [body.kind]: body.kind === 'json' ? JSON.stringify(body.value) : body.kind === 'text' ? body.text : null } : failure(error),
  ...(head === undefined ? {} : { status: head.status, headers: headerLines(head.headers) }),
});

const capture = () => (request: any) => {
  turn.log.push(`begin ${request.method} ${request.url}`);
  return {
    recordResponse: (head: any) => { turn.log.push(`head ${head.status} ${JSON.stringify(headerLines(head.headers))}`); },
    recordChunk: (chunk: Uint8Array) => { turn.log.push(`chunk ${new TextDecoder().decode(chunk)}`); },
    finish: () => { turn.log.push('finish'); },
    cancel: () => { turn.log.push('cancel'); },
    fail: (error: any) => { turn.log.push(`fail ${error.message}`); },
  };
};

const runTurn = async ({ slot, store, rows, connections }: any, conversation: any) => {
  const user = () => ({ type: 'message', role: 'user', content: oneOf(['Hi', 'And then?', 'Größe?', 'Go on']) });
  const { model, scope, more } = conversation;
  if (chance(4)) conversation.version += 1;
  if (chance(12)) conversation.history.splice(pick(conversation.history.length + 1));
  const history = [...conversation.history, ...many(chance(94) ? 1 : 2, user), ...(chance(3) ? [{ type: 'compaction_trigger' }] : [])];
  const input = chance(97) ? history : [];
  const payload = {
    input, ...more,
    ...(chance(4) ? { background: true } : {}), ...(chance(4) ? { truncation: 'auto' } : {}), ...(chance(4) ? { temperature: 1 } : {}),
    ...(chance(3) ? { previous_response_id: 'resp_theirs' } : {}), ...(chance(3) ? { conversation: 'conv' } : {}), ...(chance(5) ? { client_metadata: { a: 'b' }, prompt: null } : {}),
  };
  Object.assign(setting, { retention: conversation.retention, scope, webSocket: chance(93) });
  // An interrupt comes after some event, or a client leaves.
  const leaveAt = chance(6) ? pick(4) : null;
  const interruptAt = chance(18) ? 1 + pick(2) : 0;
  plan = { interruptAt };
  turn = {
    payload: JSON.stringify(payload), upstream: conversation.upstream, version: conversation.version, model, ...setting, withSocket: chance(94), withStore: chance(97),
    drops: chance(6), expires: chance(4), interruptAt, leftAt: null,
    dials: [], reactions: [], http: [], calls: [], lookups: [], log: [],
  };
  const own = turn;
  if (own.drops) connections.at(-1)?.drop();
  if (own.expires) for (const row of rows.values()) row.expiresAt = 0;
  // Microtasks of a dropped connection.
  await new Promise(resolve => setImmediate(resolve));
  await slot.evictMismatched({ upstreamId: own.upstream, upstreamVersion: own.version, op: 'openaiResponses' });
  const interrupt = createGracefulInterruptController();
  const leave = (at: number, cancel: () => void) => {
    own.leftAt = at;
    if (own.calls.at(-1)?.[0] === 'ws') connections.at(-1)?.forget();
    cancel();
  };
  let last: any;
  try {
    await runPipeline(root, {
      upstream: stubUpstreamSnapshot({ id: own.upstream, version: own.version }), model: stubUpstreamModel({ id: 'm', upstreamModelId: model }), payload, action: 'generate',
    }, stubUpstreamServices({
      ...(own.withSocket ? { ws: slot.service, gracefulInterrupt: interrupt.control } : {}), ...(own.withStore ? { responsesSession: store } : {}),
      http: { fetcher: () => { throw new Error('unused'); }, capture: capture() },
    }), {
      onResponse: async ({ response }: any, host: any, cancel: () => void) => {
        if (!response.ok) {
          own.result = errorShown(response.error);
          return;
        }
        const events: string[] = [];
        own.result = { events, failed: null, headers: headerLines(response.value.head.headers) };
        if (leaveAt === 0) {
          own.leftAt = 0;
          return;
        }
        for await (const item of host.open(response.value.body)) {
          if (!item.ok) {
            own.result.failed = innermost(item.error).message;
            continue;
          }
          events.push(JSON.stringify(item.value));
          last = item.value;
          if (events.length === interruptAt) {
            own.answer = null;
            const claimed = interrupt.trigger({ onAccepted: () => { own.answer = 'accepted'; }, onRejected: () => { own.answer = 'rejected'; } });
            if (!claimed) {
              own.answer = 'unclaimed';
              if (plan.isOpen) {
                leave(events.length, cancel);
                break;
              }
            }
          }
          // Once it has read the last event TypeScript closes the connection, which Rust
          // knows to be free.
          if (events.length === leaveAt && own.answer === undefined && own.log.at(-1) !== 'finish' && !/^(error|response\.(completed|incomplete|failed))$/.test(item.value.type)) {
            leave(events.length, cancel);
            break;
          }
        }
      },
    });
  } catch (error: any) {
    if (error.message !== 'misconfigured') throw error;
    own.result = { internal: error.message };
  }
  await new Promise(resolve => setImmediate(resolve));
  const key = JSON.stringify([own.upstream, own.version, scope]);
  const state = slot.service.peekState(key) as any;
  own.after = {
    state: state === null ? null : [state.upstreamModelId, state.requestPropsHash, state.prefixHash, state.prefixLength, state.responseId, state.durable],
    generation: slot.service.activeGeneration(key), isCoolingDown: slot.service.isHttpFallbackCoolingDown(key),
    open: connections.map((connection: any) => connection.isOpen),
    rows: [...rows.values()].map(row => [row.upstreamId, row.prefixHash, row.responseId, row.parentPrefixHash, row.expiresAt === 0 ? 0 : row.expiresAt - Date.now()]).sort((a, b) => a[1] < b[1] ? -1 : 1),
  };
  // What the client says next, from what it saw.
  const response = last?.response;
  if (Array.isArray(response?.output) && chance(94)) {
    const items = response.output.map(toOpenAIResponsesInputItem).filter((item: any) => item !== null).map((item: any) => {
      const bare = chance(50) ? Object.fromEntries(Object.entries(item).filter(([name]) => name !== 'id' && name !== 'status')) : item;
      return bare.type === 'message' && bare.content.length === 1 && chance(50) ? { ...bare, content: bare.content[0].text } : bare;
    });
    const last = response.output.findLastIndex((item: any) => item.type === 'compaction');
    conversation.history = [...(last < 0 ? history : []), ...(chance(85) ? items : items.filter((item: any) => item.type !== 'reasoning'))];
  }
  return own;
};

const tally: Record<string, number> = {};
const sessions = [];
for (let index = 0; index < count; index += 1) {
  const harness = session();
  const retention = chance(65) ? RETENTION : 0;
  const conversations = many(1 + pick(2), () => ({
    history: [] as any[], upstream: oneOf(['up_1', 'up_1', 'up_2']), version: 1, scope: oneOf(['a', 'b']), model: oneOf(['gpt-5', 'gpt-5', 'gpt-4.1']), retention,
    more: { ...(chance(40) ? { store: false } : {}), ...(chance(50) ? { instructions: 'Be brief.' } : {}) },
  }));
  let current = conversations[0]!;
  const turns = [];
  for (let at = 3 + pick(7); at > 0; at -= 1) {
    if (chance(15)) current = oneOf(conversations);
    const done = await runTurn(harness, current);
    const kind = Object.keys(done.result)[0]!;
    tally[kind] = (tally[kind] ?? 0) + 1;
    const calls = done.calls.map(([transport, sent]: [string, string]) => `${transport}${sent.includes('"previous_response_id"') ? '+' : ''}`).join(' ');
    tally[calls] = (tally[calls] ?? 0) + 1;
    if (done.answer !== undefined) tally[`interrupt ${done.answer}`] = (tally[`interrupt ${done.answer}`] ?? 0) + 1;
    turns.push(done);
  }
  sessions.push(turns);
}

// --- Whether an error refuses a continuation -----------------------------

const PHRASES = ['Previous response', 'previous_response_id', "'resp_1'", 'Response with id', 'not found', 'does not exist', 'invalid', 'invalidated', 'expired', 'unknown', 'cannot be used', 'unsupported', 'not supported', 'the', 'xresp_1', 'responses', 'item', '\n', 'PREVIOUS', 'my_previous_response_id', 'K'];
const refusals = many(400, () => {
  const inner = {
    ...(chance(92) ? { message: many(1 + pick(5), () => oneOf(PHRASES)).join(oneOf([' ', ' ', '. ', ''])) } : {}),
    ...(chance(25) ? { code: oneOf(['previous_response_not_found', 'unsupported_parameter', 'invalid_request_error', 5]) } : {}),
    ...(chance(20) ? { param: oneOf(['previous_response_id', 'input', null]) } : {}),
  };
  const error = chance(80) ? { error: inner } : { type: 'error', ...inner };
  const status = oneOf([400, 400, 400, 404, 422, 500]);
  let refusal;
  try {
    refusal = classifyOpenAIResponsesPreviousResponseMismatch({ kind: 'protocol', head: { status, headers: [] }, error });
  } catch (error: any) {
    refusal = `crash: ${error.message}`;
  }
  return { status, error: JSON.stringify(error), refusal };
});

const subkey = Buffer.from(deriveServerSecretSubkey(SECRET, 'responses-content')).toString('hex');
writeFileSync(file, `{"subkey":"${subkey}",\n"sessions":[\n${sessions.map(turns => JSON.stringify(turns)).join(',\n')}\n],\n"refusals":[\n${refusals.map(value => JSON.stringify(value)).join(',\n')}\n]}\n`);
console.log(sessions.length, 'sessions', JSON.stringify(tally));
