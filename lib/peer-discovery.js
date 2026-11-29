'use strict';
const { spawn } = require('node:child_process');
const { createInterface } = require('node:readline');

function startPeerDiscovery(binary, config, onEvent, onError) {
  const child = spawn(binary, ['peer-discovery-stdio']);
  const lines = createInterface({ input: child.stdout });
  let timer, stopped = false, failure, stderr = '';
  child.stdin.on('error', () => {});
  child.on('error', error => { failure = error; });
  child.stderr.setEncoding('utf8').on('data', data => { stderr = (stderr + data).slice(-8192); });
  const closed = new Promise(resolve => child.once('close', resolve));
  const ready = new Promise((resolve, reject) => {
    timer = setTimeout(() => {
      child.kill();
      reject(Error('Nearby discovery did not start'));
    }, 10000);
    timer.unref();
    lines.on('line', line => {
      if (stopped) return;
      try {
        const event = JSON.parse(line);
        if (event.event === 'ready') {
          clearTimeout(timer);
          resolve();
        } else onEvent(event);
      } catch (error) { onError(error); }
    });
    closed.then(() => {
      clearTimeout(timer);
      const error = failure || Error(stderr.trim() || 'Nearby discovery stopped');
      reject(error);
      if (!stopped) onError(error);
    });
  });
  child.stdin.write(JSON.stringify(config) + '\n');
  return {
    ready,
    async close() {
      stopped = true;
      clearTimeout(timer);
      child.stdin.end();
      await closed;
    }
  };
}

module.exports = { startPeerDiscovery };
