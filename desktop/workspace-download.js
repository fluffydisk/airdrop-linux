'use strict';
const { spawn } = require('node:child_process');
const { createInterface } = require('node:readline');

async function prepareDownload(binary, root, paths) {
  const request = JSON.stringify({ root, paths }) + '\n';
  const child = spawn(binary, ['download-stdio'], { stdio: ['pipe', 'pipe', 'pipe'] });
  let name, diagnostic = '', processError, failure, exited = false, started = false;
  let resolveReady, rejectReady;
  const ready = new Promise((resolve, reject) => { resolveReady = resolve; rejectReady = reject; });

  child.stdin.on('error', () => {});
  child.stdout.on('error', () => {});
  child.on('error', error => { processError = error; });
  createInterface({ input: child.stderr, crlfDelay: Infinity }).on('line', line => {
    if (!name && !diagnostic) {
      try {
        const metadata = JSON.parse(line);
        if (typeof metadata.name === 'string' && metadata.name.length) {
          name = metadata.name;
          resolveReady(name);
          return;
        }
      } catch {}
    }
    diagnostic = (diagnostic + line + '\n').slice(-8192);
  });
  const completed = new Promise(resolve => child.once('close', code => {
    exited = true;
    failure = processError || (code !== 0 ? Error(diagnostic.trim() || 'The Rust download could not complete.') : null);
    if (!name) rejectReady(failure || Error('The Rust download stopped before preparing the selection.'));
    resolve();
  }));

  child.stdin.write(request);
  try { await ready; }
  catch (error) { child.stdout.destroy(); throw error; }
  return {
    name, stream: child.stdout,
    start() {
      if (exited) throw failure || Error('The Rust download stopped before saving.');
      started = true;
      child.stdin.end('save\n');
    },
    async finished() { await completed; if (failure) throw failure; },
    async close() {
      if (!started) child.stdin.end();
      else if (!exited) child.kill();
      child.stdout.destroy();
      await completed;
    }
  };
}

module.exports = { prepareDownload };
