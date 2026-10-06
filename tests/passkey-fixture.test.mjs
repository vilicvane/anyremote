// Run with node --test tests/passkey-fixture.test.mjs. Uses generated test keys,
// never an installed authenticator or a user's stored credentials.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { webcrypto } from 'node:crypto';
import vm from 'node:vm';
import test from 'node:test';

const html = await readFile(new URL('../examples/passkey-fixture.html', import.meta.url), 'utf8');
const source = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map(m => m[1]).join('\n');
test('selftest launch is consumed before authentication and is inert on restore', { timeout: 5000 }, async () => {
  let requests = 0, restoredUrl = '', finished;
  const completion = new Promise(resolve => { finished = resolve; });
  const run = search => {
    const document = { title: '', querySelector: () => ({ set textContent(value) {
      if (value.startsWith('浏览器检查完成')) finished();
    } }) };
    const credential = { async isUserVerifyingPlatformAuthenticatorAvailable() { return true; } };
    const context = vm.createContext({
      document, window: { addEventListener() {}, PublicKeyCredential: credential },
      PublicKeyCredential: credential, URLSearchParams, crypto: webcrypto, Uint8Array, AbortController,
      location: { search, pathname: '/passkey', hash: '#test', hostname: 'localhost' },
      history: { replaceState(_state, _title, url) { restoredUrl = url; } },
      navigator: { credentials: {
        async get({ signal }) {
          assert.ok(!restoredUrl.includes('selftest'), 'consume before calling the authenticator');
          requests++;
          throw { name: signal?.aborted ? 'AbortError' : 'NotAllowedError', message: 'test rejection' };
        },
        async create() { requests++; throw { name: 'NotAllowedError', message: 'test rejection' }; },
      } },
    });
    vm.runInContext(source, context);
    return document;
  };
  run('?selftest=legacy');
  assert.equal(requests, 0, 'old saved test URLs do not authenticate automatically');
  const document = run('?selftest=nonce123&run=once&keep=1');
  assert.equal(restoredUrl, '/passkey?keep=1#test');
  await completion;
  assert.equal(requests, 3);
  assert.match(document.title, /^AnyRemote Passkey selftest nonce123 PASS/);
  run('?keep=1');
  assert.equal(requests, 3, 'restoring the consumed URL opens no authentication UI');
});
for (const alg of [-7, -257]) {
  test(`fixture verifies ${alg} and rejects tampered signatures and client data`, async () => {
    const rsa = alg === -257;
    const pair = await webcrypto.subtle.generateKey(rsa
      ? { name: 'RSASSA-PKCS1-v1_5', modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: 'SHA-256' }
      : { name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
    const spki = await webcrypto.subtle.exportKey('spki', pair.publicKey);
    const auth = new Uint8Array(37);
    auth.set(new Uint8Array(await webcrypto.subtle.digest('SHA-256', new TextEncoder().encode('localhost'))));
    auth[32] = 5;
    let corruptSignature = false, corruptChallenge = false;
    const clientData = (type, challenge) => new TextEncoder().encode(JSON.stringify({
      type, origin: 'http://localhost:8765', challenge: Buffer.from(challenge).toString('base64url'),
    }));
    const status = { textContent: '' };
    const window = { addEventListener() {} };
    const document = { querySelector: () => status, title: '' };
    const context = vm.createContext({
      window, document, crypto: webcrypto, TextEncoder, TextDecoder, Uint8Array, URLSearchParams,
      AbortController, btoa, location: { hostname: 'localhost', origin: 'http://localhost:8765', search: '' },
      navigator: { credentials: {
        async create({ publicKey: options }) {
          assert.deepEqual(Array.from(options.pubKeyCredParams, p => p.alg), [-7, -257]);
          assert.equal(options.authenticatorSelection.authenticatorAttachment, undefined);
          return { rawId: new Uint8Array([1, 2, 3]), response: {
            clientDataJSON: clientData('webauthn.create', options.challenge),
            getAuthenticatorData: () => auth, getPublicKey: () => spki, getPublicKeyAlgorithm: () => alg,
          }};
        },
        async get({ publicKey: options }) {
          const data = clientData('webauthn.get', corruptChallenge ? new Uint8Array(32) : options.challenge);
          const hash = new Uint8Array(await webcrypto.subtle.digest('SHA-256', data));
          const signed = new Uint8Array([...auth, ...hash]);
          let signature = new Uint8Array(await webcrypto.subtle.sign(rsa
            ? { name: 'RSASSA-PKCS1-v1_5' } : { name: 'ECDSA', hash: 'SHA-256' }, pair.privateKey, signed));
          if (corruptSignature) signature[0] ^= 1;
          if (!rsa) {
            const integer = bytes => {
              while (bytes.length > 1 && bytes[0] === 0) bytes = bytes.slice(1);
              if (bytes[0] & 128) bytes = new Uint8Array([0, ...bytes]);
              return [2, bytes.length, ...bytes];
            };
            const integers = [...integer(signature.slice(0, 32)), ...integer(signature.slice(32))];
            signature = new Uint8Array([48, integers.length, ...integers]);
          }
          return { response: { clientDataJSON: data, authenticatorData: auth, signature } };
        },
      }},
    });
    window.PublicKeyCredential = {};
    vm.runInContext(source, context);
    await vm.runInContext('register()', context);
    assert.equal(document.title, 'AnyRemote Passkey CREATED', status.textContent);
    await vm.runInContext('authenticate()', context);
    assert.equal(document.title, 'AnyRemote Passkey VERIFIED', status.textContent);
    corruptSignature = true;
    await vm.runInContext('authenticate()', context);
    assert.match(status.textContent, /签名校验失败/);
    corruptSignature = false;
    corruptChallenge = true;
    await vm.runInContext('authenticate()', context);
    assert.match(status.textContent, /挑战值不匹配/);
  });
}
