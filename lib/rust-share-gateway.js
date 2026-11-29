'use strict';
const http = require('node:http');
const { randomBytes, timingSafeEqual } = require('node:crypto');
const { spawn } = require('node:child_process');
const { ShareGateway } = require('./device-share');

class RustShareGateway extends ShareGateway {
  constructor(binary, options = {}) {
    super(options);
    this.binary = binary;
    this.onFailure = options.onFailure || (() => {});
    this.guestKey = randomBytes(32).toString('base64url');
    this.updates = new Map();
    this.sequence = 0;
  }

  state() {
    return { origin: this.origin ?? null, epoch: this.epoch || 0, token: this.token, cookie: this.cookie };
  }

  async listen(address = '127.0.0.1') {
    this.stopping = false;
    const key = Buffer.from(this.guestKey);
    this.guestServer = http.createServer((req, res) => {
      const supplied = Buffer.from(req.headers['x-airdrop-guest-bridge'] || '');
      if (supplied.length !== key.length || !timingSafeEqual(key, supplied) ||
          !this.origin || !req.url?.startsWith('/guest/')) {
        res.writeHead(403).end();
        return;
      }
      this.guest.handle(req, res, this.origin, this.secure).catch(() => {
        if (res.headersSent) res.destroy();
        else res.writeHead(500).end('Guest transfer unavailable');
      });
    });
    try {
      await new Promise((resolve, reject) => {
        this.guestServer.once('error', reject);
        this.guestServer.listen(0, '127.0.0.1', resolve);
      });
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
              update.resolve();
            }
          } else if (ready && event?.epoch === (this.epoch || 0) && this.origin) {
            if (event.type === 'paired') this.onPair();
            if (event.type === 'verified') this.onVerified(event.epoch);
          }
        }
      });
      child.stdin.write(JSON.stringify({
        address, backend: this.backend.origin, guestBackend: 'http://127.0.0.1:' + this.guestServer.address().port,
        guestKey: this.guestKey, secure: this.secure, proxyHost: this.proxyHost, state: this.state()
      }) + '\n');
    });
  }

  update() {
    if (!this.child || this.stopping) return Promise.resolve();
    const id = ++this.sequence;
    return new Promise((resolve, reject) => {
      const deadline = setTimeout(() => {
        this.updates.delete(id);
        this.child?.kill();
        reject(Error('The Rust sharing gateway did not update its session.'));
      }, 5000);
      this.updates.set(id, { resolve, reject, deadline });
      this.child.stdin.write(JSON.stringify({ type: 'update', id, state: this.state() }) + '\n');
    });
  }

  setOrigin(origin) {
    super.setOrigin(origin);
    return this.update();
  }

  revoke() {
    return Promise.all([super.revoke(), this.update()]);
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
    const guestServer = this.guestServer;
    this.guestServer = null;
    if (guestServer) {
      guestServer.closeAllConnections();
      await new Promise(resolve => guestServer.close(resolve));
    }
    await super.close();
  }
}

module.exports = { RustShareGateway };
