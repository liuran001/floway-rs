import type { Answer, Sent } from '../data-plane/harness.mts';
import { chance, oneOf, some } from '../translate/random.mts';
import { ts } from '../translate/setup.mts';
import { mutated } from './mutate.mts';
import type { VendorCases } from './vendor.mts';

const { vertexUpstreamRegistration } = await ts('../upstreams/vertex/runtime/src/index.ts');

/** Made for these vectors; it opens nothing. */
const KEY = '-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCX9SVjRl0zlmI8\npnbfk+1n74EMWg4RhP30/Sz7xGI27c1LdM98TRsxAWL7Ck8DuhV0daZIfw/4ToDp\nMZckNK4HdAqScOu2Fbfr+4nUd7yfCjZl+zzjOD7xdCJV98z89u+KNWIiNH6bOp/g\n6GmmDQAG8qE9WMXsSa7niB4A/1Bln4AlJR61rokEuxv7jGHLwMvfQ4GwfpwRsVAX\n9xBTUMpmUId5gHUIJswDIU8H1v0p7bYjm4XKg1YoondQIpiWPLtnPox3rVsH4WQP\nqJVHv4f3bt0mUh3ECSPc1j8U16uOe7/jF9FTTMsm5vaVQ5aUUnQPSvPEgJUraumo\nGknTUsD1AgMBAAECggEAI3jP5fk+d3Ti8LqBJFbRRAJmMv5wq0lKyR4ymoDw1laz\npioZ5y/OqaVjuCtjX4DYUkvGacTzcujMceMoH4UGnOnLL/0ZIPO37+fTeFwNFWka\nYrr/ryDpnI6aF0xVtzVjnHUyt75eUZkhSiymwOLm/zgzSHFJHovivtyI+H2hBF+X\nu6RU6AsnLELo7sa21VNVJoCJGuYej/ULbWTZ828Lo5apWHpxdGIWyu2ccEoPn8XF\nEUdV7qCJMULTGEHBpyJAjFyAPMof3o61LH5cy+ZFhIkurEPd+6UMKMQNWl7ebWBw\npyGPN6K3E8NEL5vVjgiONNEaRHoM885Nc8AD+JrcAQKBgQDKEKBHKZFdnHaFSG16\nqXX2gO+uUTr0L3BDK6LVyGfCEHWH/O2S8MH8sa90AjvVeCnyVR5NI1YkOEgNW8cA\nI+1N4SNI83IDFz28DNRe8ti+TTAZvoT19HA9+Y0xCj5Y6kiirLhA7LfuJpLBne1p\ny0WGgsMHJJ+GDZhx5AKQORVOAQKBgQDAhJ3dyoNGV3DateeHgj2J+kpcaeDG9x6D\nnbfL7aW4XOl7ae+dKPJZPr8ZsxNc4HQSzjCHAlEmfxdQdZxyxcM9DYojrQW+MCJG\nrSKfEDNHWtULfJNYS+lBn/qhaoVc6WmOfWEKBq6Wdfxn/TwidoBgupoYfZHeP4tp\nkQwTHgMa9QKBgDaqXNIjusH6jE3ulD+1DMbNhwo/y5U4KETjzz/K4dcsoL9Te+pe\n2/xDDdZyrEFKKv72bCYuQyW1XDjQ9XtiPNbu657WzadsaDUxu1qclGqXc0XjtxDb\nOmpp0vrLbKada10nIQnfgLsbEGT1Fr+iUILdaWnLTKT1lKJrLw5ZgxwBAoGABfmX\ntLR+UoaQOBmBMBF4u3mLKUcX9NTim48fjzK2+/vWO0BUcXo920s5PyDxruZAc/z2\nQJpvzlQPcy3TRzSgFJsA+I58KSTxS2RAONOV49cL2alqIUlp2eGPM8dMkE+mOQfn\nJRqD/KN4y/luDlvDLD1eXvg2uMEcIJCh4U4DJqkCgYBlWV3cf78cZcbkfoVKIvjy\nGhNC8V+SBQeEr6hximRvZvPFo9Psp3+Ra9Cwktxq/QMfsLa0QzxsG7m9YvC+RyUN\nfNtwuX5UkpOhQpeAg8mWQNJwUjofBI4cvW2Ah/zmCkb64i4n1jBNP+7gCDhc8hV2\n/Sp4uCA2gC7r1N7XZWj+Rg==\n-----END PRIVATE KEY-----\n';
const TOKEN_URIS = ['https://oauth2.googleapis.com/token', 'https://accounts.google.com/o/oauth2/token'];

/** `application_default_credentials.json` of either kind. */
export const credentials = (id: string) => chance(50)
  ? { type: 'authorized_user', client_id: `client ${id}`, client_secret: 's&cret', refresh_token: `1//${id}`, ...some({ quota_project_id: [50, () => 'quota-project'], token_uri: [30, () => oneOf(TOKEN_URIS)], universe_domain: [30, () => 'googleapis.com'] }) }
  : { type: 'service_account', client_email: `${id}@project.example`, private_key: KEY, ...some({ private_key_id: [60, () => 'key-1'], project_id: [70, () => 'their-project'], token_uri: [60, () => oneOf(TOKEN_URIS)] }) };

let minted = 0;
const answer = (status: number, type: string, body: string): Answer => ({
  status, headers: [...type === '' ? [] : [['content-type', type]] as [string, string][], ['x-token', 'yes']], chunks: [Buffer.from(body).toString('base64')],
});
const REFUSED: (() => Answer)[] = [
  () => answer(400, 'application/json; charset=utf-8', '{"error":"invalid_grant","error_description":"Token has been expired or revoked.","n":1.0}'),
  () => answer(429, 'application/json', '{"error":"rate_limited"}'), () => answer(503, 'text/html', '<html>later</html>'), () => answer(500, '', ''), () => ({ fails: 'fetch failed' }),
  () => answer(200, 'application/json', oneOf(['nope', '', 'null', '[]', '{}', '{"access_token":"","expires_in":5}', '{"access_token":"x","expires_in":"5"}', '{"access_token":"x","expires_in":0}', '{"access_token":5,"expires_in":5}'])),
];
/** What Google answers to credentials. */
export const tokenAnswer = ({ url }: Sent): Answer | undefined => {
  if (!TOKEN_URIS.includes(url)) return undefined;
  if (chance(12)) return oneOf(REFUSED)();
  return answer(200, 'application/json', JSON.stringify({ access_token: `minted-${++minted}`, expires_in: oneOf([3599, 3600, 200, 301.5]), token_type: 'Bearer' }));
};

const ODD: Record<string, () => unknown> = {
  universe_domain: () => oneOf<unknown>(['example.com', '', 5]), quota_project_id: () => oneOf<unknown>([null, '', 5]), type: () => oneOf<unknown>(['external_account', 5, null, []]), private_key: () => oneOf<unknown>(['', 'x', KEY.replaceAll('PRIVATE', 'RSA PRIVATE'), ` ${KEY} `, '-----BEGIN PRIVATE KEY----- \n-----END PRIVATE KEY-----']),
  token_uri: () => oneOf<unknown>(['', 'nonsense', 'https://oauth2.googleapis.com:443/token', 'https://oauth2.googleapis.com/token?', 'https://oauth2.googleapis.com/token?x=1', 'https://oauth2.googleapis.com/token#', 'https://evil.example/token', 'http://oauth2.googleapis.com/token', 'data:x', 7]),
  client_id: () => oneOf<unknown>([' ', 5]), client_email: () => oneOf<unknown>(['', null]), project_id: () => oneOf<unknown>(['', 'x', 5]),
};
const document = () => {
  const made: Record<string, unknown> = credentials('u1');
  for (const field of Object.keys(ODD)) if (chance(6)) made[field] = ODD[field]!();
  return chance(95) ? made : mutated(made);
};
export const vertex: VendorCases = {
  registration: vertexUpstreamRegistration,
  config: () => ({
    location: chance(85) ? oneOf(['global', 'us', ' europe-west1 ']) : oneOf<unknown>(['', 'u', 'US', 'us-', '1us', 'us.east', 5]), credentials: chance(95) ? `${oneOf(['', ' \n'])}${JSON.stringify(document())}` : oneOf<unknown>(['', '{', '[]', '"x"', 5, {}]),
    ...some({ projectId: [70, () => chance(80) ? oneOf(['project-1', ' example.com:project-1 ']) : oneOf<unknown>(['', 'short', 'Project-1', 'project-', ':project-1', 'a:b:project-1', '1project', 'a'.repeat(31), 'a'.repeat(30), 5])] }),
  }),
};
