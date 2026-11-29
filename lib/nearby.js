'use strict';
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const https = require('node:https');
const { constants } = require('node:fs');
const { spawn } = require('node:child_process');
const { EventEmitter } = require('node:events');
const { PeerStore, CHUNK, hash, atomic, problem, runPeerWorker } = require('./peer-store');
const { startPeerListener } = require('./peer-listener');
const { startPeerDiscovery } = require('./peer-discovery');
const { interfaces, candidates } = require('./sharing/addresses');
const fingerprint = cert => cert?.raw ? hash(cert.raw) : '';
const friendly = name => typeof name === 'string' && name.trim() && name.length <= 80 && !/[\x00-\x1f\x7f]/.test(name);
const code = (a, b) => hash([a, b].sort().join(':')).slice(0, 12).toUpperCase().match(/.{4}/g).join(' ');
async function body(req, limit) {
  const data = []; let size = 0;
  for await (const chunk of req) { size += chunk.length; if (size > limit) throw problem('Request too large', 413); data.push(chunk); }
  return Buffer.concat(data);
}
const sourceFlags = constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK;
async function prepareLegacy(sources, signal) {
  const files = [];
  for (const source of sources) {
    signal.throwIfAborted();
    const stat = await fs.lstat(source);
    if (!stat.isFile() || stat.isSymbolicLink()) throw Error('Choose regular files; folders can be shared in Files.');
    const handle = await fs.open(source, sourceFlags);
    try {
      const hasher = crypto.createHash('sha256');
      for await (const chunk of handle.createReadStream({ autoClose: false })) { signal.throwIfAborted(); hasher.update(chunk); }
      files.push({ name: path.basename(source), size: stat.size, hash: hasher.digest('hex') });
    } finally { await handle.close(); }
  }
  return files;
}
async function openLegacySource(source) {
  const handle = await fs.open(source, sourceFlags);
  return {
    async read(part, length) {
      const data = Buffer.alloc(length);
      let read = 0;
      while (read < length) {
        const { bytesRead } = await handle.read(data, read, length - read, part * CHUNK + read);
        if (!bytesRead) throw Error('Source file changed');
        read += bytesRead;
      }
      return { data, digest: hash(data) };
    },
    close: () => handle.close()
  };
}

function openRustSource(binary, path, identity, signal) {
  const child = spawn(binary, ['peer-send-chunks-stdio'], { signal });
  let failure, stderr = '';
  child.on('error', error => { failure = error; });
  child.stdin.on('error', () => {});
  child.stderr.setEncoding('utf8').on('data', text => { stderr = (stderr + text).slice(-8192); });
  const done = new Promise(resolve => child.once('close', resolve));
  const result = async () => {
    const status = await done;
    if (failure) throw failure;
    if (status !== 0) throw Error(stderr.trim() || 'Rust source reader failed');
  };
  const stdout = child.stdout[Symbol.asyncIterator]();
  let pending = Buffer.alloc(0);
  child.stdin.write(JSON.stringify({ path, identity }) + '\n');
  return {
    async read(part, length) {
      child.stdin.write(part + '\n');
      // Each reply contains 64 ASCII checksum bytes followed by the requested bytes.
      const frame = Buffer.allocUnsafe(64 + length);
      let filled = 0;
      while (filled < frame.length) {
        if (!pending.length) {
          const next = await stdout.next();
          if (next.done) {
            await result();
            throw Error('Incomplete Rust source reply');
          }
          pending = next.value;
        }
        const count = pending.copy(frame, filled);
        pending = pending.subarray(count);
        filled += count;
      }
      return { digest: frame.toString('ascii', 0, 64), data: frame.subarray(64) };
    },
    async verify() {
      child.stdin.end('finish\n');
      child.stdout.resume();
      await result();
    },
    async close() {
      if (child.exitCode === null && child.signalCode === null && !failure) child.kill();
      child.stdout.destroy();
      await done;
    }
  };
}
async function loadLegacyProfile(directory) {
  await fs.mkdir(directory, { recursive: true, mode: 0o700 });
  const file = path.join(directory, 'identity.json');
  let identity, settings;
  try { identity = JSON.parse(await fs.readFile(file, 'utf8')); }
  catch (error) {
    if (error.code !== 'ENOENT') throw error;
    const pems = await require('selfsigned').generate([{ name: 'commonName', value: 'Airdrop nearby' }], { keySize: 2048, algorithm: 'sha256', notAfterDate: new Date('2126-01-01T00:00:00Z') });
    identity = { key: pems.private, cert: pems.cert };
    await atomic(file, identity);
  }
  try { settings = JSON.parse(await fs.readFile(path.join(directory, 'trusted.json'), 'utf8')); }
  catch (error) { if (error.code !== 'ENOENT') throw error; }
  return { identity, id: hash(new crypto.X509Certificate(identity.cert).raw), settings };
}
class Nearby extends EventEmitter {
  constructor({ directory, inbox, name = os.hostname(), approve = async () => false, discovery = true, host = '::', port = 53318, concurrency = 2, maintenanceRoot, rustWorkspace } = {}) {
    super(); this.maintenanceRoot = maintenanceRoot; this.directory = directory; this.name = friendly(name) ? name : 'Linux device';
    this.approve = approve; this.discovery = discovery; this.host = host; this.preferredPort = port;
    this.concurrency = Math.max(1, Math.min(4, Number(concurrency) || 2));
    this.rustWorkspace = rustWorkspace;
    this.store = new PeerStore(path.join(directory, 'incoming'), inbox, rustWorkspace);
    this.peers = new Map(); this.active = new Map(); this.requests = 0; this.pendingPair = false;
    this.journalQueue = Promise.resolve(); this.refreshing = false;
    this.discoveryUpdates = Promise.resolve();
    this.networkInterfaces = interfaces; this.startedAt = Date.now();
  }
  get busy() { return this.active.size > 0 || this.store.locks.size > 0; }
  profile(input) {
    return runPeerWorker(this.rustWorkspace, 'peer-profile-stdio', { ...input, directory: path.resolve(this.directory) }, { maxBuffer: 32 * 1024 * 1024 });
  }
  async filterAddresses(groups) {
    if (!groups.length) return [];
    const interfaces = this.networkInterfaces();
    if (this.rustWorkspace) return runPeerWorker(this.rustWorkspace, 'peer-addresses-stdio', { groups, interfaces });
    return groups.map(group => group.flatMap(address => candidates(address, interfaces)));
  }
  async initialize() {
    const { identity, id, settings } = this.rustWorkspace ? await this.profile({ action: 'load' }) : await loadLegacyProfile(this.directory);
    this.identity = identity;
    this.id = id;
    this.settings = settings === undefined ? { name: this.name, trusted: {}, enabled: true } : settings;
    this.name = this.settings.name; this.concurrency = this.settings.concurrency || this.concurrency; this.outgoing = [];
    if (Number.isInteger(this.settings.port) && this.settings.port >= 0 && this.settings.port <= 65535) this.preferredPort = this.settings.port;
    const hints = Object.entries(this.settings.trusted).filter(([id, saved]) => {
      const hint = saved.endpoint;
      return /^[a-f0-9]{64}$/.test(id) && hint && Number.isInteger(hint.port) && hint.port > 0 && hint.port < 65536 && Array.isArray(hint.addresses);
    });
    const filtered = await this.filterAddresses(hints.map(([, saved]) => saved.endpoint.addresses.slice(0, 4)));
    hints.forEach(([id, saved], index) => {
      const addresses = filtered[index];
      if (addresses.length) this.peers.set(id, { id, name: saved.name, port: saved.endpoint.port, addresses, online: false, seen: 0, source: 'hint' });
    });
    if (this.rustWorkspace) this.outgoing = await this.profile({ action: 'load-outgoing' });
    else {
      try { this.outgoing = JSON.parse(await fs.readFile(path.join(this.directory, 'outgoing.json'), 'utf8')); }
      catch (e) { if (e.code !== 'ENOENT') throw e; }
      // Keep the manifest and paths available for an explicit retry after restart.
      for (const s of this.outgoing) if (['preparing', 'sending', 'waiting'].includes(s.status)) s.status = 'interrupted';
    }
    await this.store.initialize();
    if (this.settings.enabled !== false) await this.start();
    return this;
  }
  saveSettings() {
    const work = () => this.rustWorkspace
      ? this.profile({ action: 'save-trusted', settings: this.settings })
      : atomic(path.join(this.directory, 'trusted.json'), this.settings);
    this.journalQueue = this.journalQueue.then(work, work); return this.journalQueue;
  }
  pairDetails(peer, name) {
    if (this.rustWorkspace) return this.profile({ action: 'pair-details', local: this.id, peer, name });
    return { name, code: code(this.id, peer) };
  }
  async trustPeer(peer, name, endpoint) {
    if (!this.rustWorkspace) {
      this.settings.trusted[peer] = { name, autoAccept: false, paired: Date.now(), ...(endpoint && { endpoint }) };
      await this.saveSettings();
      return;
    }
    const work = async () => {
      const { trusted } = this.settings;
      const before = trusted[peer];
      const record = await this.profile({ action: 'trust-peer', settings: this.settings, peer, name, endpoint });
      if (!before) trusted[peer] = record;
      else if (trusted[peer] === before && !before.endpoint && record.endpoint) before.endpoint = record.endpoint;
    };
    this.journalQueue = this.journalQueue.then(work, work);
    await this.journalQueue;
  }
  saveOutgoing() {
    const work = () => this.rustWorkspace
      ? this.profile({ action: 'save-outgoing', transfers: this.outgoing })
      : atomic(path.join(this.directory, 'outgoing.json'), this.outgoing);
    this.journalQueue = this.journalQueue.then(work, work); return this.journalQueue;
  }
  async start() {
    if (this.server) return;
    if (this.rustWorkspace) {
      const listener = await startPeerListener(this.rustWorkspace, {
        ...this.identity, host: this.host, port: this.preferredPort, name: this.name,
        profile: path.resolve(this.directory)
      }, this.handle.bind(this));
      this.server = listener.server;
      this.port = listener.port;
      this.peerListener = listener;
      listener.closed.then(() => {
        if (this.peerListener !== listener || !this.server) return;
        this.discoveryError = listener.exitError().message;
        this.stop().catch(() => {});
      });
    } else {
      await this.startLegacyListener();
    }
    if (this.discovery) await this.restartDiscovery();
    this.timer = setInterval(() => this.refresh().catch(e => { this.discoveryError = e.message; }), 5000); this.timer.unref();
  }
  async startLegacyListener() {
    this.server = https.createServer({ key: this.identity.key, cert: this.identity.cert, requestCert: true, rejectUnauthorized: false, minVersion: 'TLSv1.2' }, (req, res) => this.handle(req, res));
    this.sockets = new Set();
    this.server.on('connection', socket => { this.sockets.add(socket); socket.on('close', () => this.sockets.delete(socket)); });
    this.server.requestTimeout = 120000; this.server.headersTimeout = 10000;
    const listen = port => new Promise((resolve, reject) => {
      const server = this.server;
      const failed = error => { server.removeListener('listening', ready); reject(error); };
      const ready = () => { server.removeListener('error', failed); resolve(); };
      server.once('error', failed); server.once('listening', ready); server.listen(port, this.host);
    });
    try { await listen(this.preferredPort); }
    catch (error) {
      if (error.code === 'EADDRINUSE' && this.preferredPort) await listen(0);
      else if (['EAFNOSUPPORT', 'EADDRNOTAVAIL'].includes(error.code) && this.host === '::') { this.host = '0.0.0.0'; await listen(this.preferredPort).catch(e => e.code === 'EADDRINUSE' ? listen(0) : Promise.reject(e)); }
      else { this.server = null; throw error; }
    }
    this.port = this.server.address().port;
  }
  async closeDiscovery() {
    const worker = this.discoveryWorker; this.discoveryWorker = null;
    if (worker) await worker.close();
    const bonjour = this.bonjour; this.bonjour = null;
    this.browser?.stop(); this.browser = null;
    if (!bonjour) return;
    await new Promise(resolve => bonjour.unpublishAll(resolve));
    await new Promise(resolve => bonjour.destroy(resolve));
  }
  async restartDiscovery() {
    const server = this.server;
    const restart = {};
    this.discoveryRestart = restart;
    await this.closeDiscovery();
    if (!server || server !== this.server || !this.discovery || this.discoveryRestart !== restart) return;
    try {
      this.discoveryError = '';
      const interfaces = this.networkInterfaces();
      this.interfacesKey = JSON.stringify(interfaces);
      if (this.rustWorkspace) {
        const error = cause => {
          if (this.discoveryWorker === worker)
            this.discoveryError = 'Nearby discovery unavailable: ' + cause.message;
        };
        const worker = startPeerDiscovery(this.rustWorkspace, {
          id: this.id, name: this.name, port: this.port, interfaces, revision: crypto.randomBytes(8).toString('hex')
        }, event => {
          if (event.event === 'error') error(Error(event.message));
          else this.queueDiscovery(worker, async () => {
            if (event.event === 'service') await this.discovered(event.service);
            else if (event.event === 'removed') this.markDiscoveryRemoved(event.id);
          });
        }, error);
        this.discoveryWorker = worker;
        await worker.ready;
        return;
      }
      const { Bonjour } = require('bonjour-service');
      this.bonjour = new Bonjour(undefined, error => { this.discoveryError = 'Nearby discovery unavailable: ' + error.message; });
      // Bonjour caches advertised addresses. A new announcer is necessary after
      // an interface changes; the TLS listener and active transfers stay intact.
      this.service = this.bonjour.publish({ name: 'Airdrop-' + this.id.slice(0, 16), host: 'airdrop-' + this.id.slice(0, 32) + '.local', type: 'airdrop-linux', port: this.port,
        txt: { id: this.id, name: this.name, v: '1', revision: crypto.randomBytes(8).toString('hex') } });
      const announcer = this.bonjour;
      const discover = service => this.queueDiscovery(announcer, () => this.discovered(service));
      this.browser = this.bonjour.find({ type: 'airdrop-linux' }, discover);
      // A peer may reconnect without delivering a goodbye on its old network.
      // Changed TXT revisions also refresh addresses for already-known services.
      this.browser.on('txt-update', discover);
      this.browser.on('down', service => this.queueDiscovery(announcer, () => this.markDiscoveryRemoved(service.txt?.id)));
    } catch (error) {
      if (this.server === server && this.discoveryRestart === restart)
        this.discoveryError = 'Nearby discovery unavailable: ' + error.message;
    }
  }
  discoverySession() { return this.discoveryWorker || this.bonjour; }
  queueDiscovery(session, work) {
    this.discoveryUpdates = this.discoveryUpdates.then(async () => {
      if (this.discoverySession() === session) await work();
    }).catch(error => {
      if (this.discoverySession() === session) this.discoveryError = 'Nearby discovery unavailable: ' + error.message;
    });
  }
  markDiscoveryRemoved(id) {
    const peer = this.peers.get(id);
    if (peer) peer.seen = 0;
  }
  async discovered(service) {
    const { id, name, v } = service.txt || {};
    if (v !== '1' || !/^[a-f0-9]{64}$/.test(id) || id === this.id || !friendly(name) || !Number.isInteger(service.port) || service.port < 1 || service.port > 65535) return;
    // DNS-SD is a hint, never an authentication boundary. Do not let remote
    // records turn this native client into a proxy to public/loopback services.
    const session = this.discoverySession();
    const [safe] = await this.filterAddresses([service.addresses || []]);
    if (this.discoverySession() !== session || !safe.length || (!this.peers.has(id) && this.peers.size >= 100)) return;
    const peer = this.peers.get(id) || {};
    const discovered = [...new Set(safe)].slice(0, 4);
    const addresses = JSON.stringify(peer.addresses) === JSON.stringify(discovered) ? peer.addresses : discovered;
    const online = !!peer.online && peer.port === service.port && addresses.includes(peer.address);
    // Preserve the object used by an in-flight liveness check or transfer.
    Object.assign(peer, { id, name, addresses, port: service.port, seen: Date.now(), online, source: 'discovery' });
    this.peers.set(id, peer);
    this.refresh().catch(() => {});
  }
  async refresh() {
    if (this.refreshing) return; this.refreshing = true;
    try {
      if (this.discovery && this.server && (this.discoveryError || JSON.stringify(this.networkInterfaces()) !== this.interfacesKey)) await this.restartDiscovery();
      this.browser?.update();
      const peers = [...this.peers.values()].map(peer => ({ peer, addresses: peer.addresses, port: peer.port }));
      const filtered = await this.filterAddresses(peers.map(entry => entry.addresses));
      let index = 0;
      const probe = async ({ peer, addresses, port }, safe) => {
        if (peer.addresses !== addresses || peer.port !== port) return;
        if (peer.source === 'discovery' && Date.now() - peer.seen > 120000 && !this.settings.trusted[peer.id] && ![...this.active.keys()].some(id => this.outgoing.find(s => s.id === id)?.peer === peer.id)) { this.peers.delete(peer.id); return; }
        peer.checking = true;
        try {
          // A bounded race avoids a stale interface delaying a working one.
          const address = await Promise.any((peer.source ? safe : addresses).slice(0, 4).map(async address => {
            await this.request({ ...peer, port, address }, '/hello', undefined, { timeout: 2000 }); return address;
          }));
          if (peer.addresses !== addresses || peer.port !== port) return;
          peer.address = address; peer.online = true; peer.error = '';
          const saved = this.settings.trusted[peer.id];
          safe = safe.slice(0, 4);
          if (saved && safe.length && JSON.stringify(saved.endpoint) !== JSON.stringify({ addresses: safe, port: peer.port })) {
            saved.endpoint = { addresses: safe, port: peer.port }; await this.saveSettings();
          }
        } catch {
          if (peer.addresses === addresses && peer.port === port) {
            peer.online = false; peer.error = 'Discovered address is unreachable. The device may be offline or this network may block direct connections. Share a link / QR instead.';
          }
        }
        finally { peer.checking = false; }
      };
      await Promise.all(Array.from({ length: Math.min(4, peers.length) }, async () => { while (index < peers.length) { const i = index++; await probe(peers[i], filtered[i]); } }));
    } finally { this.refreshing = false; }
  }
  request(peer, url, data, { binary = false, signal, timeout = 90000, headers = {} } = {}) {
    const payload = data === undefined ? null : binary ? data : Buffer.from(JSON.stringify(data));
    if (this.rustWorkspace) {
      return runPeerWorker(this.rustWorkspace, 'peer-request-stdio', {
        address: peer.address || peer.addresses?.[0], port: peer.port, peer: peer.id,
        path: url, post: payload !== null, binary, timeout, headers, identity: this.identity
      }, { signal, payload: payload ?? Buffer.alloc(0), maxBuffer: 4 * 1024 * 1024 });
    }
    return new Promise((resolve, reject) => {
      const req = https.request({ hostname: peer.address || peer.addresses?.[0], port: peer.port, path: url, method: payload === null ? 'GET' : 'POST',
        key: this.identity.key, cert: this.identity.cert, rejectUnauthorized: false, agent: false, signal,
        headers: { ...(payload ? { 'Content-Type': binary ? 'application/octet-stream' : 'application/json', 'Content-Length': payload.length } : {}), ...headers } }, async res => {
        try {
          const value = JSON.parse((await body(res, 2 * 1024 * 1024)).toString());
          if (res.statusCode >= 400) throw problem(value.error || 'Device request failed', res.statusCode);
          resolve(value);
        } catch (e) { reject(e); }
      });
      const timer = setTimeout(() => req.destroy(Error('Device did not respond in time. Check it is open, then retry.')), timeout); timer.unref();
      req.once('close', () => clearTimeout(timer)); req.on('error', reject);
      req.on('socket', socket => socket.once('secureConnect', () => {
        if (fingerprint(socket.getPeerCertificate()) !== peer.id) { req.destroy(Error('Device identity changed. Forget and pair again.')); return; }
        req.end(payload);
      }));
    });
  }
  async handle(req, res, authenticatedPeer) {
    res.setHeader('Content-Type', 'application/json'); res.setHeader('Cache-Control', 'no-store');
    const reply = (status, value) => { if (!res.destroyed) { res.writeHead(status); res.end(JSON.stringify(value)); } };
    if (this.requests >= 8) { reply(429, { error: 'Device is busy. Retry shortly.' }); return; }
    this.requests++; let release;
    const interrupted = new AbortController();
    res.once('close', () => { if (!res.writableFinished) interrupted.abort(); });
    try {
      const peer = this.rustWorkspace ? authenticatedPeer : fingerprint(req.socket.getPeerCertificate());
      if (!peer || req.headers.origin) throw problem('Native device authentication required', 403);
      if (!this.rustWorkspace && req.url === '/hello' && req.method === 'GET') return reply(200, { id: this.id, name: this.name, protocol: 1 });
      if (req.url === '/pair' && req.method === 'POST') {
        if (this.pendingPair) throw problem('Another pairing is pending', 429);
        this.pendingPair = true;
        try {
          const data = JSON.parse((await body(req, 1024)).toString());
          if (!friendly(data.name)) throw problem('Invalid device name');
          if (this.settings.trusted[peer]) return reply(200, { name: this.name });
          const details = await this.pairDetails(peer, data.name);
          if (!await this.confirm({ type: 'pair', ...details })) throw problem('Pairing declined', 403);
          await this.trustPeer(peer, data.name);
          return reply(200, { name: this.name });
        } finally { this.pendingPair = false; }
      }
      const trusted = this.settings.trusted[peer];
      if (!trusted) throw problem('Pair this device first', 403);
      const match = /^\/transfers\/([a-f0-9]{32})(?:\/(\d+)\/(\d+|finish))?$/.exec(req.url);
      if (!match) throw problem('Unknown device operation', 404);
      const [, id, index, part] = match;
      if (req.method === 'POST' && this.maintenanceRoot) release = await require('./maintenance').acquire(this.maintenanceRoot);
      if (!this.rustWorkspace && req.method === 'GET' && index === undefined) return reply(200, await this.store.getStatus(id, peer));
      if (req.method !== 'POST') throw problem('Unknown device operation', 405);
      if (index === undefined) {
        const data = JSON.parse((await body(req, 512 * 1024)).toString());
        if (data.cancel === true) return reply(200, await this.store.cancel(id, peer));
        return reply(200, await this.store.create(id, peer, data.files, files => trusted.autoAccept || this.confirm({ type: 'receive', name: trusted.name, files })));
      }
      if (part === 'finish') return reply(200, await this.store.finish(id, peer, Number(index), interrupted.signal));
      reply(200, await this.store.chunk(id, peer, Number(index), Number(part), await body(req, CHUNK), req.headers['x-chunk-sha256']));
    } catch (e) {
      reply(e.code === 'ENOSPC' ? 507 : e.status || 400, { error: e.code === 'ENOSPC' ? 'Receiving device is out of disk space. Free space and retry.' : e.message });
    } finally { this.requests--; await release?.(); }
  }
  async confirm(details) {
    let timer;
    try { return await Promise.race([this.approve(details), new Promise(resolve => { timer = setTimeout(() => resolve(false), 60000); timer.unref(); })]); }
    finally { clearTimeout(timer); }
  }
  async pair(id) {
    if (this.settings.trusted[id]) return;
    if (this.pendingOutgoingPair) throw Error('Finish the current pairing before starting another.');
    const peer = this.peers.get(id);
    if (!peer?.online) throw Error('Device is offline. Open Airdrop on both devices and retry.');
    this.pendingOutgoingPair = true;
    try {
      this.pairing = await this.pairDetails(id, peer.name);
      if (!await this.confirm({ type: 'pair', ...this.pairing })) throw Error('Pairing cancelled');
      const result = await this.request(peer, '/pair', { name: this.name });
      const [safe] = await this.filterAddresses([peer.addresses]);
      const addresses = safe.slice(0, 4);
      await this.trustPeer(id, result.name, addresses.length ? { addresses, port: peer.port } : undefined);
    } finally { this.pairing = null; this.pendingOutgoingPair = false; }
  }
  async configure({ name, enabled, id, autoAccept, forget, clearHistory, concurrency, port } = {}) {
    if (port !== undefined) {
      if (!Number.isInteger(port) || port < 0 || port > 65535) throw Error('Choose a port from 1–65535, or 0 for automatic.');
      if (this.busy || this.requests) throw Error('Wait for active transfers before changing the port.');
      this.settings.port = this.preferredPort = port;
    }
    if (concurrency !== undefined) { if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 4) throw Error('Choose 1–4 simultaneous transfers'); this.settings.concurrency = this.concurrency = concurrency; }
    if (name !== undefined) { if (!friendly(name)) throw Error('Use a device name of 1–80 characters'); this.settings.name = this.name = name.trim(); }
    if (enabled !== undefined) { if (typeof enabled !== 'boolean') throw Error('Invalid nearby preference'); this.settings.enabled = enabled; }
    if (id !== undefined) {
      if (!this.settings.trusted[id]) throw Error('Device is not paired');
      if (forget === true) delete this.settings.trusted[id];
      else { if (typeof autoAccept !== 'boolean') throw Error('Invalid receive permission'); this.settings.trusted[id].autoAccept = autoAccept; }
    }
    if (clearHistory === true) {
      if (this.active.size || this.requests || this.store.locks.size) throw Error('Wait for active transfers before clearing history');
      await fs.rm(this.store.directory, { recursive: true, force: true }); await this.store.initialize();
      this.outgoing = []; await this.saveOutgoing();
    }
    await this.saveSettings();
    if (enabled === false || port !== undefined) await this.stop();
    else if (name !== undefined && this.server && this.discovery) await this.restartDiscovery();
    if (this.settings.enabled !== false) await this.start();
  }
  async send(id, sources, retryId) {
    if (this.active.size >= this.concurrency) throw Error('All transfer slots are busy. Wait or cancel a transfer.');
    if (!this.settings.trusted[id]) throw Error('Pair this device before sending');
    const peer = this.peers.get(id);
    if (!peer?.online || !this.server) throw Error('Device is offline. Open Airdrop on both devices and retry.');
    let s = retryId && this.outgoing.find(s => s.id === retryId && s.peer === id);
    if (retryId && !s) throw Error('Transfer unavailable');
    if (s && this.active.has(s.id)) throw Error('Transfer is already running');
    if (!s) {
      if (this.outgoing.length >= 100) throw Error('Transfer history is full. Clear old transfers in Settings.');
      s = { id: crypto.randomBytes(16).toString('hex'), peer: id, name: this.settings.trusted[id].name, sources, files: [], status: 'preparing', created: Date.now(), bytes: 0 };
      this.outgoing.push(s);
    }
    const controller = new AbortController(); this.active.set(s.id, controller);
    const request = (url, data, options) => this.request(peer, url, data, { ...options, signal: controller.signal });
    let release;
    try {
      if (this.maintenanceRoot) release = await require('./maintenance').acquire(this.maintenanceRoot);
      s.status = 'preparing'; s.error = ''; await this.saveOutgoing();
      const signal = controller.signal;
      const prepared = this.rustWorkspace ? await runPeerWorker(this.rustWorkspace, 'peer-send-manifest-stdio', s.sources, { signal }) : null;
      const files = prepared ? prepared.map(entry => entry.file) : await prepareLegacy(s.sources, signal);
      if (s.files.length && (s.files.length !== files.length || s.files.some((old, index) => {
        const file = files[index];
        return old.name !== file.name || old.size !== file.size || old.hash !== file.hash;
      }))) throw Error('Source files changed. Start a new transfer.');
      s.files = files; s.total = files.reduce((sum, f) => sum + f.size, 0); s.status = 'waiting'; await this.saveOutgoing();
      const remote = await request('/transfers/' + s.id, { files });
      s.status = 'sending'; s.bytes = 0; const start = Date.now(); let transmitted = 0;
      for (let index = 0; index < files.length; index++) {
        const file = files[index], state = remote.files[index];
        s.currentFile = file.name; s.fileBytes = 0; s.fileSize = file.size;
        if (state.stored) { s.bytes += file.size; continue; }
        const source = prepared
          ? openRustSource(this.rustWorkspace, s.sources[index], prepared[index].identity, signal)
          : await openLegacySource(s.sources[index]);
        try {
          for (let part = 0; part < Math.ceil(file.size / CHUNK); part++) {
            controller.signal.throwIfAborted();
            const length = Math.min(CHUNK, file.size - part * CHUNK);
            if (!state.chunks.includes(part)) {
              const { data, digest } = await source.read(part, length);
              await request(`/transfers/${s.id}/${index}/${part}`, data, { binary: true, headers: { 'X-Chunk-Sha256': digest } });
              transmitted += length;
            }
            s.bytes += length; s.fileBytes += length; s.speed = Math.round(transmitted * 1000 / Math.max(1, Date.now() - start));
            s.remaining = s.speed ? Math.ceil((s.total - s.bytes) / s.speed) : null; this.emit('progress', this.publicTransfer(s));
          }
          await source.verify?.();
          s.verifying = true; this.emit('progress', this.publicTransfer(s));
          await request(`/transfers/${s.id}/${index}/finish`, {});
          s.verifying = false;
        } finally { await source.close(); }
        await this.saveOutgoing();
      }
      s.status = 'complete'; s.completed = Date.now(); s.remaining = 0; this.settings.trusted[id].lastUsed = Date.now(); await this.saveSettings();
    } catch (e) { s.status = controller.signal.aborted ? 'cancelled' : 'interrupted'; s.error = controller.signal.aborted ? 'Cancelled. Retry to resume verified chunks.' : e.message; }
    finally { this.active.delete(s.id); try { await this.saveOutgoing(); this.emit('progress', this.publicTransfer(s)); } finally { await release?.(); } }
    return this.publicTransfer(s);
  }
  publicTransfer(s) { const { sources, ...safe } = s; return safe; }
  cancel(id) { this.active.get(id)?.abort(); }
  async snapshot() {
    const ids = new Set([...this.peers.keys(), ...Object.keys(this.settings.trusted)]);
    return { name: this.name, pairing: this.pairing || null, concurrency: this.concurrency, port: this.port, preferredPort: this.preferredPort, enabled: this.settings.enabled !== false, discoveryError: this.discoveryError || '', devices: [...ids].map(id => {
      const found = this.peers.get(id), saved = this.settings.trusted[id];
      return { id, name: saved?.name || found?.name, online: !!this.server && !!found?.online, availability: found?.checking ? 'checking' : this.server && found?.online ? 'available' : found?.seen ? 'unreachable' : 'offline', error: found?.error || '', trusted: !!saved, autoAccept: !!saved?.autoAccept, lastUsed: saved?.lastUsed || 0 };
    }).sort((a, b) => b.lastUsed - a.lastUsed || a.name.localeCompare(b.name)), outgoing: this.outgoing.map(s => this.publicTransfer(s)), incoming: await this.store.history() };
  }
  async stop() {
    clearInterval(this.timer); for (const controller of this.active.values()) controller.abort();
    const server = this.server, listener = this.peerListener;
    this.server = null; this.peerListener = null;
    await this.closeDiscovery();
    if (listener) await listener.close();
    else {
      for (const socket of this.sockets || []) socket.destroy();
      if (server) await new Promise(resolve => server.close(resolve));
    }
    for (const p of this.peers.values()) p.online = false;
  }
}
module.exports = { Nearby, code, fingerprint };
