'use strict';
const fs = require('node:fs');
const path = require('node:path');
const desktopRustBinaries = ['airdrop-http', 'airdrop-share-gateway', 'airdrop-relay-client', 'airdrop-workspace', 'airdrop'];

function bundledRustBinary(coreDirectory, name) {
  const filename = path.join(coreDirectory, 'bin', name);
  try {
    if (!fs.statSync(filename).isFile()) throw Error(`Invalid bundled Rust service: ${filename}`);
    fs.accessSync(filename, fs.constants.X_OK);
    return filename;
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
}

module.exports = { bundledRustBinary, desktopRustBinaries };
