'use strict';
const fs = require('node:fs/promises');
const path = require('node:path');

async function copyReleaseInput(source, destination) {
  await fs.cp(source, destination, {
    recursive: true,
    filter: input => !path.relative(source, input).split(path.sep).includes('target')
  });
}

module.exports = { copyReleaseInput };
