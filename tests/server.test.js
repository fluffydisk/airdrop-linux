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

test('Rust subscription storage reads legacy JSON and preserves a refresh during expiry', {
  skip: !process.env.AIRDROP_TEST_RUST_HTTP, timeout: 10000
}, async t => {
  const { spawn } = require('node:child_process');
  const { once } = require('node:events');
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-rust-push-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const share = path.join(root, 'share');
  await fs.mkdir(share);
  const file = path.join(root, 'subscriptions.json');
  const old = sub('legacy'), newer = { ...old, expirationTime: 3600 };
  await fs.writeFile(file, JSON.stringify([old, { endpoint: 'invalid' }]));
  const child = spawn(process.env.AIRDROP_TEST_RUST_HTTP, [share, '0', '--managed', root], {
    stdio: ['pipe', 'pipe', 'inherit']
  });
  t.after(async () => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    const exit = once(child, 'exit');
    child.stdin.end();
    await exit;
  });
  const ready = await Promise.race([
    once(child.stdout, 'data').then(([data]) => data.toString().trim()),
    once(child, 'exit').then(() => { throw Error('Rust subscription service exited early'); })
  ]);
  const endpoint = new URL('/internal/subscriptions', ready.replace('Listening on ', ''));
  const { dev, ino } = await fs.stat(share, { bigint: true });
  const subscriptions = async command => {
    const response = await fetch(endpoint, {
      method: 'POST', headers: { 'content-type': 'application/json', 'x-airdrop-workspace': `${dev}:${ino}` },
      body: JSON.stringify(command)
    });
    if (!response.ok) throw Object.assign(Error('Subscription request failed'), { status: response.status });
    return response.json();
  };
  let started, release, waitForRefresh = true;
  const startedSending = new Promise(resolve => { started = resolve; });
  const refreshFinished = new Promise(resolve => { release = resolve; });
  const service = createServer({
    watchDir: share, stateDir: root, watch: false, subscriptionCommand: subscriptions,
    sendNotification: async () => {
      if (waitForRefresh) {
        started(); await refreshFinished;
      }
      throw { statusCode: 410 };
    }
  });
  const listener = service.app.listen(0, '127.0.0.1');
  await once(listener, 'listening');
  t.after(async () => {
    service.close();
    listener.closeAllConnections();
    await new Promise(resolve => listener.close(resolve));
  });
  const subscribe = value => fetch('http://127.0.0.1:' + listener.address().port + '/subscribe', {
    method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(value)
  });
  assert.deepEqual(await service.getSubscriptions(), [old]);
  assert.equal((await subscribe({ ...old, endpoint: 'http://push.example/invalid' })).status, 400);
  const delivery = service.notifyAll({ body: 'update' });
  await startedSending;
  try {
    assert.equal((await subscribe(newer)).status, 201);
  } finally {
    release();
  }
  await delivery;
  assert.deepEqual(await service.getSubscriptions(), [newer]);
  assert.deepEqual(JSON.parse(await fs.readFile(file, 'utf8')), [newer]);
  assert.equal((await fs.stat(file)).mode & 0o777, 0o600);
  waitForRefresh = false;
  await service.notifyAll({ body: 'expire' });
  assert.deepEqual(await service.getSubscriptions(), []);
  assert.deepEqual(JSON.parse(await fs.readFile(file, 'utf8')), []);
});

test('managed Rust Web Push signs and encrypts HTTPS deliveries', {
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
  const keyFile = path.join(root, 'key.pem');
  const certificate = path.join(root, 'certificate.pem');
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1', '-keyout', keyFile, '-out', certificate],
  { stdio: 'ignore' });
  const requests = [];
  let status = 201;
  const listener = createHttpsServer({ key: await fs.readFile(keyFile), cert: await fs.readFile(certificate) }, async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    requests.push({ headers: req.headers, method: req.method, path: req.url, body: Buffer.concat(chunks) });
    res.writeHead(status).end();
  }).listen(0, '127.0.0.1');
  t.after(() => {
    listener.closeAllConnections();
    return new Promise(resolve => listener.close(resolve));
  });
  await once(listener, 'listening');
  const origin = 'https://127.0.0.1:' + listener.address().port;

  const { publicKey, privateKey } = generateVAPIDKeys();
  const subject = 'mailto:push@example.com';
  const child = spawn(process.env.AIRDROP_TEST_RUST_HTTP, [share, '0', '--managed', root], {
    env: { ...process.env, VAPID_PUBLIC_KEY: publicKey, VAPID_PRIVATE_KEY: privateKey,
      VAPID_CONTACT_EMAIL: subject, SSL_CERT_FILE: certificate },
    stdio: ['pipe', 'pipe', 'inherit']
  });
  const exited = once(child, 'exit');
  t.after(async () => { child.stdin.end(); await exited; });
  const ready = await Promise.race([
    once(child.stdout, 'data').then(([data]) => data.toString().trim()),
    exited.then(() => { throw Error('Rust push service exited early'); })
  ]);
  const { dev, ino } = await fs.stat(share, { bigint: true });
  const internal = (route, body) => fetch(new URL(route, ready.replace('Listening on ', '')), {
    method: 'POST', headers: { 'content-type': 'application/json', 'x-airdrop-workspace': `${dev}:${ino}` },
    body: JSON.stringify(body)
  });
  const recipient = createECDH('prime256v1');
  const recipientKey = recipient.generateKeys();
  const auth = randomBytes(16);
  const subscription = { endpoint: origin + '/push', keys: { p256dh: recipientKey.toString('base64url'), auth: auth.toString('base64url') } };
  assert.ok((await internal('/internal/subscriptions', { action: 'upsert', subscription })).ok);
  const [{ generation }] = await (await internal('/internal/subscriptions', { action: 'list' })).json();
  const payload = JSON.stringify({ body: 'Merhaba, dosyan hazır' });
  const deliver = async expected => {
    const response = await internal('/internal/push', { generation, payload });
    assert.equal(response.status, expected, await response.text());
  };
  await deliver(200);

  const [{ headers, method, path: endpointPath, body }] = requests;
  assert.equal(method, 'POST');
  assert.equal(endpointPath, '/push');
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
  assert.deepEqual(decrypted.subarray(0, marker), Buffer.from(payload));
  assert.ok(decrypted.subarray(marker + 1).every(byte => byte === 0));

  for (const [upstream, local] of [[404, 404], [410, 410], [503, 502]]) {
    status = upstream;
    await deliver(local);
  }
});
