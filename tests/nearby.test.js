'use strict';
const test = require('node:test'), assert = require('node:assert/strict');
const fs = require('node:fs/promises'), os = require('node:os'), path = require('node:path'), crypto = require('node:crypto');
const https = require('node:https');
const { Nearby, code } = require('../lib/nearby');
const { CHUNK, hash, runPeerWorker } = require('../lib/peer-store');
const { interfaces } = require('../lib/sharing/addresses');
async function fixture(t, options = {}) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-nearby-'));
  const make = (name, extra) => new Nearby({ directory: path.join(root, name), inbox: path.join(root, name, 'inbox'), name, discovery: false, host: '127.0.0.1', approve: async () => true, ...extra });
  const rustWorkspace = process.env.AIRDROP_TEST_RUST_WORKSPACE;
  const a = await make('Alice', { rustWorkspace }).initialize(), b = await make('Bob', { rustWorkspace, ...options }).initialize();
  t.after(async () => { await a.stop(); await b.stop(); await fs.rm(root, { recursive: true, force: true }); });
  const connect = () => { a.peers.set(b.id, { id: b.id, name: b.name, address: '127.0.0.1', addresses: ['127.0.0.1'], port: b.port, online: true }); b.peers.set(a.id, { id: a.id, name: a.name, address: '127.0.0.1', addresses: ['127.0.0.1'], port: a.port, online: true }); };
  connect(); return { a, b, root, connect };
}
test('IPv6 HTTPS peer connections preserve pairing and verified file publication', async t => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'nearby-ipv6-'));
  const a = await new Nearby({ directory: path.join(root, 'a'), inbox: path.join(root, 'ai'), host: '127.0.0.1', port: 0, discovery: false, approve: async () => true, rustWorkspace: process.env.AIRDROP_TEST_RUST_WORKSPACE }).initialize();
  const b = await new Nearby({ directory: path.join(root, 'b'), inbox: path.join(root, 'bi'), host: '::1', port: 0, discovery: false, approve: async () => true }).initialize();
  t.after(async () => { await a.stop(); await b.stop(); await fs.rm(root, { recursive: true, force: true }); });
  a.peers.set(b.id, { id: b.id, addresses: ['::1'], address: '::1', port: b.port, name: 'IPv6 receiver', online: true });
  await a.pair(b.id);
  const source = path.join(root, 'v6.txt'); await fs.writeFile(source, 'IPv6 authenticated payload');
  assert.equal((await a.send(b.id, [source])).status, 'complete');
  assert.equal(await fs.readFile(path.join(b.store.inbox, 'v6.txt'), 'utf8'), 'IPv6 authenticated payload');
});
test('a paired on-link endpoint reconnects after sender restart with discovery disabled', async t => {
  const address = interfaces().find(entry => require('node:net').isIPv4(entry.address))?.address;
  assert.ok(address, 'network integration requires an active IPv4 interface');
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'nearby-hint-'));
  const options = { directory: path.join(root, 'a'), inbox: path.join(root, 'ai'), host: address, port: 0, discovery: false, approve: async () => true };
  let a = await new Nearby(options).initialize();
  const b = await new Nearby({ ...options, directory: path.join(root, 'b'), inbox: path.join(root, 'bi') }).initialize();
  t.after(async () => { await a.stop(); await b.stop(); await fs.rm(root, { recursive: true, force: true }); });
  a.peers.set(b.id, { id: b.id, addresses: [address], address, port: b.port, name: 'Cached receiver', online: true });
  await a.pair(b.id); const identity = a.id; await a.stop();
  const identityFile = path.join(options.directory, 'identity.json');
  const original = await fs.readFile(identityFile);
  a = await new Nearby({ ...options, rustWorkspace: process.env.AIRDROP_TEST_RUST_WORKSPACE }).initialize(); await a.refresh();
  assert.equal(a.id, identity); assert.equal(a.peers.get(b.id).online, true);
  assert.deepEqual(await fs.readFile(identityFile), original);
  assert.equal(a.peers.get(b.id).source, 'hint');
  const server = a.server; await a.configure({ name: 'Renamed without dropping TLS' }); assert.equal(a.server, server);
});
test('Rust nearby profile chooses one private identity during concurrent first launch', {
  skip: !process.env.AIRDROP_TEST_RUST_WORKSPACE
}, async t => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-peer-profile-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const parent = path.join(root, 'data'), alias = path.join(root, 'alias');
  await fs.mkdir(parent);
  await fs.symlink(parent, alias);
  const directory = path.join(alias, 'nearby');
  const load = () => runPeerWorker(process.env.AIRDROP_TEST_RUST_WORKSPACE, 'peer-profile-stdio', { action: 'load', directory });
  const [a, b] = await Promise.all([load(), load()]);
  assert.equal(a.id, b.id);
  assert.deepEqual(a.identity, b.identity);
  assert.equal(hash(new crypto.X509Certificate(a.identity.cert).raw), a.id);
  const file = path.join(directory, 'identity.json');
  assert.equal((await fs.stat(file)).mode & 0o777, 0o600);
  assert.deepEqual(await fs.readdir(directory), ['identity.json']);
  await fs.writeFile(file, '{invalid');
  await assert.rejects(load(), /Invalid nearby profile data/);
  assert.equal(await fs.readFile(file, 'utf8'), '{invalid');
});
test('two independent TLS instances pair, transfer Unicode/empty/duplicate files and persist trust', async t => {
  const { a, b, root, connect } = await fixture(t);
  const approvals = [];
  for (const device of [a, b]) device.approve = async details => {
    if (details.type === 'pair') approvals.push(details);
    return true;
  };
  const pairing = a.pair(b.id);
  await assert.rejects(a.pair(b.id), /Finish the current pairing/);
  await pairing;
  assert.deepEqual(approvals, [
    { type: 'pair', name: 'Bob', code: code(a.id, b.id) },
    { type: 'pair', name: 'Alice', code: code(b.id, a.id) }
  ]);
  assert.equal(approvals[0].code, approvals[1].code);
  const savedTrust = JSON.parse(await fs.readFile(path.join(a.directory, 'trusted.json'), 'utf8'));
  assert.deepEqual(savedTrust.trusted[b.id], a.settings.trusted[b.id]);
  assert.equal(savedTrust.trusted[b.id].autoAccept, false);
  const listener = b.server;
  await b.configure({ name: 'Bob on LAN' });
  assert.equal(b.server, listener);
  assert.deepEqual(await a.request(a.peers.get(b.id), '/hello'), { id: b.id, name: 'Bob on LAN', protocol: 1 });
  const source = path.join(root, 'hello ü.txt'); await fs.writeFile(source, crypto.randomBytes(CHUNK + 17));
  const empty = path.join(root, 'empty'); await fs.writeFile(empty, '');
  const result = await a.send(b.id, [source, empty, source]);
  assert.equal(result.status, 'complete', result.error);
  const status = await a.request(a.peers.get(b.id), '/transfers/' + result.id);
  assert.equal(status.status, 'complete');
  assert.equal(status.files[0].stored, 'hello ü.txt');
  await assert.rejects(a.request(a.peers.get(b.id), '/transfers/' + '0'.repeat(32)), { status: 404 });
  const inbox = await fs.readdir(b.store.inbox); assert.equal(inbox.length, 3); assert.ok(inbox.includes('hello ü (1).txt'));
  assert.deepEqual(await fs.readFile(path.join(b.store.inbox, 'hello ü.txt')), await fs.readFile(source));
  const id = b.id; await b.stop(); await b.initialize(); connect();
  assert.equal(b.id, id); assert.ok(b.settings.trusted[a.id]); assert.equal(b.settings.trusted[a.id].autoAccept, false);
  assert.equal((await a.snapshot()).outgoing[0].sources, undefined);
  assert.equal((await b.store.history())[0].status, 'complete');
  await b.configure({ id: a.id, forget: true });
  await assert.rejects(a.request(a.peers.get(b.id), '/transfers/' + result.id), { status: 403 });
  await a.configure({ id: b.id, forget: true }); await assert.rejects(a.send(b.id, [source]), /Pair/);
});
test('decline and unpaired devices cannot create transfers; certificate mismatch is rejected', async t => {
  const { a, b, root } = await fixture(t, { approve: async () => false });
  await assert.rejects(a.pair(b.id), /declined/);
  await assert.rejects(a.request(a.peers.get(b.id), '/transfers/' + 'a'.repeat(32), { files: [] }), /Pair/);
  let requests = 0;
  b.server.on('request', () => requests++);
  await assert.rejects(a.request({ ...a.peers.get(b.id), id: 'a'.repeat(64) }, '/pair', { name: 'Other' }), /identity changed/);
  assert.equal(requests, 0);
  const status = (pathname, headers, identity) => new Promise((resolve, reject) => {
    const req = https.get({ ...identity, hostname: '127.0.0.1', port: b.port, path: pathname,
      agent: false, rejectUnauthorized: false, headers }, res => {
      res.resume();
      res.once('end', () => resolve(res.statusCode));
      res.once('error', reject);
    });
    req.once('error', reject);
  });
  assert.equal(await status('/hello', { 'x-airdrop-nearby-peer': a.id }), 403);
  assert.equal(await status('/hello', { Origin: 'https://example.org' }, a.identity), 403);
  b.settings.trusted[b.id] = { name: 'Bob' };
  await b.saveSettings();
  assert.equal(await status('/transfers/' + 'a'.repeat(32), { 'x-airdrop-nearby-peer': b.id }, a.identity), 403);
  assert.deepEqual(await fs.readdir(path.join(root, 'Bob', 'incoming')), []);
});
test('interruption resumes verified chunks after receiver restart and repairs stored corruption', async t => {
  const { a, b, root, connect } = await fixture(t); await a.pair(b.id);
  const source = path.join(root, 'large'); await fs.writeFile(source, crypto.randomBytes(CHUNK * 3 + 5));
  let interrupted = false;
  a.on('progress', s => { if (!interrupted && s.bytes >= CHUNK) { interrupted = true; a.cancel(s.id); } });
  const first = await a.send(b.id, [source]); assert.equal(first.status, 'cancelled');
  const chunkFile = path.join(b.store.location(first.id), '0-0'); await fs.writeFile(chunkFile, 'corrupt');
  await b.stop(); await b.initialize(); connect();
  let uploads = 0; const chunk = b.store.chunk.bind(b.store); b.store.chunk = (...args) => { uploads++; return chunk(...args); };
  const retry = await a.send(b.id, [], first.id); assert.equal(retry.status, 'complete', retry.error); assert.equal(uploads, 4);
  assert.equal(hash(await fs.readFile(path.join(b.store.inbox, 'large'))), hash(await fs.readFile(source)));
  uploads = 0; const again = await a.send(b.id, [], first.id); assert.equal(again.status, 'complete'); assert.equal(uploads, 0);
});
test('Rust manifest detects a source replaced after preparation and keeps retries compatible', {
  skip: !process.env.AIRDROP_TEST_RUST_WORKSPACE
}, async t => {
  const { a, b, root } = await fixture(t);
  await a.pair(b.id);
  const source = path.join(root, 'document.txt'), original = path.join(root, 'original');
  await fs.writeFile(source, 'original');
  const request = a.request.bind(a);
  let replaced = false;
  a.request = async (...args) => {
    if (!replaced && args[2]?.files) {
      replaced = true;
      await fs.rename(source, original);
      await fs.writeFile(source, 'modified');
    }
    return request(...args);
  };
  const stopped = await a.send(b.id, [source]);
  assert.equal(stopped.status, 'interrupted');
  assert.match(stopped.error, /Source file changed/);
  assert.equal((await b.store.history())[0].bytes, 0);
  assert.deepEqual(await fs.readdir(b.store.inbox), []);
  const mismatch = await a.send(b.id, [], stopped.id);
  assert.match(mismatch.error, /Source files changed\. Start a new transfer/);
  await fs.rename(original, source);
  assert.equal((await a.send(b.id, [], stopped.id)).status, 'complete');
  assert.equal(await fs.readFile(path.join(b.store.inbox, 'document.txt'), 'utf8'), 'original');

  const changing = path.join(root, 'changing.bin');
  await fs.writeFile(changing, 'sent before the local source changed');
  a.request = async (...args) => {
    const response = await request(...args);
    if (args[1].endsWith('/0/0')) await fs.appendFile(changing, '!');
    return response;
  };
  const interrupted = await a.send(b.id, [changing]);
  assert.equal(interrupted.status, 'interrupted');
  assert.match(interrupted.error, /Source file changed/);
  const record = (await b.store.history()).find(file => file.id === interrupted.id);
  assert.equal(record.bytes, interrupted.total);
  assert.equal(record.status, 'receiving');
  assert.deepEqual(await fs.readdir(b.store.inbox), ['document.txt']);
});
test('chunk tampering, wrong peer, invalid metadata, disk full, concurrent writes and decline are explicit', async t => {
  const { a, b } = await fixture(t); await a.pair(b.id);
  const data = Buffer.from([0, 10, 255]);
  const id = '1'.repeat(32), files = [{ name: 'x', size: data.length, hash: hash(data) }];
  await b.store.create(id, a.id, files, async () => true);
  const firstJournal = await fs.readFile(path.join(b.store.location(id), 'state.json'));
  const unexpectedApproval = () => assert.fail('An existing transfer should not prompt for approval');
  assert.deepEqual(await b.store.create(id, a.id, files, unexpectedApproval), {
    id, status: 'receiving', files: [{ name: 'x', size: data.length, stored: null, chunks: [] }]
  });
  await assert.rejects(b.store.create(id, a.id, [{ ...files[0], name: 'other' }], unexpectedApproval), { status: 409 });
  assert.deepEqual(await fs.readFile(path.join(b.store.location(id), 'state.json')), firstJournal);
  await assert.rejects(b.store.chunk(id, a.id, 0, 0, Buffer.from('bad'), files[0].hash), /integrity/);
  await assert.rejects(b.store.read(id, 'other'), /another device/);
  await assert.rejects(b.store.finish(id, a.id, 0), /Missing chunk/);
  await assert.rejects(b.store.create('2'.repeat(32), a.id, [{ ...files[0], name: '../bad' }], async () => true), /metadata/);
  await assert.rejects(b.store.create('3'.repeat(32), a.id, files, async () => false), /declined/);
  if (!b.store.rustWorkspace) {
    const statfs = fs.statfs; fs.statfs = async () => ({ bavail: 0, bsize: 1 });
    try { await assert.rejects(b.store.create('4'.repeat(32), a.id, files, async () => true), /disk space/); } finally { fs.statfs = statfs; }
  }
  const writes = await Promise.allSettled([b.store.chunk(id, a.id, 0, 0, data, files[0].hash), b.store.chunk(id, a.id, 0, 0, data, files[0].hash)]);
  assert.equal(writes.filter(s => s.status === 'fulfilled').length, 1);
  await assert.rejects(b.store.chunk(id, a.id, 0, 0, Buffer.concat([data, data]), files[0].hash), { status: 422 });
  const saved = path.join(b.store.location(id), '0-0');
  assert.deepEqual(await fs.readFile(saved), data);
  assert.deepEqual((await b.store.getStatus(id, a.id)).files[0].chunks, [0]);
  await fs.writeFile(saved, 'bad');
  assert.deepEqual((await b.store.getStatus(id, a.id)).files[0].chunks, []);
  await assert.rejects(b.store.finish(id, a.id, 0), /Stored chunk failed verification/);
  assert.deepEqual(await fs.readdir(b.store.inbox), []);
  await assert.rejects(b.store.cancel(id, 'other'), { status: 403 });
  assert.deepEqual(await b.store.cancel(id, a.id), { status: 'cancelled' });
  await assert.rejects(b.store.read(id, a.id), /cancelled/);
  await assert.rejects(b.store.getStatus(id, a.id), { status: 410 });
  assert.deepEqual(await fs.readdir(b.store.location(id)), ['state.json']);
  const [entry] = await b.store.history();
  assert.equal(typeof entry.created, 'number');
  assert.deepEqual(JSON.parse(JSON.stringify(entry)), {
    id, peer: a.id, status: 'cancelled', created: entry.created,
    bytes: data.length, total: data.length, files: [{ name: 'x', size: data.length }]
  });
});
test('Rust checks journal and inbox capacity on shared and separate filesystems', {
  skip: !process.env.AIRDROP_TEST_RUST_WORKSPACE
}, async t => {
  const first = await fs.mkdtemp(path.join(os.tmpdir(), 'nearby-capacity-'));
  t.after(() => fs.rm(first, { recursive: true, force: true }));
  let second;
  try { second = await fs.mkdtemp('/dev/shm/nearby-capacity-'); }
  catch (error) {
    if (['ENOENT', 'EACCES', 'EROFS'].includes(error.code)) return t.skip('A second writable filesystem is required');
    throw error;
  }
  t.after(() => fs.rm(second, { recursive: true, force: true }));
  if ((await fs.stat(first)).dev === (await fs.stat(second)).dev) return t.skip('Separate filesystems are required');
  const volumes = await Promise.all([first, second].map(async directory => {
    const stats = await fs.statfs(directory);
    return { directory, free: stats.bavail * stats.bsize };
  }));
  const [small, large] = volumes.sort((a, b) => a.free - b.free);
  if (small.free < 4 * CHUNK || small.free + CHUNK >= Math.min(large.free, 64 * 1024 ** 3)) {
    return t.skip('Distinct and measurable free-space limits are required');
  }
  const offer = (digit, directory, inbox, size) => runPeerWorker(
    process.env.AIRDROP_TEST_RUST_WORKSPACE, 'peer-receive-stdio', {
      action: 'offer', directory, inbox, id: digit.repeat(32), peer: 'a'.repeat(64), approved: true,
      files: [{ name: 'file.bin', size, hash: '0'.repeat(64) }]
    }
  );
  const size = Math.floor(small.free / 2) + CHUNK;
  await assert.rejects(offer('1', small.directory, small.directory, size), { status: 507 });
  assert.equal((await offer('2', large.directory, small.directory, size)).status, 'receiving');
  assert.equal((await offer('3', small.directory, large.directory, size)).status, 'receiving');
  await assert.rejects(offer('4', large.directory, small.directory, small.free + CHUNK), { status: 507 });
  await assert.rejects(offer('5', small.directory, large.directory, small.free + CHUNK), { status: 507 });
});
test('discovery deduplicates identity, filters unsafe addresses and recovers address changes', async t => {
  const { a, b } = await fixture(t);
  a.peers.clear(); a.refresh = async () => {};
  a.networkInterfaces = () => [
    { name: 'wifi', address: '192.168.1.1', netmask: '255.255.255.0' },
    { name: 'wired', address: '10.0.0.1', netmask: '255.255.255.0' },
    { name: 'wifi', address: 'fe80::1', netmask: 'ffff:ffff:ffff:ffff::' },
    { name: 'wired', address: 'fe80::2', netmask: 'ffff:ffff:ffff:ffff::' }
  ];
  const s = { txt: { id: b.id, name: 'Same name', v: '1' }, addresses: [
    '8.8.8.8', '127.0.0.1', 'ff02::1', '::ffff:192.168.1.2', '::1', '192.168.1.2',
    'fe80::3%wired', 'fe80::3%missing', 'fe80::4', 'fe80::4%wifi'
  ], port: 1234 };
  await a.discovered(s);
  assert.deepEqual(a.peers.get(b.id).addresses, ['192.168.1.2', 'fe80::3%wired', 'fe80::4%wifi', 'fe80::4%wired']);
  await a.discovered({ ...s, addresses: ['10.0.0.8'], port: 4567 });
  assert.equal(a.peers.size, 1); assert.deepEqual(a.peers.get(b.id).addresses, ['10.0.0.8']);
  await a.discovered({ ...s, txt: { ...s.txt, id: a.id } }); assert.equal(a.peers.size, 1);
});
test('real DNS-SD multicast discovers two running services and transfers without entered addresses', { timeout: 20000 }, async t => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-mdns-'));
  const a = new Nearby({ directory: path.join(root, 'a'), inbox: path.join(root, 'a-inbox'), name: 'Same friendly name', approve: async () => true, rustWorkspace: process.env.AIRDROP_TEST_RUST_WORKSPACE });
  const b = new Nearby({ directory: path.join(root, 'b'), inbox: path.join(root, 'b-inbox'), name: 'Same friendly name', approve: async () => true });
  t.after(async () => { await a.stop(); await b.stop(); await fs.rm(root, { recursive: true, force: true }); });
  await a.initialize(); await b.initialize();
  const deadline = Date.now() + 15000;
  while ((!a.peers.get(b.id)?.online || !b.peers.get(a.id)?.online) && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 100));
  assert.equal(a.peers.get(b.id)?.online, true, a.discoveryError || 'DNS-SD did not discover receiver');
  await a.pair(b.id);
  const source = path.join(root, 'multicast.txt'); await fs.writeFile(source, 'real discovery and TLS');
  const result = await a.send(b.id, [source]); assert.equal(result.status, 'complete', result.error);
  await b.stop(); await a.refresh(); assert.equal(a.peers.get(b.id).online, false);
  await b.start();
  const restored = Date.now() + 10000;
  while (!a.peers.get(b.id)?.online && Date.now() < restored) await new Promise(resolve => setTimeout(resolve, 100));
  assert.equal(a.peers.get(b.id)?.online, true, 'peer did not recover its changed listening port');
});
test('valid completed files and chunks survive sender/receiver restart without retransmission', async t => {
  const { a, b, root, connect } = await fixture(t); await a.pair(b.id);
  const first = path.join(root, 'first.txt'), large = path.join(root, 'large.bin');
  await fs.writeFile(first, 'already complete'); await fs.writeFile(large, crypto.randomBytes(CHUNK * 3));
  let stopped = false;
  const interrupt = s => { if (!stopped && s.currentFile === 'large.bin' && s.fileBytes >= CHUNK) { stopped = true; a.cancel(s.id); } };
  a.on('progress', interrupt);
  const sent = await a.send(b.id, [first, large]); assert.equal(sent.status, 'cancelled');
  a.removeListener('progress', interrupt); await a.stop(); await b.stop();
  const journal = path.join(a.directory, 'outgoing.json');
  const [saved] = JSON.parse(await fs.readFile(journal, 'utf8'));
  saved.files = saved.files.map(({ name, size, hash }) => ({ name, size, hash }));
  saved.status = 'sending';
  saved.previousVersionMetadata = { retained: true };
  await fs.writeFile(journal, JSON.stringify([saved]));
  await a.initialize(); await b.initialize(); connect();
  assert.equal((await a.snapshot()).outgoing[0].status, 'interrupted');
  let uploaded = 0; const chunk = b.store.chunk.bind(b.store); b.store.chunk = (...args) => { uploaded += args[4].length; return chunk(...args); };
  const resumed = await a.send(b.id, [], sent.id); assert.equal(resumed.status, 'complete', resumed.error);
  assert.equal(uploaded, 2 * CHUNK); assert.equal((await fs.readdir(b.store.inbox)).length, 2);
  const [updated] = JSON.parse(await fs.readFile(journal, 'utf8'));
  assert.deepEqual(updated.previousVersionMetadata, { retained: true });
  assert.deepEqual(updated.sources, [first, large]);
  assert.equal((await fs.stat(journal)).mode & 0o777, 0o600);
});
test('two concurrent transfers are bounded, receive permission is opt-in and forgetting revokes access', async t => {
  const { a, b, root } = await fixture(t); await a.pair(b.id);
  let approvals = 0; b.approve = async () => { approvals++; return true; };
  const source = path.join(root, 'file'); await fs.writeFile(source, crypto.randomBytes(CHUNK));
  const results = await Promise.all([a.send(b.id, [source]), a.send(b.id, [source])]);
  assert.ok(results.every(r => r.status === 'complete')); assert.equal(approvals, 2);
  await b.configure({ id: a.id, autoAccept: true }); await a.send(b.id, [source]); assert.equal(approvals, 2);
  await b.configure({ id: a.id, forget: true }); const rejected = await a.send(b.id, [source]); assert.equal(rejected.status, 'interrupted'); assert.match(rejected.error, /Pair/);
  await a.configure({ concurrency: 1 }); assert.equal((await a.snapshot()).concurrency, 1);
  await assert.rejects(a.configure({ concurrency: 5 }), /1–4/);
  await a.configure({ enabled: false }); assert.equal(a.server, null); assert.equal((await a.snapshot()).enabled, false);
});
test('large files above the workspace ZIP limit transfer as bounded chunks with verified stored bytes', { timeout: 60000 }, async t => {
  const { a, b, root } = await fixture(t); await a.pair(b.id);
  const source = path.join(root, 'large.dat'), file = await fs.open(source, 'w'); await file.truncate(101 * CHUNK + 9); await file.close();
  const started = Date.now(); const sent = await a.send(b.id, [source]);
  assert.equal(sent.status, 'complete', sent.error); assert.equal(sent.bytes, 101 * CHUNK + 9);
  assert.equal((await fs.stat(path.join(b.store.inbox, 'large.dat'))).size, sent.bytes);
  console.log(`Large-file integration: ${sent.bytes} bytes, ${Date.now() - started} ms (same-host test, not a physical-network benchmark)`);
});
test('cancelled finalization never publishes a file and orphan creation journals do not hide history', async t => {
  const { a, b } = await fixture(t); await a.pair(b.id);
  const id = '9'.repeat(32), files = [{ name: 'cancelled.txt', size: 3, hash: hash(Buffer.from('abc')) }];
  await fs.mkdir(b.store.location(id)); assert.deepEqual(await b.store.history(), []);
  await b.store.create(id, a.id, files, async () => true);
  await b.store.chunk(id, a.id, 0, 0, Buffer.from('abc'), files[0].hash);
  await assert.rejects(b.store.finish(id, a.id, 0, AbortSignal.abort()));
  if (b.store.rustWorkspace) {
    const controller = new AbortController();
    const run = b.store.runRust.bind(b.store);
    b.store.runRust = (...args) => { const pending = run(...args); controller.abort(); return pending; };
    try { await assert.rejects(b.store.finish(id, a.id, 0, controller.signal), { name: 'AbortError' }); }
    finally { b.store.runRust = run; }
  }
  assert.deepEqual(await fs.readdir(b.store.inbox), []);
  await b.store.finish(id, a.id, 0); assert.equal((await b.store.history())[0].status, 'complete');
});
test('Rust publication recovers a committed reservation and preserves unrelated contents', {
  skip: !process.env.AIRDROP_TEST_RUST_WORKSPACE
}, async t => {
  const { a, b } = await fixture(t);
  const data = Buffer.from('verified payload'), sha256 = hash(data);
  for (const [digit, name, previous, expected] of [
    ['1', 'committed.txt', 'matching', 'committed.txt'],
    ['2', 'legacy.txt', 'legacy', 'legacy.txt'],
    ['3', 'collision.txt', 'unrelated', 'collision (1).txt'],
  ]) {
    const id = digit.repeat(32), inboxFile = path.join(b.store.inbox, name);
    await b.store.create(id, a.id, [{ name, size: data.length, hash: sha256 }], async () => true);
    await b.store.chunk(id, a.id, 0, 0, data, sha256);
    await fs.writeFile(inboxFile, data);
    const inode = await fs.stat(inboxFile, { bigint: true });
    const journal = await b.store.read(id, a.id);
    journal.files[0].reserved = name;
    if (previous !== 'legacy') journal.files[0].reservationIdentity = {
      device: String(inode.dev), inode: String(previous === 'matching' ? inode.ino : inode.ino + 1n)
    };
    await b.store.save(journal);
    assert.deepEqual(await b.store.finish(id, a.id, 0), { name: expected, size: data.length, hash: sha256 });
    assert.equal((await fs.stat(inboxFile, { bigint: true })).ino, inode.ino);
    assert.deepEqual(await fs.readFile(path.join(b.store.inbox, expected)), data);
    assert.deepEqual(await fs.readdir(b.store.location(id)), ['state.json']);
    assert.equal((await b.store.read(id, a.id)).files[0].reservationIdentity, undefined);
  }
  assert.deepEqual((await fs.readdir(b.store.inbox)).sort(), ['collision (1).txt', 'collision.txt', 'committed.txt', 'legacy.txt']);
});
test('native sends and receives participate in the existing update maintenance boundary', async t => {
  const { a, b, root } = await fixture(t); await a.pair(b.id);
  const source = path.join(root, 'during-update'); await fs.writeFile(source, 'payload');
  a.maintenanceRoot = path.join(root, 'a-maintenance'); b.maintenanceRoot = path.join(root, 'b-maintenance');
  for (const device of [a, b]) await fs.mkdir(path.join(device.maintenanceRoot, 'state'), { recursive: true });
  const marker = d => path.join(d.maintenanceRoot, 'state/update-lock.json');
  await fs.writeFile(marker(a), '{}'); const denied = await a.send(b.id, [source]); assert.equal(denied.status, 'interrupted'); assert.match(denied.error, /updating/);
  await fs.rm(marker(a)); await fs.writeFile(marker(b), '{}'); const remoteDenied = await a.send(b.id, [source]); assert.equal(remoteDenied.status, 'interrupted'); assert.match(remoteDenied.error, /updating/);
  await fs.rm(marker(b));
  const sent = await a.send(b.id, [source]); assert.equal(sent.status, 'complete', sent.error);
  await require('../lib/maintenance').drain(a.maintenanceRoot, 0); await require('../lib/maintenance').drain(b.maintenanceRoot, 0);
});
test('interface changes rebuild cached DNS-SD addresses without restarting TLS or forgetting trust', { timeout: 20000 }, async t => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-interface-refresh-'));
  const a = await new Nearby({ directory: path.join(root, 'a'), inbox: path.join(root, 'a-inbox'), approve: async () => true, rustWorkspace: process.env.AIRDROP_TEST_RUST_WORKSPACE }).initialize();
  const b = await new Nearby({ directory: path.join(root, 'b'), inbox: path.join(root, 'b-inbox'), approve: async () => true, rustWorkspace: process.env.AIRDROP_TEST_RUST_WORKSPACE }).initialize();
  t.after(async () => { await a.stop(); await b.stop(); await fs.rm(root, { recursive: true, force: true }); });
  const until = async condition => { const deadline = Date.now() + 8000; while (!condition() && Date.now() < deadline) await new Promise(r => setTimeout(r, 50)); assert.ok(condition()); };
  await until(() => a.peers.get(b.id)?.online && b.peers.get(a.id)?.online); await a.pair(b.id);
  const server = a.server, port = a.port, announcer = a.discoverySession(), seen = b.peers.get(a.id).seen;
  assert.ok(announcer);
  const currentInterfaces = a.networkInterfaces();
  a.networkInterfaces = () => [...currentInterfaces, { name: 'changed-interface', address: '192.168.2.25', netmask: '255.255.255.0' }];
  await a.refresh();
  assert.notEqual(a.discoverySession(), announcer); assert.equal(a.server, server); assert.equal(a.port, port); assert.ok(a.settings.trusted[b.id]);
  await until(() => b.peers.get(a.id).seen > seen && a.peers.get(b.id)?.online && b.peers.get(a.id)?.online);
  const source = path.join(root, 'after-change'); await fs.writeFile(source, 'Still paired after discovery refresh');
  const sent = await a.send(b.id, [source]); assert.equal(sent.status, 'complete', sent.error);
});
