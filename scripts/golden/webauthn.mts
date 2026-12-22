// Vectors of passkeys: what `@simplewebauthn/server` makes of the responses of
// a software authenticator, intact and tampered with.
//
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs \
//     scripts/golden/webauthn.mts [count=200] [seed=7] [file]

import { createHash, generateKeyPairSync, sign as signWith } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, oneOf, pick, reseed } from './translate/random.mts';
import { repoRoot } from './translate/setup.mts';
import { mutated } from './upstreams/mutate.mts';

type Any = any;
const required = createRequire(join(process.env.FLOWAY_TS_DIR!, 'gateway/control-plane/package.json'));
const { verifyAuthenticationResponse, verifyRegistrationResponse } = await import(pathToFileURL(required.resolve('@simplewebauthn/server')).href);

const [count = '200', seed = '7', file = join(repoRoot, 'crates/libs/webauthn/tests/webauthn.generated.json')] = process.argv.slice(2);
reseed(Number(seed));

// --- CBOR ---------------------------------------------------------------------
const head = (major: number, value: number): Buffer => {
  const lead = major << 5;
  const size = value < 24 ? 0 : value < 256 ? 1 : value < 65_536 ? 2 : value < 2 ** 32 ? 4 : 8;
  if (size === 0) return Buffer.from([lead | value]);
  const bytes = Buffer.alloc(8);
  bytes.writeBigUInt64BE(BigInt(value));
  return Buffer.concat([Buffer.from([lead | { 1: 24, 2: 25, 4: 26, 8: 27 }[size]!]), bytes.subarray(8 - size)]);
};
const cbor = (value: Any): Buffer => {
  if (typeof value === 'number') return Number.isInteger(value) ? value < 0 ? head(1, -value - 1) : head(0, value) : Buffer.concat([Buffer.from([0xfb]), (() => { const bytes = Buffer.alloc(8); bytes.writeDoubleBE(value); return bytes; })()]);
  if (typeof value === 'string') return Buffer.concat([head(3, Buffer.byteLength(value)), Buffer.from(value)]);
  if (typeof value === 'boolean') return Buffer.from([value ? 0xf5 : 0xf4]);
  if (value === null) return Buffer.from([0xf6]);
  if (value instanceof Map) return Buffer.concat([head(5, value.size), ...[...value].flatMap(([key, entry]) => [cbor(key), cbor(entry)])]);
  if (Array.isArray(value)) return Buffer.concat([head(4, value.length), ...value.map(cbor)]);
  return Buffer.concat([head(2, value.length), value]);
};

// --- An authenticator -----------------------------------------------------------
const bytesOf = (text: string) => Buffer.from(text, 'base64url');
const sha256 = (data: Uint8Array | string) => createHash('sha256').update(data).digest();
const random = (length: number) => Buffer.from(Array.from({ length }, () => pick(256)));

const KINDS: Record<string, () => { cose: Map<Any, Any>; sign: (data: Buffer) => Buffer }> = {
  es256: () => ec('P-256', -7, 1, 'sha256'),
  es384: () => ec('P-384', -35, 2, 'sha384'),
  mixed: () => ec('P-384', -7, 2, 'sha256'),
  eddsa: () => {
    const { publicKey, privateKey } = generateKeyPairSync('ed25519');
    const { x }: Any = publicKey.export({ format: 'jwk' });
    return { cose: new Map<Any, Any>([[1, 1], [3, -8], [-1, 6], [-2, bytesOf(x)]]), sign: data => signWith(null, data, privateKey) };
  },
  rs256: () => {
    const { publicKey, privateKey } = generateKeyPairSync('rsa', { modulusLength: oneOf([1024, 2048]) });
    const { n, e }: Any = publicKey.export({ format: 'jwk' });
    return { cose: new Map<Any, Any>([[1, 3], [3, -257], [-1, bytesOf(n)], [-2, bytesOf(e)]]), sign: data => signWith('sha256', data, privateKey) };
  },
  mldsa: () => {
    const { publicKey, privateKey } = generateKeyPairSync('ml-dsa-44' as Any) as Any;
    const { pub }: Any = publicKey.export({ format: 'jwk' });
    return { cose: new Map<Any, Any>([[1, 7], [3, -48], [-1, bytesOf(pub)]]), sign: data => signWith(null, data, privateKey) };
  },
  es512: () => ec('P-521', -36, 3, 'sha512'),
};
const ec = (namedCurve: string, alg: number, crv: number, hash: string) => {
  const { publicKey, privateKey } = generateKeyPairSync('ec', { namedCurve });
  const { x, y }: Any = publicKey.export({ format: 'jwk' });
  return { cose: new Map<Any, Any>([[1, 2], [3, alg], [-1, crv], [-2, bytesOf(x)], [-3, bytesOf(y)]]), sign: (data: Buffer) => signWith(hash, data, privateKey) };
};

/** The same bytes with one of them another one, some gone or some more. */
const tampered = (bytes: Buffer): Buffer => {
  if (chance(80)) return bytes;
  const at = pick(Math.max(bytes.length, 1));
  return oneOf([
    () => Buffer.concat([bytes.subarray(0, at), random(1), bytes.subarray(at + 1)]),
    () => bytes.subarray(0, at),
    () => Buffer.concat([bytes, random(1 + pick(3))]),
    () => { const near = Buffer.from(bytes); near[Math.min(32 + pick(30), bytes.length - 1)]! ^= 1 << pick(8); return near; },
  ])();
};
const FLAGS = [0x41, 0x45, 0x45, 0x5d, 0x4d, 0x55, 0x40, 0x01, 0xc5];
const EXTENSIONS = [new Map([['credProtect', 2]]), new Map<Any, Any>([['a', new Map([['b', 1.5]])], ['é', true]]), [], 'x', new Map([[1, 1.0]])];
const expected = () => ({
  challenge: random(32).toString('base64url'),
  origin: oneOf(['https://floway.example', 'https://floway.example', 'http://localhost:8788', 'https://floway.example/', 'https://flöway.example', 'HTTPS://floway.example']),
  rpId: oneOf(['floway.example', 'floway.example', 'floway.example', 'localhost', 'flöway.example', 'a b', '']),
});
type Expected = ReturnType<typeof expected>;
const clientData = (type: string, { challenge, origin }: Expected) => ({
  type, challenge, origin, crossOrigin: false, ...(chance(10) ? { tokenBinding: oneOf<Any>([{ status: 'present', id: 'x' }, { status: 'supported' }, { status: 'not-supported' }, { status: 'notSupported' }, { status: 'gone' }, 'x', {}, null, []]) } : {}),
  ...(chance(6) ? { topOrigin: 'https://top.example', crossOrigin: chance(50) } : {}),
});
const encodedClientData = (data: unknown) => {
  const text = chance(3) ? oneOf(['', '{', 'null', '[]', '1', '\uFEFF{}']) : JSON.stringify(chance(12) ? mutated(data) ?? null : data);
  return Buffer.from(text).toString(chance(3) ? 'base64' : 'base64url');
};
const authenticatorData = (rpId: string, flags: number, counter: number, attested: Buffer) => {
  const count = Buffer.alloc(4);
  count.writeUInt32BE(counter);
  return Buffer.concat([sha256(rpId), Buffer.from([flags]), count, ...(flags & 0x40 ? [attested] : []), ...(flags & 0x80 ? [cbor(oneOf(EXTENSIONS))] : [])]);
};

const verdict = async (verify: () => Promise<Any>) => {
  try {
    return { ok: await verify() };
  } catch (error: Any) {
    // How the runtime puts it is its own affair.
    return { error: ['Error', 'SimpleWebAuthnError', 'InvalidBackupFlags'].includes(error.name) && !error.message.startsWith('CBOR') ? error.message : null };
  }
};

const cases: Any[] = [];
for (let index = 0; index < Number(count); index++) {
  const { cose, sign } = KINDS[oneOf(['es256', 'es256', 'es256', 'es384', 'mixed', 'eddsa', 'rs256', 'mldsa', 'es512'])]!();
  if (chance(5)) cose.delete(oneOf([...cose.keys()]));
  if (chance(5)) cose.set(oneOf([...cose.keys()]), oneOf<Any>([1, 'x', random(32), 1.5, null, 2 ** 40]));
  const credentialId = random(oneOf([16, 32, 64, 300]));
  const wanted = expected();
  const id = credentialId.toString('base64url');
  const envelope = (response: Any) => {
    const whole = { id, rawId: id, type: 'public-key', response, clientExtensionResults: {} };
    return chance(10) ? mutated(whole) : whole;
  };
  const publicKey = chance(3) ? Buffer.concat([Buffer.from('a301634f4b500327206745643235353139', 'hex'), Buffer.from('215820', 'hex'), random(32)]) : cbor(cose);
  const attested = Buffer.concat([random(16), (() => { const bytes = Buffer.alloc(2); bytes.writeUInt16BE(credentialId.length); return bytes; })(), credentialId, publicKey]);
  const attestation = new Map<Any, Any>([['fmt', chance(95) ? 'none' : oneOf<Any>(['odd', 1])], ['attStmt', chance(95) ? new Map() : new Map([['x', 1]])], ['authData', tampered(authenticatorData(chance(95) ? wanted.rpId : 'other.example', oneOf(FLAGS), oneOf([0, 0, 1, 7]), attested))]]);
  if (chance(3)) attestation.delete(oneOf([...attestation.keys()]));
  const registration = envelope({
    clientDataJSON: encodedClientData(clientData(chance(97) ? 'webauthn.create' : 'webauthn.get', wanted)),
    attestationObject: tampered(cbor(attestation)).toString('base64url'),
    ...(chance(70) ? { transports: oneOf<Any>([['internal', 'hybrid'], [], ['usb'], 'usb', null, 0]) } : {}),
  });
  cases.push({
    kind: 'registration', expected: wanted, response: registration,
    verdict: await verdict(async () => {
      const { verified, registrationInfo } = await verifyRegistrationResponse({
        response: structuredClone(registration), expectedChallenge: wanted.challenge, expectedOrigin: wanted.origin, expectedRPID: wanted.rpId, requireUserVerification: false,
      });
      const { credential, aaguid } = registrationInfo;
      return { verified, id: credential.id, publicKey: Buffer.from(credential.publicKey).toString('base64'), counter: credential.counter, transports: credential.transports ? JSON.stringify(credential.transports) : null, aaguid };
    }),
  });

  const data = authenticatorData(chance(95) ? wanted.rpId : 'other.example', oneOf([1, 5, 5, 0x1d, 0x11, 0, 0x45, 0x81]), oneOf([0, 0, 1, 7]), attested);
  const client = encodedClientData(clientData(chance(97) ? 'webauthn.get' : 'webauthn.create', wanted));
  const assertion = envelope({
    clientDataJSON: client,
    authenticatorData: tampered(data).toString('base64url'),
    signature: tampered(sign(Buffer.concat([data, sha256(Buffer.from(client, 'base64url'))]))).toString(chance(97) ? 'base64url' : 'base64'),
    ...(chance(70) ? { userHandle: oneOf<Any>(['MQ', '', null, 7]) } : {}),
  });
  const credential = { id, publicKey: new Uint8Array(tampered(cbor(cose))), counter: oneOf([0, 0, 0, 1, 7, -1]) };
  const stored = Buffer.from(credential.publicKey).toString('base64');
  cases.push({
    kind: 'authentication', expected: wanted, response: assertion, credential: { publicKey: stored, counter: credential.counter },
    verdict: await verdict(async () => {
      const { verified, authenticationInfo } = await verifyAuthenticationResponse({
        response: structuredClone(assertion), expectedChallenge: wanted.challenge, expectedOrigin: wanted.origin, expectedRPID: wanted.rpId, requireUserVerification: false, credential,
      });
      return { verified, newCounter: authenticationInfo.newCounter, userVerified: authenticationInfo.userVerified };
    }),
  });
}
writeFileSync(file, `${JSON.stringify(cases, null, 1).replace(/\n +/g, ' ').replaceAll('}, { "kind"', '},\n{ "kind"')}\n`);
const tally: Record<string, number> = {};
for (const { kind, verdict: { ok, error } } of cases) {
  const what = `${kind}: ${ok ? `verified ${ok.verified}` : String(error).slice(0, 60)}`;
  tally[what] = (tally[what] ?? 0) + 1;
}
console.log(Object.entries(tally).sort(([, a], [, b]) => b - a).map(([what, times]) => `${times} ${what}`).join('\n'));
