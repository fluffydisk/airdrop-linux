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

function relayTransportSettings() {
  return {
    caFile: process.env.AIRDROP_RELAY_CA_FILE || process.env.NODE_EXTRA_CA_CERTS,
    connectIp: process.env.AIRDROP_RELAY_CONNECT_IP || undefined
  };
}

async function enrollRust(binary, { url, deviceKey, signal, caFile, connectIp }) {
  const relay = relayUrl(url);
  deviceId(deviceKey);
  signal?.throwIfAborted();

  return new Promise((resolve, reject) => {
    const child = spawn(binary, ['--enroll'], { stdio: ['pipe', 'pipe', 'inherit'] });
    let output = '', failure, deadline;
    const abort = () => {
      child.stdin.end();
      deadline = setTimeout(() => child.kill('SIGKILL'), 1500);
    };
    signal?.addEventListener('abort', abort, { once: true });
    child.stdin.on('error', () => {});
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', chunk => {
      if (failure) return;
      output += chunk;
      if (output.length > 4096) {
        failure = Error('Invalid connection service response');
        child.kill();
      }
    });
    child.once('error', () => { failure ||= Error('Could not start the Rust relay client.'); });
    child.once('close', code => {
      signal?.removeEventListener('abort', abort);
      clearTimeout(deadline);
      if (signal?.aborted) return reject(signal.reason);
      if (failure) return reject(failure);
      if (code !== 0) return reject(Error('The Rust relay client could not register this computer.'));
      try {
        const reply = JSON.parse(output);
        if (typeof reply.error === 'string') return reject(Error(reply.error));
        if (typeof reply.accessKey === 'string' && /^device\.[a-f0-9]{64}$/.test(reply.accessKey)) {
          return resolve(reply.accessKey);
        }
      } catch {}
      reject(Error('Invalid connection service response'));
    });
    child.stdin.write(JSON.stringify({ url: relay.origin, deviceKey, caFile, connectIp }) + '\n');
  });
}

module.exports = { RustRelayClient, enrollRust, relayTransportSettings };
