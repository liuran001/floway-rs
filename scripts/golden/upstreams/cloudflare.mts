import { ts } from '../translate/setup.mts';
import { chance, oneOf } from '../translate/random.mts';
import type { VendorCases } from './vendor.mts';

const { cloudflareUpstreamRegistration } = await ts('../upstreams/cloudflare/runtime/src/index.ts');
export const cloudflare: VendorCases = {
  registration: cloudflareUpstreamRegistration,
  config: () => ({ accountId: chance(60) ? oneOf(['abc', ' a_B-9 ']) : oneOf(['', ' ', 'a b', 'a/b', '..', '\u00e9']), apiKey: chance(80) ? 'key' : oneOf([' key ', '', ' ']) }),
};
