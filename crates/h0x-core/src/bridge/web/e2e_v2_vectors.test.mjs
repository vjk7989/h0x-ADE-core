// An independent check of e2e_v2_vectors.json (version 2: version 1 plus
// MLKEM768-X25519) with WebCrypto and the bundled pq.js only: from the file's
// private inputs it recomputes every other value and compares. The helpers are
// its own: importing e2e_vectors.test.mjs would run that file's tests again.
// Run from assets.rs.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const read = (name) => readFileSync(new URL(`./${name}`, import.meta.url), 'utf8');
const V = JSON.parse(read('e2e_v2_vectors.json'));

const ctx = vm.createContext({});
vm.runInContext(read('pq.js'), ctx, { filename: 'pq.js' });
const kem = ctx.h0xPq.ml_kem768_x25519;

const subtle = globalThis.crypto.subtle;
const P256 = { name: 'ECDH', namedCurve: 'P-256' };
const V1 = 'h0x-bridge v1';
const V2 = 'h0x-bridge v2';
const C2S = 1;
const S2C = 2;

const unhex = (h) => Uint8Array.from(h.match(/../g) ?? [], (b) => parseInt(b, 16));
const hex = (bytes) => Buffer.from(bytes).toString('hex');
const b64 = (bytes) => Buffer.from(bytes).toString('base64url');
const unb64 = (text) => Uint8Array.from(Buffer.from(text, 'base64url'));
const utf8 = (text) => new TextEncoder().encode(text);
const concat = (...parts) => Uint8Array.from(parts.flatMap((p) => [...p]));
const sha256 = async (bytes) => new Uint8Array(await subtle.digest('SHA-256', bytes));

/** A P-256 key pair from the scalar alone: PKCS#8 without its public key. */
async function pair(name) {
  const der = concat(unhex('3041020100301306072a8648ce3d020106082a8648ce3d030107042730250201010420'), unhex(V[name]));
  const priv = await subtle.importKey('pkcs8', der, P256, true, ['deriveBits']);
  const { x, y } = await subtle.exportKey('jwk', priv);
  const raw = concat([4], unb64(x), unb64(y));
  return { priv, raw, pub: await subtle.importKey('raw', raw, P256, false, []) };
}

const ecdh = async (own, other) => new Uint8Array(await subtle.deriveBits({ name: 'ECDH', public: other.pub }, own.priv, 256));

const [s, d, ec, es] = await Promise.all(['s_priv', 'd_priv', 'ec_priv', 'es_priv'].map(pair));

async function keySchedule(label, ikm) {
  const info = concat(utf8(label), await sha256(utf8(V.client_hello + V.server_hello)));
  const base = await subtle.importKey('raw', ikm, 'HKDF', false, ['deriveBits']);
  const salt = unhex(V.c_nonce + V.s_nonce);
  const okm = hex(await subtle.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt, info }, base, 512));
  return { c2s: okm.slice(0, 64), s2c: okm.slice(64) };
}

/** One frame with an explicit counter; `op` is 'encrypt' or 'decrypt'. */
async function frame(op, label, dir, ctr, key, data) {
  const iv = Uint8Array.of(0, 0, 0, dir, 0, 0, 0, 0, 0, 0, 0, ctr);
  const additionalData = concat(utf8(label), [0, 0, 0, dir]);
  const aes = await subtle.importKey('raw', unhex(key), 'AES-GCM', false, [op]);
  return new Uint8Array(await subtle[op]({ name: 'AES-GCM', iv, additionalData, tagLength: 128 }, aes, data));
}

test('the fingerprint follows from the server scalar', async () => {
  assert.equal(b64(await sha256(s.raw)), V.fp);
});

test('both sides of the kem give the shared secret', () => {
  const { publicKey } = kem.keygen(unhex(V.kem_seed));
  const sent = kem.encapsulate(publicKey, unhex(V.kem_rand));
  assert.equal(hex(sent.sharedSecret), V.kem_shared, 'server');
  const c = unb64(JSON.parse(V.server_hello).c);
  assert.equal(hex(kem.decapsulate(c, unhex(V.kem_seed))), V.kem_shared, 'client');
});

test('hellos are the exact bytes in the file', () => {
  const { publicKey } = kem.keygen(unhex(V.kem_seed));
  const { cipherText } = kem.encapsulate(publicKey, unhex(V.kem_rand));
  assert.equal(publicKey.length, 1216);
  assert.equal(cipherText.length, 1120);
  const n = (name) => b64(unhex(V[name]));
  assert.equal(`{"v":1,"d":"${b64(d.raw)}","e":"${b64(ec.raw)}","n":"${n('c_nonce')}","k":"${b64(publicKey)}"}`, V.client_hello);
  assert.equal(`{"v":1,"s":"${b64(s.raw)}","e":"${b64(es.raw)}","n":"${n('s_nonce')}","c":"${b64(cipherText)}"}`, V.server_hello);
});

test('the three ecdh outputs then the kem secret are the ikm, from both sides', async () => {
  const shared = unhex(V.kem_shared);
  const client = concat(await ecdh(ec, es), await ecdh(ec, s), await ecdh(d, es), shared);
  const server = concat(await ecdh(es, ec), await ecdh(s, ec), await ecdh(es, d), shared);
  assert.equal(client.length, 128);
  assert.equal(hex(client), V.ikm);
  assert.equal(hex(server), V.ikm);
});

test('hkdf with the version 2 label gives the two direction keys', async () => {
  assert.deepEqual(await keySchedule(V2, unhex(V.ikm)), { c2s: V.k_c2s, s2c: V.k_s2c });
  const v1 = await keySchedule(V1, unhex(V.ikm));
  assert.notEqual(v1.c2s, V.k_c2s, 'version 1 label');
  assert.notEqual(v1.s2c, V.k_s2c, 'version 1 label');
});

test('every frame seals to its wire bytes and opens back, never with the version 1 label', async () => {
  for (const [name, dir] of [['c2s', C2S], ['s2c', S2C]]) {
    const key = V[`k_${name}`];
    assert.equal(V.frames[name].length, 2);
    for (const [ctr, { plain, wire }] of V.frames[name].entries()) {
      const what = `${name} ${ctr}`;
      assert.equal(hex(await frame('encrypt', V2, dir, ctr, key, utf8(plain))), wire, what);
      assert.equal(hex(await frame('decrypt', V2, dir, ctr, key, unhex(wire))), hex(utf8(plain)), what);
      await assert.rejects(frame('decrypt', V1, dir, ctr, key, unhex(wire)), { name: 'OperationError' }, what);
    }
  }
});
