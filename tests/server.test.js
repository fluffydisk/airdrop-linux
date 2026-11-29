'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const http = require('node:http');
const { Readable } = require('node:stream');
const JSZip = require('jszip');
const { createServer, validSubscription } = require('../push-server');
const { publishStream } = require('../lib/files');
const { sendFiles } = require('../lib/transfer');
const { createZip, MAX_ZIP_BYTES } = require('../ui/zip');
const sub = endpoint => ({ endpoint: `https://push.example/${endpoint}`, keys: { p256dh: Buffer.alloc(65, 4).toString('base64url'), auth: Buffer.alloc(16, 2).toString('base64url') } });
async function fixture(t, options = {}) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-test-'));
  const share = path.join(root, 'share'); await fs.mkdir(share);
  const service = createServer({ watchDir: share, stateDir: root, watch: false, logger: { warn() {}, error() {} }, ...options });
  const server = service.app.listen(0, '127.0.0.1');
  await new Promise(resolve => server.once('listening', resolve));
  const url = `http://127.0.0.1:${server.address().port}`;
  t.after(async () => { service.close(); server.closeAllConnections(); await new Promise(resolve => server.close(resolve)); await fs.rm(root, { recursive: true, force: true }); });
  const request = (route, body) => fetch(url + route, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  return { root, share, service, url, request };
}
test('raw upload publishes complete bytes and concurrent conflicts never overwrite', async t => {
  const { share, url } = await fixture(t);
  const names = await Promise.all(['first', 'second'].map(async value => {
    const response = await fetch(url + '/files/' + encodeURIComponent('ü,a.json'), { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: value });
    assert.equal(response.status, 201); return (await response.json()).name;
  }));
  assert.equal(new Set(names).size, 2);
  assert.deepEqual(new Set(await Promise.all(names.map(name => fs.readFile(path.join(share, name), 'utf8')))), new Set(['first', 'second']));
  assert.deepEqual((await fs.readdir(share)).sort(), names.sort());
});
test('unsafe paths, hidden files and archive symlinks are rejected', async t => {
  const { root, share, url, request } = await fixture(t);
  await fs.writeFile(path.join(root, 'secret'), 'private');
  await fs.symlink(path.join(root, 'secret'), path.join(share, 'link'));
  for (const name of ['../secret', '.clipboard.txt', 'ui', 'a/b', 'a\\b']) {
    const response = await fetch(url + '/files/' + encodeURIComponent(name), { method: 'PUT', body: 'bad' });
    assert.ok([400, 404].includes(response.status), name);
    assert.equal((await request('/archive', { files: [name] })).status, 400);
  }
  assert.equal((await request('/archive', { files: ['link'] })).status, 400);
  assert.equal(await fs.readFile(path.join(root, 'secret'), 'utf8'), 'private');
});
test('streamed ZIP, form download, preflight and missing file validation', async t => {
  const { share, request, url } = await fixture(t);
  const files = ['ü,a.txt', 'two.txt'];
  for (const name of files) await fs.writeFile(path.join(share, name), name);
  const response = await request('/archive', { files });
  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-disposition'), /airdrop-\d{8}-\d{6}\.zip/);
  const zip = await JSZip.loadAsync(Buffer.from(await response.arrayBuffer()));
  for (const name of files) assert.equal(await zip.file(name).async('string'), name);
  assert.deepEqual(await (await request('/archive', { files, validateOnly: true })).json(), { ok: true });
  const form = await fetch(url + '/archive', { method: 'POST', body: new URLSearchParams({ files: JSON.stringify(files) }) });
  assert.equal(form.status, 200); await form.arrayBuffer();
  for (const names of [[], ['two.txt', 'two.txt']]) assert.equal((await request('/archive', { files: names })).status, 400);
  const missing = await request('/archive', { files: ['two.txt', 'gone.txt'] });
  assert.equal(missing.status, 404); assert.match(missing.headers.get('content-type'), /json/);
});
test('failed and aborted writes clean staging and never publish', async t => {
  const { share, url } = await fixture(t);
  async function* broken() { yield 'half'; throw new Error('connection lost'); }
  await assert.rejects(publishStream(share, 'broken.txt', Readable.from(broken())));
  assert.deepEqual(await fs.readdir(share), []);
  const waitForFiles = async predicate => {
    const deadline = Date.now() + 5000;
    do {
      if (predicate(await fs.readdir(share))) return;
      await new Promise(resolve => setTimeout(resolve, 10));
    } while (Date.now() < deadline);
    assert.fail('Timed out waiting for upload staging state');
  };
  const req = http.request(url + '/files/aborted.txt', { method: 'PUT', headers: { 'Content-Length': 100000 } });
  const closed = new Promise(resolve => req.once('close', resolve));
  req.on('error', () => {});
  t.after(() => req.destroy());
  req.write('half');
  // Observe a real partial upload before disconnecting, then wait for the
  // server's asynchronous cleanup rather than assuming it finishes in 60 ms.
  await waitForFiles(entries => entries.some(name => name.startsWith('.airdrop-')));
  req.destroy();
  await closed;
  await waitForFiles(entries => entries.length === 0);
  assert.deepEqual(await fs.readdir(share), []);
});
test('health and cross-origin writes', async t => {
  const { url, share } = await fixture(t);
  assert.deepEqual(await (await fetch(url + '/health')).json(), { push: true, share: true });
  assert.equal((await fetch(url + '/files/test.txt', { method: 'PUT', headers: { Origin: 'https://other.example' }, body: 'x' })).status, 403);
  await fs.rm(share, { recursive: true });
  assert.equal((await fetch(url + '/health')).status, 503);
});
test('push validates subscriptions, preserves temporary failures, removes only expired', async t => {
  const { request, service } = await fixture(t, { sendNotification: async current => { throw { statusCode: current.endpoint.endsWith('gone') ? 410 : 503 }; } });
  assert.equal(validSubscription({ endpoint: 'http://bad' }), false);
  assert.equal((await request('/subscribe', { endpoint: 'bad' })).status, 400);
  for (const name of ['temporary', 'gone']) assert.equal((await request('/subscribe', sub(name))).status, 201);
  await service.notifyAll({ fileName: 'a' });
  assert.deepEqual(service.getSubscriptions().map(s => s.endpoint), [sub('temporary').endpoint]);
});
test('subscription added/refreshed during dispatch survives and dispatches serialize', async t => {
  let release; let calls = 0;
  const gate = new Promise(resolve => { release = resolve; });
  const { service } = await fixture(t, { sendNotification: async () => { if (++calls === 1) { await gate; throw { statusCode: 404 }; } } });
  service.subscribe(sub('first'));
  const first = service.notifyAll({ fileName: 'a' });
  await new Promise(resolve => setImmediate(resolve));
  service.subscribe(sub('first')); service.subscribe(sub('new'));
  const second = service.notifyAll({ fileName: 'b' });
  release(); await Promise.all([first, second]);
  assert.equal(service.getSubscriptions().length, 2); assert.equal(calls, 3);
});
test('scan waits for stable signatures, detects modifications and delete/recreate', async t => {
  const delivered = [];
  const { share, service } = await fixture(t, { stableMs: 100, sendNotification: async (s, data) => delivered.push(JSON.parse(data)) });
  service.subscribe(sub('device'));
  const file = path.join(share, '__proto__');
  await fs.writeFile(file, 'a'); service.scan(0); service.scan(50); assert.equal(delivered.length, 0);
  await fs.writeFile(file, 'longer'); service.scan(60); service.scan(159); assert.equal(delivered.length, 0);
  service.scan(160); await service.idle(); assert.equal(delivered.length, 1); assert.equal(delivered[0].size, 6);
  await fs.rm(file); service.scan(170); await fs.writeFile(file, 'a'); service.scan(180); service.scan(280);
  await service.idle(); assert.equal(delivered.length, 2);
});
test('JSZip duplicate names, empty selection and 100 MiB boundary', async () => {
  const archive = await createZip([{ name: 'a.txt', size: 1, data: 'a' }, { name: 'a.txt', size: 1, data: 'b' }, { name: 'a (1).txt', size: 1, data: 'c' }], 'nodebuffer');
  const zip = await JSZip.loadAsync(archive.data);
  assert.deepEqual(Object.keys(zip.files), ['a.txt', 'a (1).txt', 'a (1) (1).txt']);
  assert.equal(await zip.file('a (1).txt').async('string'), 'b');
  await assert.rejects(createZip([]), /Select/);
  await assert.rejects(createZip([{ name: 'big', size: MAX_ZIP_BYTES + 1 }]), /100 MiB/);
  // Advertised size exactly at the threshold is accepted before ZIP generation.
  assert.ok((await createZip([{ name: 'boundary', size: MAX_ZIP_BYTES, data: 'x' }], 'nodebuffer')).data.length);
});
test('local multi-file transfer, ZIP and symlink rejection', async t => {
  const { root, share } = await fixture(t);
  const a = path.join(root, 'a.txt'); await fs.writeFile(a, 'payload');
  const results = await sendFiles(share, [a, a]);
  assert.deepEqual(results.map(r => r.name), ['a.txt', 'a (1).txt']);
  const zipped = await sendFiles(share, [a, a], true);
  const zip = await JSZip.loadAsync(await fs.readFile(path.join(share, zipped[0].name)));
  assert.equal(await zip.file('a (1).txt').async('string'), 'payload');
  const link = path.join(root, 'link'); await fs.symlink(a, link);
  assert.equal((await sendFiles(share, [link]))[0].ok, false);
  const big = path.join(root, 'big'); const handle = await fs.open(big, 'w'); await handle.truncate(MAX_ZIP_BYTES + 1); await handle.close();
  await assert.rejects(sendFiles(share, [big], true), /100 MiB/);
});

test('cancelled archive stream releases sources and subsequent downloads work', async t => {
  const { share, request } = await fixture(t);
  const file = await fs.open(path.join(share, 'large.bin'), 'w'); await file.truncate(16 * 1024 * 1024); await file.close();
  const response = await request('/archive', { files: ['large.bin'] });
  assert.equal(response.status, 200);
  await response.body.cancel();
  await fs.writeFile(path.join(share, 'next.txt'), 'next');
  const next = await request('/archive', { files: ['next.txt'] });
  assert.equal(next.status, 200);
  const archive = await JSZip.loadAsync(Buffer.from(await next.arrayBuffer()));
  assert.equal(await archive.file('next.txt').async('string'), 'next');
});

test('managed Rust gateway serves the core API, UI, legacy URLs and Web Push', {
  skip: !process.env.AIRDROP_TEST_RUST_HTTP, timeout: 10000
}, async t => {
  const { execFileSync, spawn } = require('node:child_process');
  const { createDecipheriv, createECDH, createPublicKey, hkdfSync, randomBytes, verify } = require('node:crypto');
  const { once } = require('node:events');
  const { createServer: createHttpsServer } = require('node:https');
  const { generateVAPIDKeys } = require('web-push');
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-web-push-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const share = path.join(root, 'share');
  await fs.mkdir(share);
  const ui = path.join(root, 'app-ui');
  await fs.mkdir(path.join(ui, 'vendor'), { recursive: true });
  await fs.writeFile(path.join(ui, 'index.html'), '<!doctype html><title>Airdrop</title>');
  await fs.writeFile(path.join(ui, 'vendor', 'app.js'), 'window.ready = true;');
  await fs.writeFile(path.join(ui, '.private'), 'private');
  await fs.symlink(path.join(ui, '.private'), path.join(ui, 'shortcut.txt'));
  const nested = path.join(share, 'Belgeler');
  await fs.mkdir(nested);
  await fs.writeFile(path.join(nested, 'mevcut.txt'), 'existing');
  await fs.writeFile(path.join(share, '.hidden'), 'hidden');
  await fs.symlink(root, path.join(share, 'shortcut'));
  const keyFile = path.join(root, 'key.pem');
  const certificate = path.join(root, 'certificate.pem');
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1', '-keyout', keyFile, '-out', certificate],
  { stdio: 'ignore' });
  const requests = [];
  let releaseRefresh;
  const refreshFinished = new Promise(resolve => { releaseRefresh = resolve; });
  t.after(() => releaseRefresh());
  const listener = createHttpsServer({ key: await fs.readFile(keyFile), cert: await fs.readFile(certificate) }, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    requests.push({ headers: req.headers, method: req.method, path: req.url, body: Buffer.concat(chunks) });
    if (req.url === '/renewed') await refreshFinished;
    const status = { '/renewed': 410, '/expired': 404, '/temporary': 503, '/success': 201 }[req.url];
    res.writeHead(status).end();
  }).listen(0, '127.0.0.1');
  t.after(() => {
    listener.closeAllConnections();
    return new Promise(resolve => listener.close(resolve));
  });
  await once(listener, 'listening');
  const origin = 'https://127.0.0.1:' + listener.address().port;

  const recipient = createECDH('prime256v1');
  const recipientKey = recipient.generateKeys();
  const auth = randomBytes(16);
  const subscription = name => ({
    endpoint: origin + '/' + name,
    keys: { p256dh: recipientKey.toString('base64url'), auth: auth.toString('base64url') }
  });
  const renewed = { ...subscription('renewed'), expirationTime: 3600 };
  const storeFile = path.join(root, 'subscriptions.json');
  await fs.writeFile(storeFile, JSON.stringify([
    subscription('renewed'), subscription('expired'), subscription('temporary'), { endpoint: 'invalid' }
  ]));
  const legacyRequests = [];
  const legacyFiles = new Map();
  const fileServer = http.createServer(async (req, res) => {
    legacyRequests.push({ url: req.url, method: req.method, host: req.headers.host });
    if (req.method === 'PUT') {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      legacyFiles.set(req.url, Buffer.concat(chunks));
      res.writeHead(201).end();
    } else if (req.method === 'DELETE') {
      legacyFiles.delete(req.url);
      res.writeHead(204).end();
    } else {
      const value = legacyFiles.get(req.url);
      if (!value) {
        res.writeHead(404).end();
        return;
      }
      res.writeHead(200, { 'Content-Length': value.length, Connection: 'x-hop-only', 'x-hop-only': 'private' });
      res.end(value);
    }
  }).listen(0, '127.0.0.1');
  await once(fileServer, 'listening');
  t.after(() => {
    fileServer.closeAllConnections();
    return new Promise(resolve => fileServer.close(resolve));
  });
  const { publicKey, privateKey } = generateVAPIDKeys();
  const subject = 'mailto:push@example.com';
  const child = spawn(process.execPath, [path.resolve(__dirname, '../push-server.js')], {
    env: { ...process.env, VAPID_PUBLIC_KEY: publicKey, VAPID_PRIVATE_KEY: privateKey,
      VAPID_CONTACT_EMAIL: subject, SSL_CERT_FILE: certificate,
      AIRDROP_RUST_HTTP_BIN: process.env.AIRDROP_TEST_RUST_HTTP, AIRDROP_RUST_UPLOAD_PORT: '',
      WATCH_DIR: share, AIRDROP_STATE_DIR: root, AIRDROP_HOME: root, AIRDROP_UI_DIR: ui,
      AIRDROP_FILE_PORT: String(fileServer.address().port), PORT: '0' },
    stdio: ['ignore', 'pipe', 'inherit']
  });
  const exited = once(child, 'exit');
  t.after(async () => { child.kill(); await exited; });
  const port = await Promise.race([
    (async () => {
      for await (const line of require('node:readline').createInterface({ input: child.stdout })) {
        const match = /^Airdrop API listening on localhost:(\d+)$/.exec(line);
        if (match) return match[1];
      }
      throw Error('Managed gateway did not report its port');
    })(),
    exited.then(() => { throw Error('Managed gateway exited early'); })
  ]);
  const base = `http://127.0.0.1:${port}`;
  const redirect = await fetch(base + '/ui?lang=tr', { redirect: 'manual' });
  assert.equal(redirect.status, 301);
  assert.equal(redirect.headers.get('location'), '/ui/?lang=tr');
  const index = await fetch(base + '/ui/');
  assert.equal(index.status, 200);
  assert.match(index.headers.get('content-type'), /^text\/html/);
  assert.equal(index.headers.get('cache-control'), 'no-cache');
  assert.equal(await index.text(), '<!doctype html><title>Airdrop</title>');

  const scriptUrl = base + '/ui/vendor/app.js';
  const head = await fetch(scriptUrl, { method: 'HEAD' });
  assert.equal(head.status, 200);
  assert.match(head.headers.get('content-type'), /javascript/);
  assert.equal(head.headers.get('content-length'), '20');
  assert.equal(await head.text(), '');
  const modified = head.headers.get('last-modified');
  const etag = head.headers.get('etag');
  assert.ok(modified && etag);
  for (const headers of [{ 'if-modified-since': modified }, { 'if-none-match': etag }]) {
    const unchanged = await fetch(scriptUrl, { headers });
    assert.equal(unchanged.status, 304);
    assert.equal(unchanged.headers.get('etag'), etag);
  }
  const range = await fetch(scriptUrl, { headers: { range: 'bytes=0-5' } });
  assert.equal(range.status, 206);
  assert.equal(range.headers.get('content-range'), 'bytes 0-5/20');
  assert.equal(await range.text(), 'window');
  const freshRange = await fetch(scriptUrl, { headers: { range: 'bytes=0-5', 'if-range': modified } });
  assert.equal(freshRange.status, 206);
  assert.equal(await freshRange.text(), 'window');
  const staleRange = await fetch(scriptUrl, { headers: { range: 'bytes=0-5', 'if-range': '"old"' } });
  assert.equal(staleRange.status, 200);
  assert.equal(await staleRange.text(), 'window.ready = true;');
  assert.equal((await fetch(scriptUrl, { headers: { 'if-match': '"old"' } })).status, 412);
  for (const [name, status] of [['.private', 403], ['%2Eprivate', 403], ['shortcut.txt', 404], ['missing.txt', 404]]) {
    assert.equal((await fetch(base + '/ui/' + name)).status, status);
  }
  const write = await fetch(base + '/ui/index.html', { method: 'PUT', body: 'overwrite' });
  assert.equal(write.status, 405);
  assert.equal(write.headers.get('allow'), 'GET, HEAD');
  assert.equal(await fs.readFile(path.join(ui, 'index.html'), 'utf8'), '<!doctype html><title>Airdrop</title>');

  const legacyPath = '/Belgeler/%C3%BC.txt?download=1';
  const legacyUrl = base + legacyPath;
  const legacyBytes = Buffer.from([0, 128, 255, 2]);
  const stream = Readable.from([legacyBytes.subarray(0, 2), legacyBytes.subarray(2)]);
  const upload = await fetch(legacyUrl, { method: 'PUT', body: stream, duplex: 'half' });
  assert.equal(upload.status, 201);
  const downloaded = await fetch(legacyUrl);
  assert.equal(downloaded.status, 200);
  assert.equal(downloaded.headers.get('x-hop-only'), null);
  assert.deepEqual(Buffer.from(await downloaded.arrayBuffer()), legacyBytes);
  const legacyHead = await fetch(legacyUrl, { method: 'HEAD' });
  assert.equal(legacyHead.headers.get('content-length'), String(legacyBytes.length));
  assert.equal(await legacyHead.text(), '');
  assert.equal((await fetch(legacyUrl, { method: 'DELETE' })).status, 204);
  assert.equal((await fetch(legacyUrl)).status, 404);
  assert.deepEqual(legacyRequests.slice(0, 5).map(request => [request.method, request.url]),
    ['PUT', 'GET', 'HEAD', 'DELETE', 'GET'].map(method => [method, legacyPath]));
  assert.ok(legacyRequests.every(request => request.host === '127.0.0.1:' + fileServer.address().port));
  assert.equal((await fetch(base + '/.clipboard.txt', { method: 'PUT', body: 'pano' })).status, 201);
  assert.equal(await (await fetch(base + '/.clipboard.txt')).text(), 'pano');
  assert.equal((await fetch(base + '/.clipboard.txt', { method: 'PUT', headers: { Origin: 'https://other.invalid' }, body: 'bad' })).status, 403);
  assert.ok(legacyRequests.every(request => request.url !== '/.clipboard.txt'));
  await fs.writeFile(path.join(root, 'state', 'update-lock.json'), '{}');
  assert.equal((await fetch(legacyUrl, { method: 'PUT', body: legacyBytes })).status, 503);
  assert.equal(legacyRequests.length, 5);
  await fs.unlink(path.join(root, 'state', 'update-lock.json'));

  const api = base + '/push';
  const version = await fetch(api + '/version');
  assert.equal(version.status, 200);
  assert.deepEqual(await version.json(), { version: require('../package.json').version });
  const relay = { Host: 'workspace.example', Origin: 'https://workspace.example' };
  const relayHealth = headers => new Promise((resolve, reject) => {
    http.get(api + '/health', { headers }, incoming => {
      incoming.resume();
      resolve(incoming.statusCode);
    }).on('error', reject);
  });
  assert.equal(await relayHealth(relay), 200);
  assert.equal(await relayHealth({ ...relay, Origin: 'https://other.example' }), 403);
  const register = subscription => fetch(api + '/subscribe', {
    method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify(subscription)
  });
  const checkHealth = async (status, share) => {
    const health = await fetch(api + '/health');
    assert.equal(health.status, status);
    assert.deepEqual(await health.json(), { push: true, share });
    assert.equal(health.headers.get('cache-control'), 'no-store');
  };
  await checkHealth(200, true);
  const publicKeyResponse = await fetch(api + '/vapid-public-key');
  assert.equal(publicKeyResponse.status, 200);
  assert.equal(await publicKeyResponse.text(), publicKey);
  const seenFile = path.join(root, 'seen-files.json');
  assert.deepEqual(Object.keys(JSON.parse(await fs.readFile(seenFile, 'utf8'))), ['Belgeler/mevcut.txt']);
  assert.equal((await register({ endpoint: 'http://example.com' })).status, 400);
  assert.equal((await register(subscription('success'))).status, 201);
  assert.equal(requests.length, 0);

  const fileName = 'Belgeler/yeni.txt';
  const contents = 'Merhaba, dosyan hazır';
  const size = Buffer.byteLength(contents);
  await fs.writeFile(path.join(share, fileName), contents);
  const until = async check => {
    const deadline = Date.now() + 5000;
    while (!(await check())) {
      assert.ok(Date.now() < deadline, 'Timed out waiting for managed Rust notification');
      await new Promise(resolve => setTimeout(resolve, 20));
    }
  };
  try {
    await until(() => requests.length > 0);
    assert.equal((await register(renewed)).status, 201);
  } finally {
    releaseRefresh();
  }
  await until(() => requests.length >= 4);
  assert.deepEqual(requests.map(r => r.path), ['/renewed', '/expired', '/temporary', '/success']);
  const { headers, method, body } = requests[3];
  assert.equal(method, 'POST');
  assert.equal(headers.ttl, '2419200');
  assert.equal(headers['content-encoding'], 'aes128gcm');
  const [, jwt, vapidKey] = /^vapid t=([^,]+), k=(.+)$/.exec(headers.authorization);
  assert.equal(vapidKey, publicKey);
  const [jwtHeader, claims, signature] = jwt.split('.');
  const { aud, sub } = JSON.parse(Buffer.from(claims, 'base64url'));
  assert.equal(aud, origin);
  assert.equal(sub, subject);
  const point = Buffer.from(publicKey, 'base64url');
  const verification = createPublicKey({ format: 'jwk', key: { kty: 'EC', crv: 'P-256',
    x: point.subarray(1, 33).toString('base64url'), y: point.subarray(33).toString('base64url') } });
  assert.ok(verify('sha256', Buffer.from(jwtHeader + '.' + claims), {
    key: verification, dsaEncoding: 'ieee-p1363'
  }, Buffer.from(signature, 'base64url')));

  const salt = body.subarray(0, 16);
  const senderKey = body.subarray(21, 21 + body[20]);
  const record = body.subarray(21 + senderKey.length);
  const keyInfo = Buffer.concat([Buffer.from('WebPush: info\0'), recipientKey, senderKey]);
  const ikm = hkdfSync('sha256', recipient.computeSecret(senderKey), auth, keyInfo, 32);
  const key = hkdfSync('sha256', ikm, salt, Buffer.from('Content-Encoding: aes128gcm\0'), 16);
  const nonce = hkdfSync('sha256', ikm, salt, Buffer.from('Content-Encoding: nonce\0'), 12);
  const decipher = createDecipheriv('aes-128-gcm', key, nonce);
  decipher.setAuthTag(record.subarray(-16));
  const decrypted = Buffer.concat([decipher.update(record.subarray(0, -16)), decipher.final()]);
  const marker = decrypted.lastIndexOf(2);
  assert.deepEqual(JSON.parse(decrypted.subarray(0, marker)), {
    title: 'New file received', body: fileName, fileName, size
  });
  assert.ok(decrypted.subarray(marker + 1).every(byte => byte === 0));

  assert.deepEqual(JSON.parse(await fs.readFile(storeFile, 'utf8')), [renewed, subscription('temporary'), subscription('success')]);
  assert.equal((await fs.stat(storeFile)).mode & 0o777, 0o600);

  const movedShare = path.join(root, 'moved-share');
  await fs.rename(share, movedShare);
  try {
    await checkHealth(503, false);
    await fs.mkdir(share);
    await checkHealth(503, false);
    await fs.rmdir(share);
    await fs.symlink(movedShare, share);
    await checkHealth(503, false);
  } finally {
    await fs.rm(share, { recursive: true, force: true });
    await fs.rename(movedShare, share);
  }
  fileServer.closeAllConnections();
  await new Promise(resolve => fileServer.close(resolve));
  const down = await fetch(legacyUrl);
  assert.equal(down.status, 503);
  assert.deepEqual(await down.json(), { error: 'Shared files are temporarily unavailable' });
  await checkHealth(200, true);

  const { gzipSync, deflateSync } = require('node:zlib');
  const file = 'arşiv,not.txt';
  const uploadUrl = api + '/files/' + encodeURIComponent(file);
  const data = Buffer.from([0, 128, 255]);
  const created = await fetch(uploadUrl, { method: 'PUT', body: data });
  assert.equal(created.status, 201);
  assert.deepEqual(await created.json(), { name: file, size: data.length });
  const listing = await fetch(api + '/explorer/');
  assert.equal(listing.status, 200);
  assert.ok((await listing.json()).entries.some(entry => entry.name === file));
  assert.equal((await fetch(api + '/files/bad%ZZ', { method: 'PUT', body: data })).status, 400);
  const archive = (body, headers) => fetch(api + '/archive', { method: 'POST', body, headers });
  const jsonHeaders = { 'Content-Type': 'application/json; charset=UTF-8' };
  const selection = JSON.stringify({ files: [file] });
  const preflight = JSON.stringify({ files: [file], validateOnly: true });
  const verifyArchive = async response => {
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-disposition'), /^attachment; filename="airdrop-\d{8}-\d{6}\.zip"$/);
    const zip = await JSZip.loadAsync(await response.arrayBuffer());
    assert.deepEqual(await zip.file(file).async('nodebuffer'), data);
  };
  await verifyArchive(await archive(selection, jsonHeaders));
  await verifyArchive(await archive(new URLSearchParams({ files: JSON.stringify([file]) })));
  await verifyArchive(await archive(deflateSync(selection), { ...jsonHeaders, 'Content-Encoding': 'deflate' }));
  assert.deepEqual(await (await archive(gzipSync(preflight), { ...jsonHeaders, 'Content-Encoding': 'gzip' })).json(), { ok: true });
  assert.equal((await archive('invalid gzip', { ...jsonHeaders, 'Content-Encoding': 'gzip' })).status, 400);
  assert.equal((await archive(gzipSync(' '.repeat(65537)), { ...jsonHeaders, 'Content-Encoding': 'gzip' })).status, 413);
  assert.equal((await archive(selection, { ...jsonHeaders, 'Content-Encoding': 'br' })).status, 415);
  for (const names of [[], [file, file], ['../outside']]) {
    assert.equal((await archive(JSON.stringify({ files: names }), jsonHeaders)).status, 400);
  }
  assert.equal((await archive(JSON.stringify({ files: ['missing.txt'] }), jsonHeaders)).status, 404);
  assert.equal((await fetch(uploadUrl, { method: 'PUT', headers: { Origin: 'https://other.example' }, body: data })).status, 403);
  await fs.writeFile(path.join(root, 'state', 'update-lock.json'), '{}');
  try {
    assert.equal((await fetch(uploadUrl, { method: 'PUT', body: data })).status, 503);
    assert.equal((await archive(selection, jsonHeaders)).status, 503);
    assert.equal((await register(subscription('during-update'))).status, 503);
  } finally {
    await fs.unlink(path.join(root, 'state', 'update-lock.json'));
  }
});

test('Rust source server owns dufs startup, normal shutdown and failure handling', {
  skip: !process.env.AIRDROP_TEST_RUST_HTTP,
  timeout: 15000
}, async t => {
  const { spawn, spawnSync } = require('node:child_process');
  const { once } = require('node:events');
  const { createInterface } = require('node:readline');
  const { generateVAPIDKeys } = require('web-push');
  if (spawnSync('dufs', ['--version'], { stdio: 'ignore' }).status !== 0) {
    return t.skip('dufs is not installed');
  }
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-source-runtime-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const share = path.join(root, 'files');
  const pidFile = path.join(root, 'dufs.pid');
  const launcher = path.join(root, 'record-dufs');
  await fs.writeFile(launcher, '#!/bin/sh\nprintf "%s" "$$" > "$AIRDROP_TEST_DUFS_PID"\nexec dufs "$@"\n', { mode: 0o700 });

  const reserve = http.createServer().listen(0, '127.0.0.1');
  await once(reserve, 'listening');
  const filePort = reserve.address().port;
  await new Promise(resolve => reserve.close(resolve));
  const { publicKey, privateKey } = generateVAPIDKeys();
  const env = { ...process.env, AIRDROP_HOME: root, WATCH_DIR: share, PORT: '0',
    AIRDROP_ENV_FILE: path.join(root, 'server.env'), AIRDROP_STATE_DIR: path.join(root, 'state/push'),
    AIRDROP_DUFS_BIN: launcher, AIRDROP_FILE_PORT: String(filePort), AIRDROP_TEST_DUFS_PID: pidFile,
    VAPID_PUBLIC_KEY: publicKey, VAPID_PRIVATE_KEY: privateKey };
  const launch = () => {
    const child = spawn(process.env.AIRDROP_TEST_RUST_HTTP, ['--server', '--with-dufs'], {
      env, stdio: ['ignore', 'pipe', 'pipe']
    });
    let stderr = '';
    child.stderr.on('data', chunk => { stderr += chunk; });
    const exited = once(child, 'close');
    t.after(async () => {
      if (child.exitCode === null && child.signalCode === null) {
        child.kill();
        await exited;
      }
    });
    const port = (async () => {
      for await (const line of createInterface({ input: child.stdout })) {
        const match = /^Airdrop API listening on localhost:(\d+)$/.exec(line);
        if (match) return Number(match[1]);
      }
      await exited;
      throw Error('Rust source server did not become ready. ' + stderr);
    })();
    port.catch(() => {});
    return { child, exited, port, stderr: () => stderr };
  };
  const walk = port => `http://127.0.0.1:${port}`;
  const first = launch();
  const gateway = walk(await first.port);
  const direct = walk(filePort);
  const payload = 'Rust and dufs';
  const uploaded = await fetch(gateway + '/test.txt', { method: 'PUT', body: payload });
  assert.equal(uploaded.status, 201);
  await uploaded.arrayBuffer();
  assert.equal(await (await fetch(direct + '/test.txt')).text(), payload);
  assert.equal((await fetch(gateway + '/push/health')).status, 200);
  first.child.kill('SIGTERM');
  assert.deepEqual(await first.exited, [0, null]);
  await assert.rejects(fetch(gateway + '/push/health'));
  await assert.rejects(fetch(direct + '/test.txt'));

  const second = launch();
  const restarted = walk(await second.port);
  assert.equal(await (await fetch(restarted + '/test.txt')).text(), payload);
  const ownedPid = Number(await fs.readFile(pidFile, 'utf8'));
  assert.ok(Number.isSafeInteger(ownedPid) && ownedPid > 1);
  process.kill(ownedPid, 'SIGTERM');
  assert.deepEqual(await second.exited, [1, null]);
  assert.match(second.stderr(), /dufs stopped unexpectedly/);
  await assert.rejects(fetch(restarted + '/push/health'));

  const held = http.createServer((req, res) => res.end('other service')).listen(filePort, '127.0.0.1');
  await once(held, 'listening');
  t.after(async () => {
    held.closeAllConnections();
    await new Promise(resolve => held.close(resolve));
  });
  const blocked = launch();
  assert.deepEqual(await blocked.exited, [1, null]);
  assert.match(blocked.stderr(), /Port \d+ is already in use/);
  assert.equal(await (await fetch(direct)).text(), 'other service');
});
