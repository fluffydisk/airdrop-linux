'use strict';
// Validate the production dependency graph from the packaged application, not
// the development checkout. Broad packaging exclusions can truncate packages.
const path = require('node:path');
const { createRequire } = require('node:module');
async function verify(directory) {
  const load = createRequire(path.resolve(directory, 'package.json'));
  const metadata = load('./package.json');
  for (const name of Object.keys(metadata.dependencies || {})) load(name);
  if (metadata.dependencies?.selfsigned) {
    const identity = await load('selfsigned').generate([{ name: 'commonName', value: 'packaging validation' }], { algorithm: 'sha256', keySize: 2048 });
    new (require('node:crypto').X509Certificate)(identity.cert);
  }
  return Object.keys(metadata.dependencies || {}).length;
}
function verifyCore(directory) {
  const load = createRequire(path.resolve(directory, 'package.json'));
  load('./core/lib/device-share');
  load('./core/lib/rust-share-gateway');
  load('./core/lib/rust-relay-client');
  const { bundledRustBinary } = load('./core/lib/rust-runtime');
  const binaries = ['airdrop-http', 'airdrop-share-gateway', 'airdrop-relay-client']
    .filter(name => bundledRustBinary(path.resolve(directory, 'core'), name));
  if (binaries.length !== 0 && binaries.length !== 3) throw Error('Incomplete set of bundled Rust services');
}
if (require.main === module) {
  const directory = process.argv[2] || path.resolve(__dirname, `../desktop/out/Airdrop-linux-${process.arch}/resources/app`);
  verify(directory).then(count => {
    verifyCore(directory);
    console.log(`Verified ${count} packaged production dependencies, native identity generation and sharing modules`);
  }).catch(error => { console.error(error.message); process.exitCode = 1; });
}
module.exports = { verify };
