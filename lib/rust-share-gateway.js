'use strict';
const { spawn } = require('node:child_process');
const { ShareGateway } = require('./device-share');

class RustShareGateway extends ShareGateway {
  constructor(binary, options = {}) {
    super(options);
    this.binary = binary;
    this.onFailure = options.onFailure || (() => {});
    this.guestRoot = options.guestRoot;
    this.guest = {
      start: async (sources = [], { allowUploads = true } = {}) => {
        if (!Array.isArray(sources) || sources.length > 100) throw Error('Choose up to 100 files');
        if (!sources.every(source => typeof source === 'string')) throw Error('Choose regular, shareable files');
        if (typeof allowUploads !== 'boolean') throw Error('Invalid upload permission');
        return this.command({ type: 'startGuest', sources, allowUploads });
      },
      close: () => this.command({ type: 'stopGuest' })
    };
    this.updates = new Map();
    this.sequence = 0;
  }

  state() {
    return { origin: this.origin ?? null, epoch: this.epoch || 0, token: this.token, cookie: this.cookie };
  }

  async listen(address = '127.0.0.1') {
    this.stopping = false;
    try {
      const port = await this.start(address);
      if (!this.secure) await this.setOrigin('http://' + address + ':' + port);
      return { address, port, target: 'http://127.0.0.1:' + port };
    } catch (error) {
      await this.close();
      throw error;
    }
  }

  start(address) {
    const child = spawn(this.binary, [], { stdio: ['pipe', 'pipe', 'inherit'] });
    this.child = child;
    this.done = new Promise(resolve => child.once('close', resolve));
    child.stdin.on('error', () => {});
    child.stdout.setEncoding('utf8');
    return new Promise((resolve, reject) => {
      let ready = false, failed = false, buffer = '';
      const deadline = setTimeout(() => reject(Error('The Rust sharing gateway did not start.')), 5000);
      const fail = () => {
        if (failed) return;
        failed = true;
        clearTimeout(deadline);
        const error = Error('The Rust sharing gateway stopped unexpectedly.');
        for (const update of this.updates.values()) {
          clearTimeout(update.deadline);
          update.reject(error);
        }
        this.updates.clear();
        if (!ready) reject(error);
        else if (!this.stopping) {
          this.origin = null;
          this.probeController?.abort();
          this.onFailure(error);
        }
      };
      child.once('error', fail);
      child.once('close', () => { this.child = null; fail(); });
      child.stdout.on('data', chunk => {
        if (this.stopping) return;
        buffer += chunk;
        if (buffer.length > 65536) {
          child.kill();
          return;
        }
        let end;
        while ((end = buffer.indexOf('\n')) >= 0) {
          let event;
          try { event = JSON.parse(buffer.slice(0, end)); }
          catch { child.kill(); return; }
          buffer = buffer.slice(end + 1);
          if (!ready && event?.type === 'listening' && Number.isInteger(event.port) && event.port > 0 && event.port <= 65535) {
            clearTimeout(deadline);
            ready = true;
            resolve(event.port);
          } else if (event?.type === 'updated') {
            const update = this.updates.get(event.id);
            if (update) {
              this.updates.delete(event.id);
              clearTimeout(update.deadline);
              if (typeof event.error === 'string') update.reject(Error(event.error));
              else update.resolve(event.result);
            }
          } else if (ready && event?.epoch === (this.epoch || 0) && this.origin) {
            if (event.type === 'paired') this.onPair();
            if (event.type === 'verified') this.onVerified(event.epoch);
          }
        }
      });
      child.stdin.write(JSON.stringify({
        address, backend: this.backend.origin, guestRoot: this.guestRoot,
        secure: this.secure, proxyHost: this.proxyHost, state: this.state()
      }) + '\n');
    });
  }

  command(command) {
    if (!this.child || this.stopping) {
      return command.type === 'startGuest'
        ? Promise.reject(Error('Guest sharing is unavailable'))
        : Promise.resolve();
    }
    const id = ++this.sequence;
    return new Promise((resolve, reject) => {
      const deadline = setTimeout(() => {
        this.updates.delete(id);
        this.child?.kill();
        reject(Error('The Rust sharing gateway did not update its session.'));
      }, 5000);
      this.updates.set(id, { resolve, reject, deadline });
      this.child.stdin.write(JSON.stringify({ ...command, id }) + '\n');
    });
  }

  setOrigin(origin) {
    super.setOrigin(origin);
    return this.command({ type: 'update', state: this.state() });
  }

  revoke() {
    return Promise.all([super.revoke(), this.command({ type: 'update', state: this.state() })]);
  }

  async close() {
    this.stopping = true;
    const child = this.child;
    if (child) {
      child.stdin.end();
      const deadline = setTimeout(() => child.kill('SIGKILL'), 1500);
      await this.done;
      clearTimeout(deadline);
    }
    await super.close();
  }
}

module.exports = { RustShareGateway };
