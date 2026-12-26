import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, many, oneOf, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

const { kimiCodeUpstreamRegistration } = await ts('../upstreams/kimi-code/runtime/src/index.ts');
const MODELS: [string, string][] = [
  ['kimi-for-coding', 'K2.8 Preview'], ['kimi-for-coding-highspeed', 'K2.7 Code Highspeed'], ['k3', 'K3'], ['k3-highspeed', 'K3 Highspeed'], ['k3-256k', 'K3 256K'], ['k3.1-pro', 'K3.1 Pro'],
  ['k3.1-pro-highspeed', 'K3.1 Pro Highspeed 2x Usage Cost'], ['kimi-for-coding-k3', 'k3'], ['kimi-for-coding-x', 'Kimi K3'], ['kimi-for-coding-y', ' K2.7  code\u00a0highspeed\nmore '], ['k2.7-code', 'K2.7 Code'],
  ['kimi-for-coding-z', 'K3 Preview Highspeed'], ['kimi-for-codingx', 'kimi-k3-code'], ['own', 'Own (Highspeed)'], ['own-2', 'Kimi'], ['own-3', 'kimi  k4-PRO'], ['k5-highspeed', 'K5-Highspeed'], ['new', '\ufeffK\u0130 high'],
];
const time = () => oneOf(['2026-01-02T08:00:00Z', '2026-01-09T10:11:12.123456789Z', '2026-01-02T03:04:05+08:00', '2026-01-02']);
const ratio = () => oneOf<unknown>(['0.25', '0', ' 1.5 ', 0.42, 0, 1, '1e-3', '0x10']);
const quota = () => ({ used_ratio: ratio(), reset_time: time() });
const pool = () => chance(90) ? quota() : null;
const usages = () => ({
  ...some({ usage: [50, () => ({ limit: '100', used: '7' })], limits: [50, () => []] }),
  usages: some({ limit_5h: [80, pool], limit_7d: [50, pool], limit_month_total: [60, pool], limit_month_code: [60, () => chance(90) ? { used_ratio: ratio() } : null] }),
});
const me = () => ({
  user_id: 'u-1', ...some({
    global_id: [50, () => 'g'], nickname: [80, () => oneOf(['Ann', ''])], status: [80, () => 'active'], region: [80, () => 'cn'], user_level: [80, () => oneOf([0, 3])], user_level_name: [80, () => 'Pro'], domain: [80, () => 1], domain_name: [80, () => 'd'],
    goods_version: [50, () => 2], username: [50, () => 'ann'], email: [50, () => 'a@example.com'], bio: [30, () => null], avatar: [50, () => 'https://a.example/a.png'],
    phone: [60, () => some({ country_code: [70, () => oneOf(['86', ''])], number: [70, () => oneOf(['5', '', null])] })], created_time: [50, time], last_login_time: [50, time],
  }),
});
const often = (made: () => unknown) => chance(85) ? made() : mutated(made());
const told = (url: string) => url.endsWith('/usages') ? often(usages) : url.endsWith('/me') ? often(me) : undefined;

/** What an account is told of itself, in chunks as clients of the data plane get them. */
export const accountAnswer = ({ url }: Sent): Answer | undefined => {
  const body = told(url);
  if (body === undefined) return undefined;
  if (chance(10)) return { fails: 'fetch failed' };
  return { status: chance(85) ? 200 : 429, headers: [['content-type', 'application/json']], chunks: [Buffer.from(JSON.stringify(chance(95) ? body : null)).toString('base64')] };
};

const efforts = () => {
  const valid_efforts = oneOf([['low', 'medium', 'high'], ['none', 'high'], ['none'], ['high']]);
  return { support: chance(90), valid_efforts, default_effort: chance(98) ? oneOf(valid_efforts) : 'gone' };
};
const model = ([id, name]: [string, string]) => ({
  id, display_name: name, context_length: oneOf([262144, 131072, 1000000]),
  ...some({ created: [60, () => 1761264000], supports_image_in: [60, () => chance(80)], supports_reasoning: [80, () => chance(90)], think_efforts: [70, efforts], supports_thinking_type: [60, () => oneOf(['only', 'both'])], object: [50, () => 'model'] }),
});
const listed = () => {
  const few = chance(70) ? MODELS.slice(0, 7) : MODELS.filter(() => chance(40));
  return { data: few.filter(([id]) => chance(id === 'own-2' ? 5 : 60)).map(model), object: 'list' };
};

const account = () => ({
  userId: 'u-1', globalId: oneOf([null, 'g']), nickname: '', status: 'active', region: 'cn', userLevel: 1, userLevelName: 'Pro', domain: 0, domainName: '', goodsVersion: null, username: null, email: 'a@example.com', bio: null, avatar: null,
  phone: oneOf([null, { countryCode: '86', number: '5' }]), createdTime: null, lastLoginTime: time(),
});
const probe = (data: () => unknown) => () => chance(25) ? null : ({
  attemptedAt: Date.UTC(...oneOf<[number, number, number, number, number, number]>([[2026, 0, 2, 3, 4, 0], [2026, 0, 2, 3, 0, 0], [2025, 11, 1, 0, 0, 0], [2030, 0, 1, 0, 0, 0]])),
  observation: chance(75) ? { fetchedAt: Date.UTC(2026, 0, 2, oneOf([0, 3]), oneOf([0, 3, 4])), data: data() } : null, error: oneOf([null, 'gone']),
});
const probes = { usageProbe: probe(usages), accountProbe: probe(account) };
export const state = () => chance(30) ? null : ({ usageProbe: probes.usageProbe(), accountProbe: probes.accountProbe() });

export const kimiCode: VendorCases = {
  registration: kimiCodeUpstreamRegistration,
  config: () => ({ region: oneOf(['china', 'overseas']), apiKey: chance(95) ? 'key' : ' k ' }),
  state,
  answer: ({ url }) => url.endsWith('/models') ? often(listed) : told(url),
};
