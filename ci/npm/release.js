'use strict';
// Downloads a public release file and accepts it only with the release key's
// minisign signature.
const crypto = require('node:crypto');

const RELEASES = 'https://github.com/hyper-0x/h0x-ADE-Releases/releases';
// The key h0x-core checks every release file with (key id 29957E064EAB76C4).
const PUBLIC_KEY = 'RWTEdqtOBn6VKQ/x9x3qWk/gIWUb/I1OlZXsTlHyrkp9Yq30qBki+tdt';
const HOSTS = ['github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com'];

async function get(url) {
  const res = await fetch(url);
  const end = new URL(res.url);
  if (end.protocol !== 'https:' || !HOSTS.includes(end.hostname)) {
    throw new Error(`refusing the download from ${res.url}: not an https link on GitHub`);
  }
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  return Buffer.from(await res.arrayBuffer());
}

// Throws unless `text` (a .minisig) is the release key's signature of `data`,
// made for the file `name`. Prehashed signatures only, like h0x-core.
function verify(data, text, name) {
  const [, line, comment, global] = text.split(/\r?\n/);
  const key = Buffer.from(PUBLIC_KEY, 'base64');
  const sig = Buffer.from(line || '', 'base64');
  const trusted = (comment || '').replace(/^trusted comment: /, '');
  const publicKey = crypto.createPublicKey({
    key: Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), key.subarray(10)]),
    format: 'der',
    type: 'spki',
  });
  const good =
    sig.length === 74 &&
    sig.subarray(0, 2).toString() === 'ED' &&
    sig.subarray(2, 10).equals(key.subarray(2, 10)) &&
    crypto.verify(null, crypto.createHash('blake2b512').update(data).digest(), publicKey, sig.subarray(10)) &&
    crypto.verify(null, Buffer.concat([sig.subarray(10), Buffer.from(trusted)]), publicKey, Buffer.from(global || '', 'base64')) &&
    trusted.split('\t').includes(`file:${name}`);
  if (!good) throw new Error(`${name} is not signed by the Hyper-0x release key`);
}

// `path` is "latest/download" or "download/v<version>".
async function signedFile(path, name) {
  const url = `${RELEASES}/${path}/${name}`;
  const data = await get(url);
  verify(data, (await get(`${url}.minisig`)).toString(), name);
  return data;
}

module.exports = { signedFile, verify };
