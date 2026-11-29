'use strict';
const { spawn } = require('node:child_process');
const { deviceId, relayUrl } = require('./relay-protocol');

class RustRelayClient {
  constructor(binary, { url, accessKey, deviceKey, target, onState = () => {}, caFile, connectIp }) {
    const relay = relayUrl(url);
    this.binary = binary;
    this.expectedOrigin = `https://${deviceId(deviceKey)}.${relay.host}`;
    this.options = { url: relay.origin, accessKey, deviceKey, target, caFile, connectIp };
    this.onState = onState;
  }

  start() {
    if (this.child) return;
    this.stopping = false;
    let terminal = false;
    const child = spawn(this.binary, ['--stdio'], { stdio: ['pipe', 'pipe', 'inherit'] });
    this.child = child;
    const fail = message => {
      if (this.stopping || terminal) return;
      terminal = true;
      this.onState({ status: 'error', message });
    };
    this.done = new Promise(resolve => child.once('close', () => {
      this.child = null;
      fail('The Rust relay client stopped unexpectedly.');
      resolve();
    }));
    child.once('error', () => fail('Could not start the Rust relay client.'));
    child.stdin.on('error', () => {});
    child.stdout.setEncoding('utf8');
    let pending = '';
    child.stdout.on('data', chunk => {
      if (terminal || this.stopping) return;
      pending += chunk;
      if (pending.length > 65536) {
        fail('The Rust relay client returned an invalid status.');
        this.stop();
        return;
      }
      let end;
      while ((end = pending.indexOf('\n')) >= 0) {
        try {
          const state = JSON.parse(pending.slice(0, end));
          pending = pending.slice(end + 1);
          if (!['connecting', 'checking', 'reconnecting', 'error'].includes(state.status) ||
              typeof state.message !== 'string' ||
              (state.status === 'checking' ? state.origin !== this.expectedOrigin : state.origin !== undefined)) {
            throw Error('Invalid relay status');
          }
          if (state.status === 'error') terminal = true;
          this.onState(state);
          if (terminal) return;
        } catch {
          fail('The Rust relay client returned an invalid status.');
          this.stop();
          return;
        }
      }
    });
    child.stdin.write(JSON.stringify(this.options) + '\n');
  }

  async stop() {
    const child = this.child;
    if (!child) return;
    this.stopping = true;
    child.stdin.end();
    const deadline = setTimeout(() => child.kill('SIGKILL'), 1500);
    try {
      await this.done;
    } finally {
      clearTimeout(deadline);
    }
  }
}

module.exports = { RustRelayClient };
