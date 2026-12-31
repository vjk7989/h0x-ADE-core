// The bundled MLKEM768-X25519 (pq.js) against the official X-Wing vectors, the
// same file e2e.rs checks. pq.js runs in its own vm context, as in the page.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { webcrypto } from 'node:crypto';
import vm from 'node:vm';

const read = (name) => readFileSync(new URL(`./${name}`, import.meta.url), 'utf8');
const { vectors } = JSON.parse(read('xwing_vectors.json'));

// As a plain-http page has it: random bytes, no crypto.subtle.
const ctx = vm.createContext({ crypto: { getRandomValues: (a) => webcrypto.getRandomValues(a) } });
vm.runInContext(read('pq.js'), ctx, { filename: 'pq.js' });
const kem = ctx.h0xPq.ml_kem768_x25519;

// Plain Uint8Arrays; results are compared as hex, their prototypes are the page's.
const unhex = (h) => Uint8Array.from(h.match(/../g) ?? [], (b) => parseInt(b, 16));
const hex = (bytes) => Buffer.from(bytes).toString('hex');

test('the official vectors are reproduced', () => {
  assert.equal(vectors.length, 3);
  for (const [i, v] of vectors.entries()) {
    assert.equal(hex(kem.keygen(unhex(v.sk)).publicKey), v.pk, `pk ${i}`);
    const sent = kem.encapsulate(unhex(v.pk), unhex(v.eseed));
    assert.equal(hex(sent.cipherText), v.ct, `ct ${i}`);
    assert.equal(hex(sent.sharedSecret), v.ss, `ss ${i}`);
    assert.equal(hex(kem.decapsulate(unhex(v.ct), unhex(v.sk))), v.ss, `decapsulated ${i}`);
  }
});

test('random keys round trip and differ', () => {
  const a = kem.keygen();
  const b = kem.keygen();
  assert.equal(a.publicKey.length, 1216);
  assert.equal(a.secretKey.length, 32);
  assert.notEqual(hex(a.publicKey), hex(b.publicKey));
  const first = kem.encapsulate(a.publicKey);
  const second = kem.encapsulate(a.publicKey);
  assert.equal(first.cipherText.length, 1120);
  assert.equal(first.sharedSecret.length, 32);
  assert.notEqual(hex(first.sharedSecret), hex(second.sharedSecret));
  for (const sent of [first, second]) {
    assert.equal(hex(kem.decapsulate(sent.cipherText, a.secretKey)), hex(sent.sharedSecret));
  }
  assert.notEqual(hex(kem.decapsulate(first.cipherText, b.secretKey)), hex(first.sharedSecret), 'other key');
});

test('missing values and wrong lengths throw', () => {
  const v = vectors[0];
  const [sk, pk, eseed, ct] = [v.sk, v.pk, v.eseed, v.ct].map(unhex);
  const calls = [
    ['seed', sk, (x) => kem.keygen(x)],
    ['public key', pk, (x) => kem.encapsulate(x, eseed)],
    ['encapsulation seed', eseed, (x) => kem.encapsulate(pk, x)],
    ['ciphertext', ct, (x) => kem.decapsulate(x, sk)],
    ['secret key', sk, (x) => kem.decapsulate(ct, x)],
  ];
  for (const [name, good, call] of calls) {
    call(good);
    const long = new Uint8Array(good.length + 1);
    long.set(good);
    for (const bad of [new Uint8Array(0), good.slice(0, -1), long, null]) {
      assert.throws(() => call(bad), `${name}: ${bad?.length}`);
    }
  }
  assert.throws(() => kem.encapsulate(undefined, eseed));
  assert.throws(() => kem.decapsulate(undefined, sk));
  assert.throws(() => kem.decapsulate(ct, undefined));
});

test('a ciphertext with a zero X25519 part throws', () => {
  const v = vectors[0];
  const ct = unhex(v.ct);
  ct.fill(0, 1088);
  assert.throws(() => kem.decapsulate(ct, unhex(v.sk)), /invalid private or public key/);
  assert.throws(() => kem.decapsulate(new Uint8Array(1120), unhex(v.sk)), /invalid private or public key/);
});

test('a changed ciphertext byte gives another secret', () => {
  const v = vectors[0];
  // Both ends and both sides of the borders: ML-KEM u | ML-KEM v | X25519.
  for (const i of [0, 500, 959, 960, 1000, 1087, 1088, 1100, 1119]) {
    const ct = unhex(v.ct);
    ct[i] ^= 1;
    const secret = kem.decapsulate(ct, unhex(v.sk));
    assert.equal(secret.length, 32, `byte ${i}`);
    assert.notEqual(hex(secret), v.ss, `byte ${i}`);
  }
});
