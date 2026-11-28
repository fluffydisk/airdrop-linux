'use strict';
const { getPaths } = require('./lib/paths');
require('dotenv').config({ path: process.env.AIRDROP_ENV_FILE || getPaths().env });
const express = require('express');
const webpush = require('web-push');
const fs = require('node:fs');
const http = require('node:http');
const { spawn } = require('node:child_process');
const path = require('node:path');
const archiver = require('archiver');
const { validName, rootDirectory, publishStream, openSharedFile } = require('./lib/files');
const { archiveName } = require('./ui/zip');

function loadJSON(file, fallback) {
  try { return JSON.parse(fs.readFileSync(file, 'utf8')); } catch { return fallback; }
}
function saveJSON(file, data) {
  const temp = file + '.tmp';
  fs.writeFileSync(temp, JSON.stringify(data, null, 2), { mode: 0o600 });
  fs.renameSync(temp, file);
}
function validSubscription(sub) {
  try {
    if (!sub || new URL(sub.endpoint).protocol !== 'https:' || sub.endpoint.length > 4096) return false;
    return ['p256dh', 'auth'].every(key => typeof sub.keys?.[key] === 'string' && /^[A-Za-z0-9_-]+={0,2}$/.test(sub.keys[key])) &&
      Buffer.from(sub.keys.p256dh, 'base64url').length === 65 && Buffer.from(sub.keys.auth, 'base64url').length === 16;
  } catch { return false; }
}

async function workspaceIdentity(root) {
  const directory = await fs.promises.lstat(root, { bigint: true });
  if (!directory.isDirectory()) throw Object.assign(new Error('Invalid share directory'), { status: 400 });
  return `${directory.dev}:${directory.ino}`;
}

async function rustJson(root, port, route, payload) {
  const headers = { 'x-airdrop-workspace': await workspaceIdentity(root) };
  if (payload) headers['content-type'] = 'application/json';
  const response = await fetch(`http://127.0.0.1:${port}${route}`, {
    headers, signal: AbortSignal.timeout(30000),
    ...(payload ? { method: 'POST', body: JSON.stringify(payload) } : {})
  });
  if (!response.ok) {
    await response.body?.cancel();
    throw Object.assign(Error('Rust file service rejected the request'), { status: response.status });
  }
  return response.json();
}

async function forwardRust(req, res, root, port, upstreamPath, { payload, sortEntries, download = false, method = req.method, onValidated } = {}) {
  const identity = await workspaceIdentity(root);
  if (req.aborted || res.destroyed) return;

  const headers = { 'x-airdrop-workspace': identity };
  if (payload) {
    headers['content-type'] = 'application/json';
    headers['content-length'] = payload.length;
  } else if (req.method === 'PUT' && req.headers['content-length'] !== undefined) {
    headers['content-length'] = req.headers['content-length'];
  }
  const upstream = http.request({
    hostname: '127.0.0.1', port, method,
      path: upstreamPath, headers
  }, incoming => {
    incoming.on('error', error => res.destroy(error));
    if (onValidated && incoming.statusCode === 200) {
      incoming.on('end', () => { if (!res.destroyed) onValidated(); });
      incoming.resume();
      return;
    }
    if (download && incoming.headers['content-disposition']) {
      res.set('Content-Disposition', incoming.headers['content-disposition']);
    }
    if (sortEntries && incoming.statusCode === 200) {
      const chunks = [];
      incoming.on('data', chunk => chunks.push(chunk));
      incoming.on('end', () => {
        if (res.destroyed) return;
        try {
          const { entries } = JSON.parse(Buffer.concat(chunks));
          entries.sort(require('./lib/explorer').compareEntries);
          res.json({ entries });
        } catch {
          res.status(503).json({ error: 'Invalid Rust folder listing' });
        }
      });
      return;
    }
    res.status(incoming.statusCode);
    for (const header of ['content-type', 'content-length', 'cache-control']) {
      if (incoming.headers[header] !== undefined) res.set(header, incoming.headers[header]);
    }
    incoming.pipe(res);
  });
  upstream.on('error', error => {
    if (res.destroyed) return;
    if (res.headersSent) res.destroy(error);
    else res.status(503).json({ error: 'Rust file service is unavailable' });
  });
  req.once('aborted', () => upstream.destroy());
  res.once('close', () => upstream.destroy());
  if (req.method === 'PUT') req.pipe(upstream);
  else upstream.end(payload);
}

function forwardRustUpload(req, res, root, name, port, relative) {
  if (!validName(name)) return res.status(400).json({ error: 'Invalid file name' });
  const route = relative === undefined ? '/internal/files/' : '/internal/explorer/';
  const suffix = relative ? '/' + encodeURIComponent(relative) : '';
  return forwardRust(req, res, root, port, route + encodeURIComponent(name) + suffix);
}

function forwardRustFolders(req, res, root, port, directory, name) {
  const route = '/internal/folders' + (directory ? '/' + encodeURIComponent(directory) : '');
  if (req.method === 'GET' || req.method === 'HEAD') {
    return forwardRust(req, res, root, port, route, { sortEntries: req.method === 'GET' });
  }
  if (!validName(name)) return res.status(400).json({ error: 'Invalid folder name' });
  const payload = Buffer.from(JSON.stringify({ name }));
  return forwardRust(req, res, root, port, route, { payload });
}

function forwardRustDownload(req, res, root, port, selection, onValidated) {
  const payload = Buffer.from(JSON.stringify(selection));
  return forwardRust(req, res, root, port, '/internal/download', { payload, download: true, method: 'POST', onValidated });
}

function checkOrigin(req, res, next) {
  if (req.headers.origin) {
    try {
      if (new URL(req.headers.origin).host !== req.headers.host) {
        return res.status(403).json({ error: 'Origin not allowed' });
      }
    } catch {
      return res.status(403).json({ error: 'Invalid origin' });
    }
  }
  next();
}

function createServer({ watchDir = process.env.WATCH_DIR || getPaths().files,
  stateDir = process.env.AIRDROP_STATE_DIR || getPaths().pushState, sendNotification = (sub, data) => webpush.sendNotification(sub, data),
  rustUploadPort = process.env.AIRDROP_RUST_UPLOAD_PORT, readSnapshot, initialSnapshot, subscriptionCommand, watch = true, stableMs = 1600, logger = console, maintenanceRoot = process.env.AIRDROP_HOME || path.dirname(watchDir) } = {}) {
  if (rustUploadPort && (!/^\d{1,5}$/.test(rustUploadPort) || Number(rustUploadPort) < 1 || Number(rustUploadPort) > 65535)) {
    throw new Error('AIRDROP_RUST_UPLOAD_PORT must be a valid local TCP port');
  }
  fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 });
  const subsFile = path.join(stateDir, 'subscriptions.json');
  const seenFile = path.join(stateDir, 'seen-files.json');
  const savedSubscriptions = subscriptionCommand ? [] : loadJSON(subsFile, []);
  let subscriptions = Array.isArray(savedSubscriptions) ? savedSubscriptions.filter(validSubscription) : [];
  let queue = Promise.resolve();
  function subscribe(sub) {
    if (subscriptionCommand) return subscriptionCommand({ action: 'upsert', subscription: sub });
    const index = subscriptions.findIndex(s => s.endpoint === sub.endpoint);
    if (index < 0) subscriptions.push(sub); else subscriptions[index] = sub;
    saveJSON(subsFile, subscriptions);
  }
  function notifyAll(payload) {
    queue = queue.then(async () => {
      const records = subscriptionCommand
        ? await subscriptionCommand({ action: 'list' })
        : subscriptions.map(value => ({ value }));
      for (const { value: sub, generation } of records) {
        try { await sendNotification(sub, JSON.stringify(payload), generation); }
        catch (error) {
          if ([404, 410].includes(error.statusCode)) {
            // A subscription refreshed during the request must not be discarded.
            if (subscriptionCommand) {
              await subscriptionCommand({ action: 'expire', generation });
            } else {
              subscriptions = subscriptions.filter(current => current !== sub);
              saveJSON(subsFile, subscriptions);
            }
          } else logger.warn('Temporary push failure:', error.statusCode || error.message);
        }
      }
    }).catch(error => logger.error('Push dispatch failed:', error.message));
    return queue;
  }
  let scanning, closed = false;
  const pending = new Map();
  function snapshot() {
    const files = Object.create(null);
    if (!fs.existsSync(watchDir)) return files;
    function walk(directory, prefix = '') {
      const fd = fs.openSync(directory, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW);
      try {
        const anchored = `/proc/self/fd/${fd}`;
        for (const entry of fs.readdirSync(anchored, { withFileTypes: true })) {
          if (!validName(entry.name) || entry.isSymbolicLink()) continue;
          const relative = prefix ? prefix + '/' + entry.name : entry.name;
          try {
            const target = anchored + '/' + entry.name;
            const stat = fs.lstatSync(target);
            if (stat.isSymbolicLink()) continue;
            if (stat.isDirectory()) walk(target, relative);
            else if (stat.isFile()) files[relative] = { size: stat.size, mtimeMs: stat.mtimeMs, ctimeMs: stat.ctimeMs };
          } catch (error) { if (!['ENOENT', 'ELOOP', 'ENOTDIR'].includes(error.code)) logger.warn('File scan failed:', error.message); }
        }
      } finally { fs.closeSync(fd); }
    }
    walk(watchDir);
    return files;
  }
  // Baseline each startup: existing files do not generate a notification storm.
  const seen = Object.assign(Object.create(null), initialSnapshot ?? snapshot());
  saveJSON(seenFile, seen);
  function applySnapshot(current, now) {
    let changed = false;
    for (const name of Object.keys(seen)) {
      if (!Object.hasOwn(current, name)) { delete seen[name]; pending.delete(name); changed = true; }
    }
    for (const name of pending.keys()) if (!Object.hasOwn(current, name)) pending.delete(name);
    for (const [name, signature] of Object.entries(current)) {
      const value = JSON.stringify(signature);
      if (JSON.stringify(seen[name]) === value) { pending.delete(name); continue; }
      const candidate = pending.get(name);
      if (!candidate || candidate.value !== value) { pending.set(name, { value, since: now }); continue; }
      if (now - candidate.since < stableMs) continue;
      seen[name] = signature;
      pending.delete(name);
      changed = true;
      notifyAll({ title: 'New file received', body: name, fileName: name, size: signature.size });
    }
    if (changed) saveJSON(seenFile, seen);
  }
  function scan(now = Date.now()) {
    if (closed) return;
    if (!readSnapshot) return applySnapshot(snapshot(), now);
    if (!scanning) {
      scanning = readSnapshot().then(current => {
        if (!closed) applySnapshot(current, now);
      }).finally(() => { scanning = null; });
    }
    return scanning;
  }
  const scanError = error => logger.error('File scan failed:', error.message);
  const timer = watch ? setInterval(() => {
    try { scan()?.catch(scanError); } catch (error) { scanError(error); }
  }, 800) : null;
  const app = express();
  app.disable('x-powered-by');
  app.locals.maintenanceRoot = maintenanceRoot;
  if (rustUploadPort) {
    app.locals.rustClipboard = (req, res, next) => checkOrigin(req, res, () => {
      forwardRust(req, res, watchDir, Number(rustUploadPort), '/internal/clipboard').catch(next);
    });
  }
  // Browser callers go through the same origin.
  app.use(checkOrigin);
  app.use(async (req, res, next) => {
    if (['GET', 'HEAD'].includes(req.method)) return next();
    try {
      const release = await require('./lib/maintenance').acquire(maintenanceRoot);
      res.once('close', release); res.once('finish', release); next();
    } catch (error) { next(error); }
  });
  app.use('/explorer', require('./lib/explorer-api').router(watchDir, {
    upload: rustUploadPort && ((req, res, directory, name) =>
      forwardRustUpload(req, res, watchDir, name, Number(rustUploadPort), directory)),
    folders: rustUploadPort && ((req, res, directory, name) =>
      forwardRustFolders(req, res, watchDir, Number(rustUploadPort), directory, name)),
    download: rustUploadPort && ((req, res, paths, onValidated) =>
      forwardRustDownload(req, res, watchDir, Number(rustUploadPort), { paths, validateOnly: !!onValidated }, onValidated)),
    move: rustUploadPort && ((req, res, directory, paths) =>
      forwardRust(req, res, watchDir, Number(rustUploadPort), '/internal/move', {
        payload: Buffer.from(JSON.stringify({ directory, paths }))
      })),
    copy: rustUploadPort && ((req, res, directory, paths, name) =>
      forwardRust(req, res, watchDir, Number(rustUploadPort), '/internal/copy', {
        payload: Buffer.from(JSON.stringify({ directory, paths, name }))
      })),
    trash: rustUploadPort && ((req, res, command) =>
      forwardRust(req, res, watchDir, Number(rustUploadPort), '/internal/trash', {
        method: 'POST', payload: Buffer.from(JSON.stringify(command))
      }))
  }));
  app.get('/version', (req, res) => res.json({ version: require('./package.json').version }));
  app.get('/vapid-public-key', (req, res) => res.send(process.env.VAPID_PUBLIC_KEY || ''));
  app.get('/health', async (req, res) => {
    try {
      await rootDirectory(watchDir);
      await fs.promises.access(watchDir, fs.constants.R_OK | fs.constants.W_OK);
      res.json({ push: true, share: true });
    } catch { res.status(503).json({ push: true, share: false }); }
  });
  app.post('/subscribe', express.json({ limit: '16kb' }), async (req, res, next) => {
    if (!subscriptionCommand && !validSubscription(req.body)) {
      return res.status(400).json({ error: 'Invalid push subscription' });
    }
    try {
      await subscribe(req.body);
      res.status(201).json({ ok: true });
    } catch (error) {
      if (error.status === 400) return res.status(400).json({ error: 'Invalid push subscription' });
      next(error);
    }
  });
  app.put('/files/:name', async (req, res, next) => {
    try {
      const name = req.params.name;
      if (!validName(name)) return res.status(400).json({ error: 'Invalid file name' });
      if (rustUploadPort) return await forwardRustUpload(req, res, watchDir, name, Number(rustUploadPort));
      res.status(201).json(await publishStream(watchDir, name, req));
    }
    catch (error) { next(error); }
  });
  app.post('/archive', express.json({ limit: '64kb' }), express.urlencoded({ extended: false, limit: '64kb' }), async (req, res, next) => {
    const handles = [];
    let archive;
    const streams = [];
    try {
      const names = req.is('application/x-www-form-urlencoded') ? JSON.parse(req.body?.files || 'null') : req.body?.files;
      if (!Array.isArray(names) || !names.length || names.length > 1000 || !names.every(validName) || new Set(names).size !== names.length) {
        throw Object.assign(new Error('Select 1–1000 unique, shareable files'), { status: 400 });
      }
      if (rustUploadPort) return await forwardRustDownload(req, res, watchDir, Number(rustUploadPort), {
        paths: names, archiveName: archiveName(), validateOnly: req.body.validateOnly === true
      });
      for (const name of names) handles.push(await openSharedFile(watchDir, name));
      if (req.body.validateOnly === true) return res.json({ ok: true });
      archive = archiver('zip', { store: true });
      archive.on('error', error => res.destroy(error));
      archive.on('warning', error => res.destroy(error));
      res.setHeader('Content-Type', 'application/zip');
      res.setHeader('Content-Disposition', `attachment; filename="${archiveName()}"`);
      const completed = new Promise((resolve, reject) => {
        res.on('finish', resolve);
        res.on('close', resolve);
        res.on('error', reject);
      });
      res.on('close', () => archive.abort());
      archive.pipe(res);
      handles.forEach((handle, i) => {
        const stream = handle.createReadStream({ autoClose: false });
        stream.on('error', error => res.destroy(error));
        streams.push(stream);
        archive.append(stream, { name: names[i] });
      });
      archive.finalize().catch(error => res.destroy(error));
      await completed;
    } catch (error) {
      if (res.headersSent) res.destroy(error); else next(error);
    } finally {
      if (archive) archive.abort();
      streams.forEach(stream => stream.destroy());
      await Promise.all(handles.map(handle => handle.close().catch(() => {})));
    }
  });
  app.use((error, req, res, next) => {
    if (res.headersSent || res.destroyed) return;
    const status = error.status || (error instanceof SyntaxError ? 400 : error.code === 'ENOSPC' ? 507 : 500);
    if (status >= 500) logger.error(error.message);
    res.status(status).json({ error: status >= 500 ? 'File operation failed' : error.message });
  });
  return { app, scan, notifyAll, subscribe, close: () => { closed = true; clearInterval(timer); },
    getSubscriptions: () => subscriptionCommand
      ? subscriptionCommand({ action: 'list' }).then(records => records.map(record => record.value))
      : [...subscriptions], idle: () => queue };
}
function startRustHttp(binary, directory, stateDir) {
  const child = spawn(binary, [directory, '0', '--managed', stateDir], { stdio: ['pipe', 'pipe', 'inherit'], detached: true });
  child.stdin.on('error', () => {});
  return new Promise((resolve, reject) => {
    let output = '', ready = false;
    const fail = error => {
      clearTimeout(deadline);
      if (!ready) { child.stdin.destroy(); child.kill(); reject(error); }
    };
    const deadline = setTimeout(() => fail(Error('Rust file service did not become ready')), 5000);
    child.once('error', fail);
    child.once('exit', code => fail(Error('Rust file service exited during startup (' + code + ')')));
    child.stdout.on('data', chunk => {
      if (ready) return;
      output += chunk.toString('utf8');
      if (output.length > 256) return fail(Error('Invalid Rust file service startup response'));
      if (!output.includes('\n')) return;
      const match = /^Listening on http:\/\/127\.0\.0\.1:(\d{1,5})\r?\n$/.exec(output);
      if (!match || !Number(match[1]) || Number(match[1]) > 65535) return fail(Error('Invalid Rust file service startup response'));
      ready = true;
      clearTimeout(deadline);
      resolve({ child, port: match[1] });
    });
  });
}

async function main() {
  if (!process.env.VAPID_PUBLIC_KEY || !process.env.VAPID_PRIVATE_KEY) {
    throw Error('VAPID_PUBLIC_KEY and VAPID_PRIVATE_KEY are required. See .env.example.');
  }
  const binary = process.env.AIRDROP_RUST_HTTP_BIN;
  if (!binary) webpush.setVapidDetails(process.env.VAPID_CONTACT_EMAIL || 'mailto:example@example.com', process.env.VAPID_PUBLIC_KEY, process.env.VAPID_PRIVATE_KEY);
  if (binary && process.env.AIRDROP_RUST_UPLOAD_PORT) {
    throw Error('Choose either the managed Rust binary or an external Rust port.');
  }
  const watchDir = process.env.WATCH_DIR || getPaths().files;
  const stateDir = process.env.AIRDROP_STATE_DIR || getPaths().pushState;
  let rust, service;
  try {
    if (binary) {
      await fs.promises.mkdir(watchDir, { recursive: true });
      await fs.promises.mkdir(stateDir, { recursive: true, mode: 0o700 });
      rust = await startRustHttp(binary, watchDir, stateDir);
    }
    const readSnapshot = rust && (() => rustJson(watchDir, rust.port, '/internal/snapshot'));
    const subscriptionCommand = rust && (command => rustJson(watchDir, rust.port, '/internal/subscriptions', command));
    const sendNotification = rust && (async (_subscription, payload, generation) => {
      try {
        await rustJson(watchDir, rust.port, '/internal/push', { generation, payload });
      } catch (error) {
        error.statusCode = error.status;
        throw error;
      }
    });
    const initialSnapshot = readSnapshot && await readSnapshot();
    service = createServer({ watchDir, stateDir, rustUploadPort: rust?.port, readSnapshot, initialSnapshot, subscriptionCommand, sendNotification });
    const { createGateway } = require('./lib/gateway');
    const gateway = createGateway({ api: service.app, uiDir: process.env.AIRDROP_UI_DIR || getPaths().ui });
    const server = gateway.listen(process.env.PORT || 6001, '127.0.0.1', () => console.log('Airdrop API listening on localhost'));
    let stopping = false;
    function shutdown() {
      if (stopping) return;
      stopping = true;
      service.close();
      server.close(() => rust?.child.stdin.end());
    }
    server.once('error', error => {
      console.error(error.message);
      process.exitCode = 1;
      shutdown();
    });
    rust?.child.once('exit', () => {
      if (!stopping) {
        console.error('Rust file service stopped unexpectedly');
        process.exitCode = 1;
        shutdown();
      }
    });
    process.on('SIGTERM', shutdown);
    process.on('SIGINT', shutdown);
  } catch (error) {
    service?.close();
    rust?.child.stdin.end();
    throw error;
  }
}

if (require.main === module) main().catch(error => { console.error(error.message); process.exitCode = 1; });
module.exports = { createServer, validSubscription };
