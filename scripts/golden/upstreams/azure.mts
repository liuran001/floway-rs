import { ts } from '../translate/setup.mts';
import { chance, oneOf } from '../translate/random.mts';
import type { VendorCases } from './vendor.mts';

const HOSTS = [
  'https://a.openai.azure.com', ' https://a.openai.azure.com/openai/v1/ ', 'https://a.services.ai.azure.com/api/projects/p', 'https://A.Services.AI.azure.com/anthropic/v1/messages', 'http://a.openai.azure.com', 'https://a.example.com', 'https://a.openai.azure.com:444/x?y=1#z',
  'https://u:p@a.openai.azure.com', 'https://a.cognitiveservices.azure.com/', 'https://a.openai.azure.us', 'https://a.openai.azure.cn/openai', 'a.openai.azure.com', '//a', 'https://a.services.ai.azure.com/models',
];
const { azureUpstreamRegistration } = await ts('../upstreams/azure/runtime/src/index.ts');
export const azure: VendorCases = {
  registration: azureUpstreamRegistration,
  config: () => ({ endpoint: chance(50) ? oneOf(HOSTS.slice(0, 4)) : oneOf(HOSTS), apiKey: chance(80) ? 'key' : oneOf([' key ', '', ' ']) }),
};
