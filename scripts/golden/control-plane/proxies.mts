// Proxies, their backoffs and the address that they go out with.

import { type Answer, type Ask, chance, oneOf, pick, type Sent, SESSIONS, type Suite } from './harness.mts';
import { spoiled, weighted } from './people.mts';

const URLS = [
  'http://proxy.example:8080', 'http://us%C3%A9r:p%40ss@proxy.example:8080', 'http://[::1]:8080', 'socks5://a:b@proxy.example:1080', 'socks5://proxy.example:1080', 'https://proxy.example:8443#Name',
  'trojan://secret@t.example:443?sni=x.example', 'ss://YWVzLTI1Ni1nY206cGFzcw@s.example:8388', 'vless://6ba7b810-9dad-11d1-80b4-00c04fd430c8@v.example:443?security=tls', 'http://proxy.example', 'socks5://proxy.example', 'ftp://x:1', 'nothing', 'http://', '', 'http://a b:1', 'http://%zz@p.example:1',
];
const proxyBody = () => ({ name: oneOf(['New', ' Größe ', 'x'.repeat(200), '', ' ']), url: oneOf(URLS), ...(chance(50) ? { dial_timeout_seconds: oneOf([null, 1, 5, 60, 0, 1.5, 100_000]) } : {}) });
const ADDRESSES = ['1.2.3.4', ' 1.2.3.4\n', '2001:db8::1', '::ffff:1.2.3.4', '1:2:3:4:5:6:7:8', '1::2::3', ':::', '999.1.1.1', '01.2.3.4', '<html>é</html>'.repeat(40), '', 'aaaa::bbbb::cccc', '1:2:3:4:5:6:7'];

const answered = (sent: Sent): Answer => sent.method === 'CONNECT'
  ? sent.url.endsWith(':8080') && chance(92) ? {} : { fails: 'refused' }
  : chance(5) ? { status: 204, body: '' } : { status: chance(85) ? 200 : oneOf([403, 502]), headers: [['content-type', 'text/plain']], body: oneOf(ADDRESSES) };

export const proxies: Suite = {
  answer: answered,
  prepare: async (_, db) => {
    const values = [['p-1', 'up-1', 1, 1_767_326_400, 'refused', 1_767_326_000], ['p-1', 'up-2', 3, 1_767_329_999, null, null], ['p-2', 'up-3', 12, 5, 'é', 4]];
    for (const row of values) await db.exec(`INSERT INTO proxy_upstream_backoffs VALUES (${row.map(value => value === null ? 'NULL' : typeof value === 'string' ? `'${value}'` : value).join(', ')})`);
  },
  request: async world => {
    const id = () => world.one('SELECT id FROM proxies', ['x']);
    return await weighted<() => Promise<Ask> | Ask>([
      [8, () => ({ path: '/api/proxies' })],
      [5, () => ({ path: '/api/proxies/backoffs' })],
      [5, async () => ({ path: `/api/proxies/${await id()}/backoffs` })],
      [14, () => ({ method: 'POST', path: '/api/proxies', body: spoiled(proxyBody()) })],
      [18, async () => ({ method: 'PATCH', path: `/api/proxies/${await id()}`, body: spoiled(Object.fromEntries(Object.entries(proxyBody()).filter(() => chance(50)))) })],
      [7, async () => ({ method: 'DELETE', path: `/api/proxies/${await id()}` })],
      [6, async () => ({ method: 'POST', path: `/api/proxies/${await id()}/backoffs/reset`, body: spoiled(chance(50) ? {} : { upstream_id: oneOf(['up-1', 'up-2', 'x']) }) })],
      [35, () => ({ method: 'POST', path: '/api/proxies/test', body: spoiled({ url: chance(75) ? URLS[pick(3)] : oneOf(URLS), ...(chance(30) ? { dial_timeout_seconds: oneOf([null, 5]) } : {}), ...(chance(70) ? { anchor: oneOf(['ipify', 'aws', 'ident.me-v6', 'ident.me-v6', 'x']) } : {}) }) })],
      [12, () => ({ path: `/api/proxy-options${chance(90) ? `?upstream_id=${oneOf(['up-1', 'up-2', 'up-3', 'x', ''])}` : ''}`, as: oneOf([SESSIONS.admin!, SESSIONS.user!, SESSIONS.user!, SESSIONS.nobody!, SESSIONS.careful!]) })],
    ])();
  },
};
