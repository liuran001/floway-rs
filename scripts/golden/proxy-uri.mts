// Generates crates/libs/proxy/tests/proxy-uri.generated.json from
// libs/proxy/shared/src/url.ts: the ProxyConfig `parseProxyUri` returns for
// each URI, or the error it throws.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node scripts/golden/proxy-uri.mts

import { execFileSync } from 'node:child_process';
import { writeFileSync } from 'node:fs';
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
// url.ts imports @scure/base, which resolves from the proxy-shared package.
const { parseProxyUri } = await import(pathToFileURL(join(tsDir, 'libs/proxy/shared/src/url.ts')).href);
const { base64DecodeBytes, base64UrlDecodeBytes } = await import(pathToFileURL(join(tsDir, 'libs/proxy/shared/src/encoding.ts')).href);

const b64url = (text: string | Uint8Array) => Buffer.from(text).toString('base64url');
const b64 = (text: string) => Buffer.from(text).toString('base64');

const uris = [
  // http / https
  'http://host:8080',
  'http://user:pa%40ss@host:8080#My%20Proxy',
  'http://host',
  'http://host:80',
  'http://host:0080',
  'https://host',
  'https://host:443',
  'https://host:8443/ignored/path?x=1',
  'HTTP://Host.Example.COM:3128',
  'http://[::1]:8080',
  'http://[::1]',
  'http://[::FFFF:127.0.0.1]:8080',
  'http://127.1:8080',
  'http://host:0',
  'http://host:65535',
  'http://host:65536',
  'http://user@host:1',
  'http://:pass@host:1',
  'http://host:1#',
  'http://host:1#%E4%BD%A0%E5%A5%BD',
  'http://host:1#名字 with space',
  'http://host:1#%ZZ',
  'http://us%ZZer@host:1',
  'http://us%C3er@host:1',
  'http://us%C3%A9r:p%3Aw@host:1',
  'http://bücher.de:8080',
  '  http://host:8080  ',
  'http://ho st:8080',
  'http://host:80a',
  // socks5
  'socks5://host:1080',
  'socks5://u:p@HOST.Example:1080',
  'socks5://host',
  'socks5://[2001:db8::1]:1080',
  'socks5://host:1080/path?x=1#n',
  'SOCKS5://h:1',
  'socks5://bücher.de:1080',
  'socks5://h%41st:1080',
  'socks5://:1080',
  // shadowsocks AEAD (SIP002)
  `ss://${b64url('aes-256-gcm:pass')}@host:8388#name`,
  `ss://${b64url('aes-128-gcm:p:with:colons')}@host:8388`,
  `ss://${b64url('chacha20-ietf-poly1305:密码')}@host:8388`,
  `ss://${b64('aes-256-gcm:pass')}@host:8388`,
  `ss://${b64('aes-256-gcm:pa')}@host:8388`,
  `ss://${b64url('rc4-md5:x')}@host:8388`,
  `ss://${b64url('nocolon')}@host:8388`,
  'ss://!!!@host:8388',
  `ss://${b64url(new Uint8Array([0xff, 0xfe, 0x3a, 0x41]))}@host:8388`,
  'ss://YWVzLTI1Ni1nY206cGFzcw@host',
  'ss://a@host:8388',
  'ss://YWVz LTI1@host:8388',
  // shadowsocks 2022
  'ss://2022-blake3-aes-128-gcm:AAAAAAAAAAAAAAAAAAAAAA%3D%3D@host:8388#ss22',
  'ss://2022-blake3-aes-256-gcm:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=@host:8388',
  'ss://2022-blake3-chacha20-poly1305:key@host:8388',
  'ss://2022-blake3-unknown:key@host:8388',
  // trojan
  'trojan://pass@host:443?sni=a.com&allowInsecure=1#t',
  'trojan://pass@host:443?allowInsecure=0',
  'trojan://pass@host:443?allowInsecure=true',
  'trojan://pass@host:443?sni=',
  'trojan://p%40ss@host:443?sni=a.com&sni=b.com',
  'trojan://@host:443',
  'trojan://pass@host:443?sni=a+b%20c',
  // vless
  'vless://uuid@host:443',
  'vless://uuid@host:443?type=ws&security=tls&path=%2Fws&host=cdn.com',
  'vless://uuid@host:443?type=ws&security=tls',
  'vless://uuid@host:443?type=ws&security=tls&path=/a+b&host=',
  'vless://uuid@host:443?security=reality&pbk=KEY&sni=www.x.com&sid=ab#r',
  'vless://uuid@host:443?type=tcp&security=reality&pbk=KEY&sni=www.x.com&sid=',
  'vless://uuid@host:443?security=reality&sni=www.x.com',
  'vless://uuid@host:443?security=reality&pbk=KEY',
  'vless://uuid@host:443?security=reality&pbk=&sni=x',
  'vless://uuid@host:443?type=grpc&security=tls',
  'vless://uuid@host:443?type=tcp&security=none',
  'vless://uuid@host:443?sni=x.com&security=tls',
  'vless://uuid@host:443?type=ws&security=reality&pbk=K&sni=x',
  // other
  'ftp://host:21',
  'vmess://abc',
  'not a url',
  '',
  'http://',
  'socks5:host:1080',
  'trojan:pass@host:443',
];

const cases = uris.map(uri => {
  try {
    return { uri, config: parseProxyUri(uri) };
  } catch (error) {
    const e = error as Error;
    return { uri, error: { name: e.name, message: e.message } };
  }
});

// base64DecodeBytes / base64UrlDecodeBytes edge inputs (SS userinfo, SS-2022 PSKs).
const base64Inputs = [
  '', 'YQ', 'YQ=', 'YQ==', 'YQ===', 'YWI', 'YWI=', 'YWJj', 'YR', 'YR==', 'YWJ', 'Y', 'YWJjZ',
  ' Y W\tJ\nj ', 'YQ==YQ==', 'YQ=a', '=', '==', '====', 'Y===', 'YWJj=', 'YWJj==',
  'ab+/', 'ab-_', '-_-_', '++//', 'é', 'YW\u000bJj', '\f\r',
];
const decodeCase = (decode: (s: string) => Uint8Array, input: string) => {
  try {
    return { input, hex: Buffer.from(decode(input)).toString('hex') };
  } catch (error) {
    return { input, error: (error as Error).message };
  }
};
const base64 = base64Inputs.map(input => decodeCase(base64DecodeBytes, input));
const base64url = base64Inputs.map(input => decodeCase(base64UrlDecodeBytes, input));

const out = join(repoRoot, 'crates/libs/proxy/tests/proxy-uri.generated.json');
writeFileSync(out, `${JSON.stringify({ uris: cases, base64, base64url }, null, 2)}\n`);
console.log(`wrote ${cases.length} URI and ${base64.length * 2} base64 vectors to ${out}`);
