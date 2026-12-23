// Generates crates/libs/proxy/tests/proxy-dial.generated.json: transcripts of
// libs/proxy/runtime/src/dialer.ts `runProxiedRequest` /
// `runDirectConnectRequest` over a scripted fake socket. Randomness and the
// clock are deterministic, TLS upgrades pass bytes through unchanged, and
// each transcript records what the client wrote, when the server answered
// what, and the response or error the dialer produced.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/proxy-dial.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { flowayCommit } from '../floway.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, '../..');
const tsDir = process.env.FLOWAY_TS_DIR;
if (!tsDir) throw new Error('set FLOWAY_TS_DIR to a Floway checkout with installed dependencies');
const head = (dir: string) => execFileSync('git', ['-C', dir, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
if (head(tsDir) !== flowayCommit) {
  throw new Error(`FLOWAY_TS_DIR is at ${head(tsDir)}, FLOWAY_COMMIT is ${flowayCommit}`);
}

// Deterministic entropy, mirrored by the Rust test: byte i of the whole
// random stream is i & 0xff; the clock is fixed.
export const FIXED_NOW_SECONDS = 1_800_000_000;
let randomCounter = 0;
crypto.getRandomValues = (<T extends ArrayBufferView>(buf: T): T => {
  const bytes = new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  for (let i = 0; i < bytes.length; i++) bytes[i] = randomCounter++ & 0xff;
  return buf;
}) as typeof crypto.getRandomValues;
Date.now = () => FIXED_NOW_SECONDS * 1000;

const runtime = (path: string) => import(pathToFileURL(join(tsDir, 'libs/proxy/runtime/src', path)).href);
const { runProxiedRequest, runDirectConnectRequest } = await runtime('dialer.ts');
const { evpBytesToKey } = await runtime('protocols/shadowsocks.ts');
const { encodeAtypAddress } = await runtime('bytes.ts');
const req = createRequire(join(tsDir, 'libs/proxy/runtime/package.json'));
const importDep = (spec: string) => import(pathToFileURL(req.resolve(spec)).href);
const { gcm } = await importDep('@noble/ciphers/aes.js');
const { chacha20poly1305 } = await importDep('@noble/ciphers/chacha.js');
const { hkdf } = await importDep('@noble/hashes/hkdf.js');
const { sha1 } = await importDep('@noble/hashes/legacy.js');
const { blake3 } = await importDep('@noble/hashes/blake3.js');

const enc = (s: string) => new Uint8Array(Buffer.from(s, 'utf8'));
const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const cat = (...parts: Uint8Array[]) => new Uint8Array(Buffer.concat(parts));
const startsWith = (written: Uint8Array, prefix: Uint8Array) =>
  written.length >= prefix.length && Buffer.from(written.subarray(0, prefix.length)).equals(Buffer.from(prefix));
const indexOf = (written: Uint8Array, needle: string) => Buffer.from(written).indexOf(needle);

const HTTP_OK = enc('HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 11\r\n\r\nhello proxy');

// A server script maps everything the client has written so far to
// everything the server has sent so far, plus whether it is done sending.
type Script = (written: Uint8Array) => { out: Uint8Array; done: boolean };

/** After the client has written `marker` (an HTTP head terminator by
 * default) the server answers with `reply`. */
const afterHead = (base: Uint8Array, reply: Uint8Array, marker = '\r\n\r\n'): Script => written => {
  const first = indexOf(written, marker);
  if (first < 0) return { out: base, done: false };
  return { out: cat(base, reply), done: true };
};

const makeFake = (script: Script) => {
  const log = { connects: [] as unknown[], tls: [] as unknown[] };
  let written = new Uint8Array(0);
  let sent = 0;
  const events: { afterWritten: number; data: string }[] = [];
  let finished = false;
  let wake: (() => void) | null = null;
  let queue: Uint8Array[] = [];
  const evaluate = () => {
    if (finished) return;
    const { out, done } = script(written);
    if (out.length > sent) {
      const delta = out.subarray(sent);
      events.push({ afterWritten: written.length, data: hex(delta) });
      queue.push(delta.slice());
      sent = out.length;
    }
    if (done) finished = true;
    wake?.();
  };
  const socket = {
    readable: new ReadableStream<Uint8Array>({
      async pull(controller) {
        while (queue.length === 0 && !finished) await new Promise<void>(r => { wake = r; });
        wake = null;
        if (queue.length > 0) {
          controller.enqueue(queue.shift()!);
          return;
        }
        controller.close();
      },
    }),
    writable: new WritableStream<Uint8Array>({
      write(chunk) {
        written = cat(written, chunk);
        evaluate();
      },
    }),
    close: async () => {},
  };
  const socketDial = {
    async connect(host: string, port: number, opts?: { tls?: boolean }) {
      log.connects.push({ host, port, tls: opts?.tls === true });
      queueMicrotask(evaluate);
      return socket;
    },
    async startTls(transport: { readable: ReadableStream; writable: WritableStream }, opts: Record<string, unknown>) {
      log.tls.push({
        host: opts.host,
        verifyHost: opts.verifyHost ?? null,
        alpn: opts.alpn ?? null,
        insecure: opts.insecure === true,
      });
      const prefix = opts.prefix as Uint8Array | undefined;
      if (prefix && prefix.byteLength > 0) {
        const w = transport.writable.getWriter();
        await w.write(prefix);
        w.releaseLock();
      }
      return transport;
    },
  };
  return { socketDial, log, events, written: () => written };
};

// --- WebSocket server side ---------------------------------------------------

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

/** One server frame, unmasked unless asked. */
const wsFrame = (opcode: number, payload: Uint8Array, opts: { fin?: boolean; masked?: boolean; rsv?: number } = {}) => {
  const len = payload.length;
  const maskBit = opts.masked ? 0x80 : 0;
  const head = [((opts.fin ?? true) ? 0x80 : 0) | (opts.rsv ?? 0) | opcode];
  if (len <= 125) head.push(maskBit | len);
  else if (len <= 0xffff) head.push(maskBit | 126, len >> 8, len & 0xff);
  else head.push(maskBit | 127, 0, 0, 0, 0, (len >>> 24) & 0xff, (len >>> 16) & 0xff, (len >>> 8) & 0xff, len & 0xff);
  const mask = opts.masked ? [1, 2, 3, 4] : [];
  const body = opts.masked ? payload.map((b, i) => b ^ mask[i & 3]!) : payload;
  return cat(new Uint8Array([...head, ...mask]), body);
};
const wsBinary = (payload: Uint8Array, opts?: { fin?: boolean }) => wsFrame(0x2, payload, opts);

/** The payloads of the complete masked client frames in `bytes`, joined. */
const unmaskClientFrames = (bytes: Uint8Array) => {
  const parts: Uint8Array[] = [];
  let at = 0;
  for (;;) {
    if (bytes.length < at + 2) break;
    let len = bytes[at + 1]! & 0x7f;
    let head = 2;
    if (len === 126) {
      if (bytes.length < at + 4) break;
      len = (bytes[at + 2]! << 8) | bytes[at + 3]!;
      head = 4;
    } else if (len === 127) {
      if (bytes.length < at + 10) break;
      len = Number(Buffer.from(bytes.subarray(at + 2, at + 10)).readBigUInt64BE());
      head = 10;
    }
    if (bytes.length < at + head + 4 + len) break;
    const mask = bytes.subarray(at + head, at + head + 4);
    parts.push(bytes.subarray(at + head + 4, at + head + 4 + len).map((b, i) => b ^ mask[i & 3]!));
    at += head + 4 + len;
  }
  return cat(...parts);
};

/** Answers the upgrade (101 with the right accept unless `upgrade` says
 * otherwise); once the tunnelled HTTP request is through, sends `frames`.
 * `final` ends the script after the upgrade reply. */
const wsServer = (opts: { upgrade?: (accept: string) => string; frames?: Uint8Array[]; final?: boolean }): Script => written => {
  const headEnd = indexOf(written, '\r\n\r\n');
  if (headEnd < 0) return { out: new Uint8Array(0), done: false };
  const key = /Sec-WebSocket-Key: (\S+)/.exec(Buffer.from(written.subarray(0, headEnd)).toString('latin1'))![1]!;
  const accept = Buffer.from(sha1(enc(key + WS_GUID))).toString('base64');
  const upgrade = enc(opts.upgrade
    ? opts.upgrade(accept)
    : `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
  if (opts.final) return { out: upgrade, done: true };
  const tunnelled = unmaskClientFrames(written.subarray(headEnd + 4));
  if (Buffer.from(tunnelled).indexOf('\r\n\r\n') < 0) return { out: upgrade, done: false };
  return { out: cat(upgrade, ...(opts.frames ?? [])), done: true };
};

// --- Shadowsocks server side -------------------------------------------------

const leNonce = (n: number) => {
  const out = new Uint8Array(12);
  let c = BigInt(n);
  for (let i = 0; i < 12; i++) { out[i] = Number(c & 0xffn); c >>= 8n; }
  return out;
};
const aead = (chacha: boolean, key: Uint8Array) => ({
  seal: (n: number, pt: Uint8Array) => (chacha ? chacha20poly1305(key, leNonce(n)) : gcm(key, leNonce(n))).encrypt(pt),
});
const be16 = (n: number) => new Uint8Array([(n >> 8) & 0xff, n & 0xff]);

/** SIP004 server: its own salt, then length/payload chunk pairs. */
const ssServer = (method: string, password: string, payload: Uint8Array, opts: { chunk?: number; tamper?: boolean; zeroLength?: boolean } = {}): Script => {
  const keyLen = method === 'aes-128-gcm' ? 16 : 32;
  const chacha = method === 'chacha20-ietf-poly1305';
  const salt = new Uint8Array(keyLen).fill(0xa5);
  const key = hkdf(sha1, evpBytesToKey(password, keyLen), salt, enc('ss-subkey'), keyLen);
  const c = aead(chacha, key);
  const parts: Uint8Array[] = [salt];
  let n = 0;
  if (opts.zeroLength) {
    parts.push(c.seal(n++, be16(0)));
  } else {
    const size = opts.chunk ?? payload.length;
    for (let off = 0; off < payload.length; off += size) {
      const piece = payload.subarray(off, off + size);
      parts.push(c.seal(n++, be16(piece.length)), c.seal(n++, piece));
    }
  }
  const out = cat(...parts);
  if (opts.tamper) out[keyLen + 3]! ^= 0x01;
  // Answer once the client's HTTP request head is through (encrypted, so
  // wait for the salt plus the address chunk plus more).
  return written => (written.length > keyLen + 2 + 16 + 7 + 16 + 40 ? { out, done: true } : { out: new Uint8Array(0), done: false });
};

/** SIP022 server: salt, sealed fixed response header echoing the client
 * salt, then the first chunk and more chunks. */
const ss2022Server = (
  method: string,
  pskB64: string,
  payload: Uint8Array,
  opts: { type?: number; skew?: number; badEcho?: boolean; split?: boolean } = {},
): Script => {
  const keyLen = method === '2022-blake3-aes-128-gcm' ? 16 : 32;
  const chacha = method === '2022-blake3-chacha20-poly1305';
  const psk = new Uint8Array(Buffer.from(pskB64, 'base64'));
  return written => {
    if (written.length < keyLen + 11 + 16 + 40) return { out: new Uint8Array(0), done: false };
    const clientSalt = written.subarray(0, keyLen);
    const salt = new Uint8Array(keyLen).fill(0x5a);
    const key = blake3(cat(psk, salt), { dkLen: keyLen, context: enc('shadowsocks 2022 session subkey') });
    const c = aead(chacha, key);
    const first = opts.split ? payload.subarray(0, 5) : payload;
    const fixed = new Uint8Array(1 + 8 + keyLen + 2);
    fixed[0] = opts.type ?? 0x01;
    new DataView(fixed.buffer).setBigUint64(1, BigInt(FIXED_NOW_SECONDS - (opts.skew ?? 0)), false);
    fixed.set(clientSalt, 9);
    if (opts.badEcho) fixed[9]! ^= 0xff;
    fixed.set(be16(first.length), 9 + keyLen);
    const parts = [salt, c.seal(0, fixed), c.seal(1, first)];
    if (opts.split) {
      const rest = payload.subarray(5);
      parts.push(c.seal(2, be16(rest.length)), c.seal(3, rest));
    }
    return { out: cat(...parts), done: true };
  };
};

// --- Cases --------------------------------------------------------------------

type Target = { host: string; port: number; tls: boolean; sni?: string; verifyHost?: string; alpn?: string[] };
type Case = { name: string; config?: Record<string, unknown>; target: Target; script: Script; dialTimeoutMs?: number };

const get = { method: 'GET', path: '/v1/models', headers: [['accept', 'application/json']] };
const plain: Target = { host: 'api.example.com', port: 80, tls: false };
const vlessWs = { kind: 'vless-ws', name: 'w', host: 'ws.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef', path: '/tunnel' };
const VLESS_OK = new Uint8Array([0x00, 0x00]);
const HTTP_OK_300 = enc(`HTTP/1.1 200 OK\r\nContent-Length: 300\r\n\r\n${'z'.repeat(300)}`);
const tlsTarget: Target = { host: 'api.example.com', port: 443, tls: true };

const socksScript = (opts: { auth?: boolean; select?: number[]; authReply?: number[]; reply?: Uint8Array } = {}): Script =>
  written => {
    let out = new Uint8Array(opts.select ?? (opts.auth ? [0x05, 0x02] : [0x05, 0x00]));
    if (out[1] === 0xff || out[0] !== 0x05) return { out, done: true };
    let need = 3 + (opts.auth ? 1 : 0);
    if (written.length < need) return { out, done: false };
    if (out[1] === 0x02) {
      if (written.length <= need) return { out, done: false };
      out = cat(out, new Uint8Array(opts.authReply ?? [0x01, 0x00]));
      const ulen = written[need + 1]!;
      const plen = written[need + 2 + ulen]!;
      need += 3 + ulen + plen;
      if (opts.authReply && opts.authReply[1] !== 0x00) return { out, done: true };
    }
    if (written.length < need + 7) return { out, done: false };
    const reply = opts.reply ?? new Uint8Array([0x05, 0x00, 0x00, 0x01, 1, 2, 3, 4, 0x1f, 0x90]);
    if (reply[1] !== 0x00) return { out: cat(out, reply), done: true };
    out = cat(out, reply);
    return indexOf(written, '\r\n\r\n') >= 0 ? { out: cat(out, HTTP_OK), done: true } : { out, done: false };
  };

const PSK16 = Buffer.alloc(16, 7).toString('base64');
const PSK32 = Buffer.alloc(32, 9).toString('base64');

const cases: Case[] = [
  // HTTP CONNECT
  { name: 'connect plain target', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: plain,
    script: afterHead(new Uint8Array(0), cat(enc('HTTP/1.1 200 Connection established\r\n\r\n'), HTTP_OK), 'accept') },
  { name: 'connect tls target with auth', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false, username: 'üser', password: 'p:w' }, target: tlsTarget,
    script: afterHead(new Uint8Array(0), cat(enc('HTTP/1.1 200 OK\r\nVia: x\r\n\r\n'), HTTP_OK), 'accept') },
  { name: 'connect https proxy ipv6 target', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 443, tls: true, username: 'u' }, target: { host: '2001:db8::1', port: 8443, tls: false },
    script: afterHead(new Uint8Array(0), cat(enc('HTTP/1.0 200 \r\n\r\n'), HTTP_OK), 'accept') },
  { name: 'connect refused', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: plain,
    script: () => ({ out: enc('HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n'), done: true }) },
  { name: 'connect refused tls target', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: tlsTarget,
    script: () => ({ out: enc('HTTP/1.1 403 Forbidden\r\n\r\n'), done: true }) },
  { name: 'connect bad status line', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: plain,
    script: () => ({ out: enc('HTTP/2 200\r\n\r\n'), done: true }) },
  { name: 'connect eof', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: plain,
    script: () => ({ out: enc('HTTP/1.1 200'), done: true }) },
  { name: 'connect bad target host', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: { host: 'bad host', port: 80, tls: false },
    script: () => ({ out: new Uint8Array(0), done: true }) },
  { name: 'connect non-ascii target', config: { kind: 'http', name: 'p', host: 'proxy.local', port: 3128, tls: false }, target: { host: 'bücher.de', port: 80, tls: false },
    script: () => ({ out: new Uint8Array(0), done: true }) },
  // SOCKS5
  { name: 'socks5 no auth', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript() },
  { name: 'socks5 auth', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080, username: 'user', password: 'pass' }, target: tlsTarget, script: socksScript({ auth: true }) },
  { name: 'socks5 ipv4 target', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: { host: '10.1.2.3', port: 8080, tls: false }, script: socksScript() },
  { name: 'socks5 ipv6 target domain reply', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: { host: '::1', port: 80, tls: false },
    script: socksScript({ reply: cat(new Uint8Array([0x05, 0x00, 0x00, 0x03, 4]), enc('host'), new Uint8Array([0, 80])) }) },
  { name: 'socks5 auth demanded without creds', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ select: [0x05, 0x02] }) },
  { name: 'socks5 no acceptable methods', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ select: [0x05, 0xff] }) },
  { name: 'socks5 bad version', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ select: [0x04, 0x00] }) },
  { name: 'socks5 auth failed', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080, username: 'u', password: 'bad' }, target: plain, script: socksScript({ auth: true, authReply: [0x01, 0x01] }) },
  { name: 'socks5 connect failed', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ reply: new Uint8Array([0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0]) }) },
  { name: 'socks5 rsv non-zero', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ reply: new Uint8Array([0x05, 0x00, 0x07, 0x01, 0, 0, 0, 0, 0, 0]) }) },
  { name: 'socks5 unknown atyp', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: socksScript({ reply: new Uint8Array([0x05, 0x00, 0x00, 0x09]) }) },
  { name: 'socks5 eof', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: plain, script: () => ({ out: new Uint8Array([0x05]), done: true }) },
  { name: 'socks5 host too long', config: { kind: 'socks5', name: 's', host: 'socks.local', port: 1080 }, target: { host: `${'a'.repeat(252)}.com`, port: 80, tls: false }, script: socksScript() },
  // Trojan
  { name: 'trojan plain target', config: { kind: 'trojan', name: 't', host: 'trojan.local', port: 443, password: 'secret' }, target: plain, script: afterHead(new Uint8Array(0), HTTP_OK, 'accept') },
  { name: 'trojan tls target sni insecure', config: { kind: 'trojan', name: 't', host: 'trojan.local', port: 443, password: 'pässword', sni: 'front.example', allowInsecure: true }, target: { ...tlsTarget, sni: 'sni.example', alpn: ['http/1.1'] },
    script: afterHead(new Uint8Array(0), HTTP_OK, 'accept') },
  { name: 'trojan ipv4 target verify host', config: { kind: 'trojan', name: 't', host: 'trojan.local', port: 443, password: 'x', allowInsecure: false }, target: { host: '192.0.2.10', port: 443, tls: true, verifyHost: 'cert.example' },
    script: afterHead(new Uint8Array(0), HTTP_OK, 'accept') },
  // VLESS over TLS
  { name: 'vless tcp', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef' }, target: plain,
    script: afterHead(new Uint8Array(0), cat(new Uint8Array([0x00, 0x00]), HTTP_OK), 'accept') },
  { name: 'vless tcp addons split', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '0123456789ABCDEF0123456789ABCDEF' }, target: tlsTarget,
    script: afterHead(new Uint8Array(0), cat(new Uint8Array([0x00, 0x03, 9, 9, 9]), HTTP_OK), 'accept') },
  { name: 'vless bad version', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef' }, target: plain,
    script: afterHead(new Uint8Array(0), new Uint8Array([0x01, 0x00]), 'accept') },
  { name: 'vless bad version tls target', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef' }, target: tlsTarget,
    script: () => ({ out: new Uint8Array([0x02, 0x00]), done: true }) },
  { name: 'vless eof in addons', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef' }, target: plain,
    script: afterHead(new Uint8Array(0), new Uint8Array([0x00, 0x05, 1]), 'accept') },
  { name: 'vless eof before prefix', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: '01234567-89ab-cdef-0123-456789abcdef' }, target: plain,
    script: afterHead(new Uint8Array(0), new Uint8Array([0x00]), 'accept') },
  { name: 'vless malformed uuid', config: { kind: 'vless-tcp', name: 'v', host: 'vless.local', port: 443, uuid: 'not-a-uuid' }, target: plain, script: () => ({ out: new Uint8Array(0), done: true }) },
  // VLESS over WebSocket
  { name: 'vless ws', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(HTTP_OK)] }) },
  {
    name: 'vless ws host path fragments ping',
    config: { ...vlessWs, wsHost: 'cdn.example', path: '/t?ed=2048' },
    target: tlsTarget,
    script: wsServer({
      frames: [
        wsFrame(0x1, cat(VLESS_OK, HTTP_OK.subarray(0, 10)), { fin: false }),
        wsFrame(0x9, enc('hi')),
        wsFrame(0xa, enc('unsolicited')),
        wsFrame(0x0, HTTP_OK.subarray(10, 30), { fin: false }),
        wsFrame(0x0, HTTP_OK.subarray(30)),
      ],
    }),
  },
  {
    name: 'vless ws 16-bit frames',
    config: { ...vlessWs },
    target: { host: `${'a'.repeat(196)}.com`, port: 80, tls: false },
    script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(HTTP_OK_300)] }),
  },
  {
    // The VLESS header is 23 bytes plus the host: 125 and 126 straddle the
    // 7-bit length boundary.
    name: 'vless ws 125-byte frame',
    config: { ...vlessWs },
    target: { host: `${'b'.repeat(98)}.com`, port: 80, tls: false },
    script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(HTTP_OK)] }),
  },
  {
    name: 'vless ws 126-byte frame',
    config: { ...vlessWs },
    target: { host: `${'b'.repeat(99)}.com`, port: 80, tls: false },
    script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(HTTP_OK)] }),
  },
  {
    name: 'vless ws close frame ends body',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(enc('HTTP/1.1 200 OK\r\n\r\nuntil close')), wsFrame(0x8, new Uint8Array([0x03, 0xe8]))] }),
  },
  {
    name: 'vless ws eof between frames ends body',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(enc('HTTP/1.1 200 OK\r\n\r\nuntil eof')), new Uint8Array([0x82])] }),
  },
  { name: 'vless ws rejected', config: { ...vlessWs }, target: plain, script: wsServer({ final: true, upgrade: () => 'HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n' }) },
  {
    name: 'vless ws bad accept',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ final: true, upgrade: () => 'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: AAAA\r\n\r\n' }),
  },
  {
    name: 'vless ws missing upgrade header',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ final: true, upgrade: accept => `HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n` }),
  },
  {
    name: 'vless ws connection without upgrade token',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ final: true, upgrade: accept => `HTTP/1.1 101 Switching Protocols\r\nUpgrade: WebSocket\r\nConnection: keep-alive, x\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n` }),
  },
  {
    name: 'vless ws unoffered subprotocol',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ final: true, upgrade: accept => `HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: keep-alive, Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\nSec-WebSocket-Protocol: chat\r\n\r\n` }),
  },
  { name: 'vless ws header without colon', config: { ...vlessWs }, target: plain, script: wsServer({ final: true, upgrade: () => 'HTTP/1.1 101 Switching Protocols\r\nnocolon\r\n\r\n' }) },
  { name: 'vless ws bad status line', config: { ...vlessWs }, target: plain, script: wsServer({ final: true, upgrade: () => 'HTTP/2 101\r\n\r\n' }) },
  { name: 'vless ws eof before head', config: { ...vlessWs }, target: plain, script: wsServer({ final: true, upgrade: () => 'HTTP/1.1 101 Switching' }) },
  { name: 'vless ws masked server frame', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsFrame(0x2, VLESS_OK, { masked: true })] }) },
  { name: 'vless ws reserved opcode', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsFrame(0x3, VLESS_OK)] }) },
  { name: 'vless ws reserved bits', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsFrame(0x2, VLESS_OK, { rsv: 0x40 })] }) },
  { name: 'vless ws orphan continuation', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsFrame(0x0, VLESS_OK)] }) },
  {
    name: 'vless ws interleaved message',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ frames: [wsFrame(0x2, VLESS_OK, { fin: false }), wsFrame(0x2, HTTP_OK)] }),
  },
  { name: 'vless ws long control frame', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsBinary(VLESS_OK), wsFrame(0x9, new Uint8Array(126))] }) },
  { name: 'vless ws fragmented control frame', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsBinary(VLESS_OK), wsFrame(0x9, enc('x'), { fin: false })] }) },
  {
    name: 'vless ws 64-bit length past safe integer',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ frames: [new Uint8Array([0x82, 0x7f, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05])] }),
  },
  {
    name: 'vless ws 64-bit length msb',
    config: { ...vlessWs },
    target: plain,
    script: wsServer({ frames: [new Uint8Array([0x82, 0x7f, 0x80, 0, 0, 0, 0, 0, 0, 1])] }),
  },
  { name: 'vless ws eof mid frame', config: { ...vlessWs }, target: plain, script: wsServer({ frames: [wsBinary(VLESS_OK), wsBinary(HTTP_OK).subarray(0, 20)] }) },
  { name: 'vless ws bad path', config: { ...vlessWs, path: '/a b' }, target: plain, script: wsServer({ final: true }) },
  // Shadowsocks AEAD
  ...['aes-128-gcm', 'aes-256-gcm', 'chacha20-ietf-poly1305'].map((method): Case => ({
    name: `ss ${method}`,
    config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method, password: 'pässword' },
    target: plain,
    script: ssServer(method, 'pässword', HTTP_OK, { chunk: 7 }),
  })),
  { name: 'ss tls target', config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method: 'aes-256-gcm', password: 'pw' }, target: { host: '2001:db8::2', port: 443, tls: true },
    script: ssServer('aes-256-gcm', 'pw', HTTP_OK) },
  { name: 'ss tampered first chunk', config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method: 'aes-128-gcm', password: 'pw' }, target: plain,
    script: ssServer('aes-128-gcm', 'pw', HTTP_OK, { tamper: true }) },
  { name: 'ss tampered chacha', config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method: 'chacha20-ietf-poly1305', password: 'pw' }, target: plain,
    script: ssServer('chacha20-ietf-poly1305', 'pw', HTTP_OK, { tamper: true }) },
  { name: 'ss zero length chunk', config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method: 'aes-128-gcm', password: 'pw' }, target: plain,
    script: ssServer('aes-128-gcm', 'pw', HTTP_OK, { zeroLength: true }) },
  { name: 'ss eof before salt', config: { kind: 'ss', name: 's', host: 'ss.local', port: 8388, method: 'aes-128-gcm', password: 'pw' }, target: plain,
    script: () => ({ out: new Uint8Array(5), done: true }) },
  // Shadowsocks 2022
  { name: 'ss2022 aes-128', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-128-gcm', passwordBase64: PSK16 }, target: plain,
    script: ss2022Server('2022-blake3-aes-128-gcm', PSK16, HTTP_OK) },
  { name: 'ss2022 aes-256 split', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-256-gcm', passwordBase64: PSK32 }, target: tlsTarget,
    script: ss2022Server('2022-blake3-aes-256-gcm', PSK32, HTTP_OK, { split: true }) },
  { name: 'ss2022 chacha', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-chacha20-poly1305', passwordBase64: PSK32 }, target: plain,
    script: ss2022Server('2022-blake3-chacha20-poly1305', PSK32, HTTP_OK, { skew: 29 }) },
  { name: 'ss2022 skew', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-128-gcm', passwordBase64: PSK16 }, target: plain,
    script: ss2022Server('2022-blake3-aes-128-gcm', PSK16, HTTP_OK, { skew: -31 }) },
  { name: 'ss2022 bad echo', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-128-gcm', passwordBase64: PSK16 }, target: plain,
    script: ss2022Server('2022-blake3-aes-128-gcm', PSK16, HTTP_OK, { badEcho: true }) },
  { name: 'ss2022 bad type', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-128-gcm', passwordBase64: PSK16 }, target: plain,
    script: ss2022Server('2022-blake3-aes-128-gcm', PSK16, HTTP_OK, { type: 0 }) },
  { name: 'ss2022 psk length', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-256-gcm', passwordBase64: PSK16 }, target: plain,
    script: () => ({ out: new Uint8Array(0), done: true }) },
  { name: 'ss2022 psk base64', config: { kind: 'ss2022', name: 's', host: 'ss.local', port: 8388, method: '2022-blake3-aes-256-gcm', passwordBase64: 'a' }, target: plain,
    script: () => ({ out: new Uint8Array(0), done: true }) },
  // Direct connect
  { name: 'direct plain', target: { host: 'api.example.com', port: 8080, tls: false }, script: afterHead(new Uint8Array(0), HTTP_OK) },
  { name: 'direct tls ipv6', target: { host: '2001:db8::3', port: 443, tls: true }, script: afterHead(new Uint8Array(0), HTTP_OK) },
];

const describe = (error: unknown) => {
  const e = error as Error & { stage?: string };
  return { name: e.name, stage: e.stage ?? null, message: e.message };
};

const transcripts = [];
for (const c of cases) {
  randomCounter = 0;
  if (process.env.GOLDEN_TRACE) console.error(`case: ${c.name}`);
  const fake = makeFake(c.script);
  const options = { socketDial: fake.socketDial, ...(c.dialTimeoutMs === undefined ? {} : { dialTimeoutMs: c.dialTimeoutMs }) };
  let outcome;
  try {
    const response: Response = c.config
      ? await runProxiedRequest(c.config, c.target, get, options)
      : await runDirectConnectRequest(c.target, get, options);
    let body;
    try {
      body = { text: await response.text() };
    } catch (error) {
      body = { error: describe(error) };
    }
    outcome = { status: response.status, headers: [...response.headers], body };
  } catch (error) {
    outcome = { error: describe(error) };
  }
  transcripts.push({
    name: c.name,
    config: c.config ?? null,
    target: c.target,
    connects: fake.log.connects,
    tls: fake.log.tls,
    events: fake.events,
    written: hex(fake.written()),
    ...outcome,
  });
}

// The literal-versus-domain split of the SOCKS-style address frame, on the
// spellings where IP parsers disagree.
const atypHosts = [
  '1.2.3.4', '0.0.0.0', '255.255.255.255', '256.1.1.1', '01.2.3.4', '1.2.3.04', '1.2.3', '1.2.3.4.5', '1.2.3.4.',
  '0x7f.0.0.1', ' 1.2.3.4', '1.2.3.4 ', '::', '::1', ':::1', '2001:db8::1', '2001:DB8::A', '0001:0002::0003', '00001::1',
  '1:2:3:4:5:6:7:8', '1:2:3:4:5:6:7:8:9', '1::2:3:4:5:6:7', '1:2:3:4:5:6:7::', '::2:3:4:5:6:7:8', '::ffff:1.2.3.4',
  '::FFFF:1.2.3.4', '::1.2.3.4', '::ffff:01.2.3.4', '::ffff:1.2.3', '64:ff9b::192.0.2.33', '1:2:3:4:5:6:1.2.3.4',
  '1:2:3:4:5:6:7:1.2.3.4', 'fe80::1%eth0', 'fe80::1%25eth0', '[::1]', 'example.com', 'EXAMPLE.com', 'a',
];
const atyp = atypHosts.map(host => ({ host, hex: hex(encodeAtypAddress(host, { v4: 0x01, domain: 0x03, v6: 0x04 })) }));

const out = join(repoRoot, 'crates/libs/proxy/tests/proxy-dial.generated.json');
writeFileSync(out, `${JSON.stringify({ fixedNowSeconds: FIXED_NOW_SECONDS, request: get, transcripts, atyp }, null, 2)}\n`);
console.log(`wrote ${transcripts.length} transcripts to ${out}`);
