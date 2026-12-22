// Signing in, accounts, groups and what they may do.

import { createHash, createHmac, generateKeyPairSync, sign as signWith } from 'node:crypto';

import { cbor } from '../cbor.mts';
import { mutated } from '../upstreams/mutate.mts';
import { type Ask, chance, oneOf, PASSWORDS, pick, SESSIONS, type Suite, TOTP_SECRET, type World } from './harness.mts';

type Any = any;

/** One of `makers`, each as often as its weight says. */
export const weighted = <T,>(makers: [number, T][]): T => {
  let at = pick(makers.reduce((sum, [weight]) => sum + weight, 0));
  return makers.find(([weight]) => (at -= weight) < 0)![1];
};
/** `body`, spoiled now and then. */
export const spoiled = (body: unknown) => chance(90) ? body : chance(10) ? oneOf(['', '{', '[]', 'null', '"x"', '\uFEFF{}']) : mutated(body);

const BASE32 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
const totp = (secret: string, now: number) => {
  let bits = '';
  for (const digit of secret) bits += BASE32.indexOf(digit).toString(2).padStart(5, '0');
  const key = Buffer.from(bits.match(/.{8}/g)!.map(byte => parseInt(byte, 2)));
  const step = Buffer.alloc(8);
  step.writeBigUInt64BE(BigInt(Math.floor(now / 30_000)));
  const mac = createHmac('sha1', key).update(step).digest();
  return String((mac.readUInt32BE(mac[19]! & 15) & 0x7fff_ffff) % 1_000_000).padStart(6, '0');
};
const codeFor = (secret: string | undefined, now: number) => chance(12) ? oneOf(['000000', '', 'abc', '12345', '1234567']) : totp(secret ?? TOTP_SECRET, now + oneOf([0, 0, 0, -30_000, 30_000, 60_000, -90_000])).replace(/^.../, oneOf(['$&', '$&', ' $&', '$& ']));

const ID = [0, -1, 1.5, 'x', 99];
const session = (id: string): [string, string][] => [['x-floway-session', id]];
const anySession = async (world: World) => {
  const known = await world.one("SELECT id FROM sessions WHERE user_id != 1 AND id NOT IN ('s-disabled', 's-gone')", ['s-admin']);
  return session(known ?? 's-admin');
};

// --- Signing in -------------------------------------------------------------------
let challenges: string[] = [];
let recovery: string[] = [];
let passkeyChallenges: { challenge: string; key: string }[] = [];
let assertions: { challenge: string; key: string }[] = [];
let authenticators: { id: Buffer; privateKey: Any; counter: number }[] = [];

const RP = 'floway.example';
const sha256 = (data: Uint8Array | string) => createHash('sha256').update(data).digest();
const authenticatorData = (flags: number, counter: number, attested: Buffer) => {
  const count = Buffer.alloc(4);
  count.writeUInt32BE(counter);
  return Buffer.concat([sha256(chance(97) ? RP : 'other.example'), Buffer.from([flags]), count, attested]);
};
const clientData = (type: string, challenge: string) => Buffer.from(JSON.stringify({ type, challenge, origin: chance(95) ? `https://${RP}` : 'https://other.example', crossOrigin: false })).toString('base64url');
const envelope = (id: Buffer, response: object) => ({ id: id.toString('base64url'), rawId: id.toString('base64url'), type: 'public-key', response, clientExtensionResults: {} });
const registration = (challenge: string) => {
  const { publicKey, privateKey } = generateKeyPairSync('ec', { namedCurve: 'P-256' });
  const { x, y }: Any = publicKey.export({ format: 'jwk' });
  const id = Buffer.from(Array.from({ length: 16 }, () => pick(256)));
  authenticators.push({ id, privateKey, counter: 1 });
  const cose = new Map<Any, Any>([[1, 2], [3, -7], [-1, 1], [-2, Buffer.from(x, 'base64url')], [-3, Buffer.from(y, 'base64url')]]);
  const attested = Buffer.concat([Buffer.alloc(16, 7), Buffer.from([0, 16]), id, cbor(cose)]);
  const attestation = new Map<Any, Any>([['fmt', 'none'], ['attStmt', new Map()], ['authData', authenticatorData(0x45, 0, attested)]]);
  return envelope(id, { clientDataJSON: clientData('webauthn.create', challenge), attestationObject: cbor(attestation).toString('base64url'), transports: oneOf([['internal', 'hybrid'], ['usb'], undefined]) });
};
const assertion = (challenge: string) => {
  const known = authenticators.length === 0 ? { id: Buffer.from('nobody'), privateKey: generateKeyPairSync('ec', { namedCurve: 'P-256' }).privateKey, counter: 0 } : oneOf(authenticators);
  known.counter += oneOf([1, 1, 1, 0]);
  const data = authenticatorData(5, known.counter, Buffer.alloc(0));
  const client = clientData('webauthn.get', challenge);
  const signature = signWith('sha256', Buffer.concat([data, sha256(Buffer.from(client, 'base64url'))]), known.privateKey);
  return envelope(known.id, { clientDataJSON: client, authenticatorData: data.toString('base64url'), signature: signature.toString('base64url'), ...(chance(50) ? { userHandle: 'Mg' } : {}) });
};
const HTTPS: [string, string][] = [['x-forwarded-proto', 'https']];
const site = () => chance(94) ? HTTPS : oneOf<[string, string][]>([[], [['x-forwarded-host', 'other.example:8443'], ['x-forwarded-proto', 'http']]]);

export const signIn: Suite = {
  env: () => chance(85) ? {} : oneOf<Record<string, string>>([{ WEBAUTHN_RP_ID: RP, WEBAUTHN_RP_NAME: 'Näme', WEBAUTHN_ORIGIN: `https://${RP}` }, { ADMIN_KEY: '', NODE_ENV: 'production' }, { ADMIN_KEY: '' }]),
  reset: () => { challenges = []; recovery = []; passkeyChallenges = []; assertions = []; authenticators = []; },
  request: async world => {
    const { now } = world;
    const own = await anySession(world);
    const secretOf = async () => {
      const [found] = await world.rows(`SELECT secret FROM user_totp WHERE user_id = (SELECT user_id FROM sessions WHERE id = '${own[0]![1]}')`);
      return found?.secret;
    };
    const ask = await weighted<() => Promise<Ask> | Ask>([
      [14, () => {
        const name = oneOf(Object.keys(PASSWORDS));
        return { method: 'POST', path: '/auth/login', body: spoiled({ username: oneOf([name, name, name, name.toUpperCase(), 'octo', 'who', '']), password: chance(85) ? PASSWORDS[name] : oneOf(['admin-key', 'wrong', '']) }), as: [] };
      }],
      [6, () => ({ method: 'POST', path: '/auth/login', body: { username: 'careful', password: PASSWORDS.careful }, as: [] })],
      [10, async () => ({ method: 'POST', path: '/auth/login/2fa', body: spoiled({ challengeToken: chance(95) ? oneOf(challenges.length === 0 ? ['x'] : challenges.slice(-2)) : 'x', code: chance(75) ? codeFor(undefined, now) : oneOf(recovery.length === 0 ? ['aaaa-bbbb'] : recovery) }), as: [] })],
      [3, () => ({ method: 'POST', path: '/auth/logout', as: own })],
      [6, () => ({ path: '/auth/me', as: chance(70) ? own : oneOf(Object.values(SESSIONS)) })],
      [6, () => ({ path: '/api/users/me/security', as: own })],
      [6, () => ({ method: 'POST', path: '/api/users/me/totp/setup', as: own })],
      [9, async () => ({ method: 'POST', path: '/api/users/me/totp/enable', body: spoiled({ code: codeFor(await secretOf(), now) }), as: own })],
      [9, async () => ({ method: 'POST', path: '/api/users/me/totp/disable', body: spoiled(oneOf([{ code: codeFor(await secretOf(), now) }, { password: oneOf(Object.values(PASSWORDS)) }, { code: oneOf(recovery.length === 0 ? ['x'] : recovery) }, {}])), as: own })],
      [5, () => ({ path: '/api/users/me/passkeys', as: own })],
      [9, () => ({ method: 'POST', path: '/api/users/me/passkeys/register/options', headers: site(), as: chance(80) ? session('s-user') : own })],
      [12, () => {
        const { challenge, key } = oneOf(passkeyChallenges.length === 0 ? [{ challenge: 'x', key: 'x' }] : passkeyChallenges.slice(-2));
        return { method: 'POST', path: '/api/users/me/passkeys/register/verify', headers: site(), body: spoiled({ challengeKey: key, response: registration(challenge), ...(chance(60) ? { name: oneOf([' My key ', '', 'x'.repeat(90)]) } : {}) }), as: chance(90) ? session('s-user') : own };
      }],
      [3, async () => ({ method: 'DELETE', path: `/api/users/me/passkeys/${await world.one('SELECT id FROM user_passkeys', ID)}`, as: chance(80) ? session('s-user') : own })],
      [8, () => ({ method: 'POST', path: '/auth/passkey/options', headers: site(), body: spoiled(oneOf([{}, { username: 'user' }, { username: 'who' }, { username: 'disabled' }])), as: [] })],
      [12, () => {
        const { challenge, key } = oneOf(assertions.length === 0 ? [{ challenge: 'x', key: 'x' }] : assertions.slice(-2));
        return { method: 'POST', path: '/auth/passkey/verify', headers: site(), body: spoiled({ challengeKey: key, response: assertion(challenge) }), as: [] };
      }],
      [2, () => ({ path: oneOf(['/api/runtime-info', '/auth/nothing', '/api/nothing', '/api', '/nothing', '/auth/login']), as: chance(60) ? own : oneOf(Object.values(SESSIONS)) })],
    ])();
    return ask;
  },
  received: ({ path }, status, body) => {
    if (body?.challengeToken) challenges.push(body.challengeToken);
    if (body?.recoveryCodes) recovery = body.recoveryCodes;
    if (body?.challengeKey) (path.includes('register') ? passkeyChallenges : assertions).push({ key: body.challengeKey, challenge: body.options.challenge });
  },
};

// --- Accounts, groups and rules -----------------------------------------------------
const NAMES = ['user', 'new', 'New.One', 'a-b_c', 'x y', '', 'z'.repeat(65), 'admin'];
const GROUP_NAMES = ['Team', 'team', ' New ', '北京', 'Old', '', 'x'.repeat(200)];
const some = <T,>(values: T[], percent = 40) => values.filter(() => chance(percent));
const MODELS = [{ kind: 'exact', value: 'gpt-5' }, { kind: 'exact', value: 'o4' }, { kind: 'regex', value: '^gpt' }, { kind: 'regex', value: '(' }, { kind: 'regex', value: '.*mini$' }];
const UPSTREAM = ['up-1', 'up-1', 'up-2', 'up-gone'];
const scope = (): Any => oneOf<() => Any>([
  () => ({ kind: oneOf(['self', 'upstreams', 'users', 'groups']) }),
  () => ({ kind: 'upstream', upstreamId: oneOf(UPSTREAM) }),
  () => ({ kind: 'upstreamModel', upstreamId: oneOf(UPSTREAM), model: oneOf(MODELS) }),
  () => ({ kind: 'user', userId: oneOf([1, 2, 3, 3, 5, 99]) }),
  () => ({ kind: 'group', groupId: oneOf([1, 2, 3, 4]) }),
])();
const VALUES: Record<string, () => object> = {
  self: () => ({ 'Permission.View': chance(50) }),
  upstreams: () => ({ 'Model.Use': chance(50), ...(chance(50) ? { 'Upstream.View': chance(70) } : {}), ...(chance(40) ? { 'Upstream.Edit': oneOf(['off', 'models', 'full']) } : {}) }),
  upstreamModel: () => ({ 'Model.Use': chance(50) }),
  users: () => ({ 'User.ViewStats': chance(60), ...(chance(50) ? { 'Permission.View': chance(70) } : {}) }),
  groups: () => ({ 'Permission.View': chance(60) }),
};
const values = ({ kind }: Any) => (VALUES[kind] ?? VALUES[`${kind}s`]!)();
const principal = () => ({ kind: oneOf(['user', 'group']), id: oneOf([1, 2, 2, 3, 4, 99]) });
const rule = () => {
  const on = scope();
  return { principal: principal(), scope: on, sortOrder: pick(4), values: chance(95) ? values(on) : { 'Model.Use': true, 'Permission.View': true } };
};
const PREFERENCES = { quotaDisplay: 'used', language: null, uiTextEditor: true, mergeModelVariants: false, foldSmallSeries: true };

export const people: Suite = {
  request: async world => {
    const userId = () => world.one('SELECT id FROM users', ID);
    const groupId = () => world.one('SELECT id FROM groups', ID);
    const ruleId = () => world.one('SELECT id FROM access_records', ID);
    const groupIds = () => some([1, 2, 4, ...(chance(8) ? [3, 99] : [])]);
    const memberIds = () => some([1, 2, 3, 5, ...(chance(8) ? [6, 99] : [])]);
    const everyone = () => oneOf([SESSIONS.admin!, SESSIONS.user!, SESSIONS.user!, SESSIONS.nobody!, SESSIONS.careful!, SESSIONS.apiKey!, SESSIONS.key!]);
    return await weighted<() => Promise<Ask> | Ask>([
      [3, () => ({ path: '/api/users' })],
      [3, () => ({ path: '/api/user-directory' })],
      [3, () => ({ path: '/api/groups' })],
      [6, () => ({ method: 'POST', path: '/api/users', body: spoiled({ username: oneOf(NAMES), password: oneOf(['pw', 'pw', '']), isAdmin: chance(20), ...(chance(30) ? { enabled: chance(50) } : {}), ...(chance(60) ? { groupIds: groupIds() } : {}) }) })],
      [9, async () => ({
        method: 'PATCH', path: `/api/users/${await userId()}`,
        body: spoiled({ ...(chance(40) ? { username: oneOf(NAMES) } : {}), ...(chance(20) ? { password: 'pw2' } : {}), ...(chance(30) ? { isAdmin: chance(50) } : {}), ...(chance(30) ? { enabled: chance(70) } : {}), ...(chance(50) ? { groupIds: groupIds() } : {}) }),
        as: chance(80) ? SESSIONS.admin! : SESSIONS.adminApiKey!,
      })],
      [3, async () => ({ method: 'DELETE', path: `/api/users/${await userId()}` })],
      [5, () => ({ method: 'POST', path: '/api/groups', body: spoiled({ name: oneOf(GROUP_NAMES), hue: pick(365), ...(chance(60) ? { memberIds: memberIds() } : {}) }) })],
      [6, async () => ({ method: 'PATCH', path: `/api/groups/${await groupId()}`, body: spoiled({ ...(chance(50) ? { name: oneOf(GROUP_NAMES) } : {}), ...(chance(50) ? { hue: pick(365) } : {}), ...(chance(50) ? { memberIds: memberIds() } : {}) }) })],
      [2, async () => ({ method: 'DELETE', path: `/api/groups/${await groupId()}` })],
      [6, async () => ({ method: oneOf(['PUT', 'PUT', 'DELETE']), path: `/api/groups/${await groupId()}/members/${await userId()}` })],
      [6, () => ({ path: '/api/permissions', as: everyone() })],
      [4, () => ({ path: '/api/access-records', as: everyone() })],
      [12, () => ({ method: 'POST', path: '/api/access-records', body: spoiled(rule()) })],
      [8, async () => ({ method: 'PUT', path: `/api/access-records/${await ruleId()}`, body: spoiled(rule()) })],
      [3, async () => ({ method: 'DELETE', path: `/api/access-records/${await ruleId()}` })],
      [6, async () => {
        const all = await world.rows(`SELECT id FROM access_records WHERE json_extract(scope_json, '$.kind') = 'upstreamModel' AND json_extract(scope_json, '$.upstreamId') = '${chance(70) ? 'up-1' : 'up-2'}' ORDER BY sort_order, id`);
        const some = (all.length > 1 && chance(85) ? all : await world.rows('SELECT id FROM access_records LIMIT 3')).map(({ id }: Any) => id);
        const ids = [...some].sort(() => pick(3) - 1);
        return { method: 'POST', path: '/api/access-records/reorder', body: spoiled({ expectedIds: some, ids }) };
      }],
      [16, () => ({ method: 'POST', path: '/api/access-resolve', body: spoiled({ principal: principal(), scope: scope(), ...(chance(20) ? { excludeRecordId: 1 + pick(9) } : {}) }), as: everyone() })],
      [5, () => {
        const name = oneOf(['user', 'nobody', 'careful', 'admin']);
        return { method: 'PATCH', path: '/api/users/me/password', body: spoiled({ currentPassword: chance(85) ? PASSWORDS[name] : 'wrong', newPassword: PASSWORDS[name] }), as: chance(90) ? SESSIONS[name]! : everyone() };
      }],
      [6, () => ({ method: 'PATCH', path: '/api/users/me/preferences', body: spoiled(Object.fromEntries(Object.entries(PREFERENCES).filter(() => chance(50)))), as: everyone() })],
      [4, async () => ({ path: '/auth/me', as: everyone() })],
      [2, () => ({ path: oneOf(['/api/groups/1', '/api/users/1', '/api/nothing', '/api/', '/api/access-records/1']), as: everyone() })],
      [1, () => ({ method: 'HEAD', path: '/api/users' })],
    ])();
  },
};
