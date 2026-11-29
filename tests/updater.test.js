'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const http = require('node:http');
const crypto = require('node:crypto');
const JSZip = require('jszip');
const updater = require('../lib/updater');
const maintenance = require('../lib/maintenance');
async function fixture(t) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-update-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  for (const dir of ['app/server', 'files', 'config', 'state']) await fs.mkdir(path.join(root, dir), { recursive: true });
  if (process.env.AIRDROP_TEST_RUST_WORKSPACE) {
    const binaries = path.join(root, 'app/desktop/resources/app/core/bin');
    await fs.mkdir(binaries, { recursive: true });
    await fs.copyFile(process.env.AIRDROP_TEST_RUST_WORKSPACE, path.join(binaries, 'airdrop-workspace'));
  }
  await fs.writeFile(path.join(root, 'app/server/package.json'), '{"version":"1.4.0"}');
  await fs.writeFile(path.join(root, 'files/user.txt'), 'USER DATA'); await fs.writeFile(path.join(root, 'config/server.env'), 'SECRET');
  await fs.writeFile(path.join(root, 'state/runtime.json'), JSON.stringify({ node: process.execPath }));
  return root;
}
async function packageFixture(t, { corrupt = false, unsafe = false, symlink = false, packedVersion = '1.5.0', body = 'normal' } = {}) {
  const zip = new JSZip();
  for (const [name, data] of Object.entries({ 'app/server/package.json': JSON.stringify({version:packedVersion}), 'app/server/push-server.js': '// server', 'app/ui/index.html': 'new UI', 'app/ui/örnek.txt': 'Türkçe', 'app/desktop/Airdrop': 'binary' })) zip.file(name, data, { unixPermissions: name.endsWith('Airdrop') ? 0o100755 : 0o100644 });
  zip.folder('app/ui/empty');
  if (unsafe) zip.file('app/../../outside', 'ESCAPE');
  if (symlink) zip.file('app/symlink', 'server/package.json', {unixPermissions:0o120777});
  const bytes = await zip.generateAsync({ type: 'nodebuffer', platform: 'UNIX', compression: 'DEFLATE' });
  const name = 'airdrop-linux-x64-1.5.0.zip';
  const base = 'https://github.com/fluffydisk/airdrop-linux/releases/download/v1.5.0/';
  const manifest = { version: '1.5.0', minimumNode: '18.0.0', packages: { x64: { name, size: bytes.length, sha256: corrupt ? '0'.repeat(64) : crypto.createHash('sha256').update(bytes).digest('hex') } } };
  const release = { tag_name: 'v1.5.0', assets: [{ name: 'airdrop-update.json', browser_download_url: base + 'airdrop-update.json' }, { name, size: bytes.length, browser_download_url: base + name }] };
  const server = http.createServer((req, res) => {
    if (req.url.includes('/releases/latest')) res.end(JSON.stringify(release));
    else if (req.url.endsWith('airdrop-update.json')) res.end(JSON.stringify(manifest));
    else if (req.url.endsWith('.zip')) {
      if (body === 'oversize') res.end(Buffer.concat([bytes, Buffer.from('extra data')]));
      else if (body === 'short') res.end(bytes.subarray(0, -1));
      else res.end(bytes);
    }
    else { res.statusCode = 404; res.end(); }
  });
  server.listen(0, '127.0.0.1'); await new Promise(resolve => server.once('listening', resolve));
  t.after(async () => { server.closeAllConnections(); await new Promise(resolve => server.close(resolve)); });
  const fetcher = (url, options) => fetch(`http://127.0.0.1:${server.address().port}${new URL(url).pathname}`, options);
  return { release, manifest, fetcher };
}
test('stable checks use numeric versions, handle no releases and reject mismatched architectures', async t => {
  const { fetcher, release } = await packageFixture(t);
  assert.equal(updater.newer('1.10.0', '1.9.9'), true);
  assert.equal((await updater.check('1.4.0', { fetcher, arch: 'x64' })).status, 'available');
  assert.equal((await updater.check('1.5.0', { fetcher })).status, 'current');
  assert.equal((await updater.check('1.4.0', { fetcher: async () => new Response('', { status: 404 }) })).status, 'current');
  await assert.rejects(updater.check('1.4.0', { fetcher, arch: 'arm64' }), /CPU/);
  release.prerelease = true; assert.equal((await updater.check('1.4.0', { fetcher })).status, 'current');
});
test('portable updates expose the matching AppImage download without changing full-application update metadata', async t => {
  const { fetcher, manifest, release } = await packageFixture(t);
  const name = 'Airdrop-1.5.0-x86_64.AppImage';
  manifest.appImages = { x64: { name, size: 123, sha256: 'a'.repeat(64) } };
  release.assets.push({ name, size: 123, browser_download_url: 'https://github.com/fluffydisk/airdrop-linux/releases/download/v1.5.0/' + name });
  const update = await updater.check('1.4.0', { fetcher, arch: 'x64' });
  assert.equal(update.appImage.name, name); assert.match(update.package.name, /\.zip$/);
  manifest.appImages.x64.name = 'wrong.AppImage';
  await assert.rejects(updater.check('1.4.0', { fetcher, arch: 'x64' }), /AppImage/);
});
test('verified update replaces the complete app and preserves data and an old-version backup', async t => {
  const root = await fixture(t), { fetcher } = await packageFixture(t);
  const release = await updater.check('1.4.0', { fetcher, arch: 'x64' });
  const updates = [];
  const prepared = await updater.prepare(root, release, { fetcher, progress: fraction => updates.push(fraction) }); const calls = [];
  if (process.env.AIRDROP_TEST_RUST_WORKSPACE) {
    assert.equal(prepared.rustTransaction, true);
    await fs.access(path.join(path.dirname(prepared.runner), 'bin/airdrop-workspace'));
  }
  assert.equal(updates.at(-1), 1);
  assert.ok(updates.every((fraction, index) => fraction > (updates[index - 1] || 0) && fraction <= 1));
  await updater.activate(root, prepared, {
    relaunch: false,
    drain: async () => {
      const marker = JSON.parse(await fs.readFile(updater.statePaths(root).marker, 'utf8'));
      assert.equal(marker.pid, process.pid);
      calls.push('drain');
    },
    onDrained: async () => calls.push('ready'),
    control: async action => calls.push(action),
    health: async () => calls.push('health')
  });
  assert.deepEqual(calls, ['drain', 'ready', 'stop', 'start', 'health']);
  assert.equal(JSON.parse(await fs.readFile(path.join(root, 'app/server/package.json'))).version, '1.5.0');
  assert.equal(await fs.readFile(path.join(root, 'files/user.txt'), 'utf8'), 'USER DATA');
  assert.equal(await fs.readFile(path.join(root, 'config/server.env'), 'utf8'), 'SECRET');
  const journal = await updater.readJournal(root); assert.equal(journal.phase, 'complete');
  assert.equal(JSON.parse(await fs.readFile(path.join(journal.backup, 'server/package.json'))).version, '1.4.0');
  assert.equal((await fs.stat(path.join(root, 'app/desktop/Airdrop'))).mode & 0o777, 0o755);
  assert.equal((await fs.stat(path.join(root, 'app/ui/index.html'))).mode & 0o777, 0o644);
  assert.equal(await fs.readFile(path.join(root, 'app/ui/örnek.txt'), 'utf8'), 'Türkçe');
  assert.deepEqual(await fs.readdir(path.join(root, 'app/ui/empty')), []);
  await assert.rejects(fs.access(updater.statePaths(root).marker));
  if (prepared.rustTransaction) assert.equal(await updater.recover(root), false);
});
test('invalid package length, checksums, ZIP entries and package versions never replace the app', async t => {
  for (const options of [{ corrupt: true }, { body: 'short' }, { body: 'oversize' }, { unsafe: true }, { symlink: true }, { packedVersion: '1.5.1' }]) {
    const root = await fixture(t), { fetcher } = await packageFixture(t, options);
    const release = await updater.check('1.4.0', { fetcher, arch: 'x64' });
    await assert.rejects(updater.prepare(root, release, { fetcher }), /size|checksum|Unsafe|version does not match/);
    assert.equal(JSON.parse(await fs.readFile(path.join(root, 'app/server/package.json'))).version, '1.4.0');
    await assert.rejects(fs.access(path.join(root, 'outside')), { code: 'ENOENT' });
    assert.equal((await fs.readdir(root)).some(name => name.startsWith('.app-update-')), false);
  }
});
test('health failure rolls back and denied authorization preserves the original app', async t => {
  for (const denied of [false, true]) {
    const root = await fixture(t), { fetcher } = await packageFixture(t);
    const prepared = await updater.prepare(root, await updater.check('1.4.0', { fetcher, arch: 'x64' }), { fetcher });
    await assert.rejects(updater.activate(root, prepared, { relaunch: false, control: async () => { if (denied) throw new Error('Authorization canceled'); }, health: async () => { throw new Error('health failed'); } }), /Authorization|health/);
    assert.equal(JSON.parse(await fs.readFile(path.join(root, 'app/server/package.json'))).version, '1.4.0');
    assert.equal((await updater.readJournal(root)).phase, 'rolled-back');
    await assert.rejects(fs.access(updater.statePaths(root).marker));
  }
});
test('recovery restores a backup after interruption between directory replacements', async t => {
  const root = await fixture(t); const id = crypto.randomUUID(); const stage = await fs.mkdtemp(path.join(root, '.app-update-'));
  if (process.env.AIRDROP_TEST_RUST_WORKSPACE) {
    const recovery = path.join(updater.statePaths(root).state, 'runner/bin');
    await fs.mkdir(recovery, { recursive: true });
    await fs.copyFile(process.env.AIRDROP_TEST_RUST_WORKSPACE, path.join(recovery, 'airdrop-workspace'));
  }
  const backup = path.join(root, 'backups', `app-${id}`); await fs.mkdir(path.dirname(backup)); await fs.rename(path.join(root, 'app'), backup);
  await fs.mkdir(path.join(root, 'state/updates'), { recursive: true });
  await fs.writeFile(updater.statePaths(root).journal, JSON.stringify({ id, root, stage, backup, phase: 'stopped' }));
  const calls = []; const control = async action => calls.push(action);
  await fs.writeFile(updater.statePaths(root).marker, JSON.stringify({ pid: process.ppid }));
  await assert.rejects(updater.recover(root, { control }), /already running/);
  assert.deepEqual(calls, []);
  await fs.writeFile(updater.statePaths(root).marker, JSON.stringify({ pid: 2147483647 }));
  assert.equal(await updater.recover(root, { control }), true);
  assert.deepEqual(calls, ['stop', 'start']); assert.equal((await updater.readJournal(root)).phase, 'rolled-back');
  assert.equal(JSON.parse(await fs.readFile(path.join(root, 'app/server/package.json'))).version, '1.4.0');
});
test('maintenance denies new mutations and drains existing leases before activation', async t => {
  const root = await fixture(t); const release = await maintenance.acquire(root);
  await fs.writeFile(updater.statePaths(root).marker, '{}');
  await assert.rejects(maintenance.acquire(root), /updating/);
  await assert.rejects(maintenance.drain(root, 5), /Transfers/);
  await release(); await maintenance.drain(root, 5);
  await fs.unlink(updater.statePaths(root).marker);
  const next = await maintenance.acquire(root); await next();
});

test('updater waits for Rust upload jobs and rejects new writes while the marker exists', {
  skip: !process.env.AIRDROP_TEST_RUST_HTTP,
  timeout: 10000
}, async t => {
  const { spawn } = require('node:child_process');
  const { once } = require('node:events');
  const root = await fixture(t);
  const share = path.join(root, 'files');
  const child = spawn(process.env.AIRDROP_TEST_RUST_HTTP, [share, '0'], {
    env: { ...process.env, AIRDROP_MAINTENANCE_ROOT: root },
    stdio: ['ignore', 'pipe', 'inherit']
  });
  const exited = once(child, 'exit');
  t.after(async () => { child.kill(); await exited; });
  const base = await Promise.race([
    once(child.stdout, 'data').then(([data]) => data.toString().trim().replace('Listening on ', '')),
    exited.then(() => { throw Error('Rust HTTP service exited during startup'); })
  ]);
  const startUpload = name => {
    const request = http.request(base + '/files/' + name, {
      method: 'PUT', headers: { 'Content-Length': 8 }
    });
    t.after(() => request.destroy());
    const response = once(request, 'response').then(async ([incoming]) => {
      for await (const _chunk of incoming) { /* Consume the response. */ }
      return incoming.statusCode;
    });
    response.catch(() => {});
    request.write('half');
    return { request, response };
  };
  const leases = path.join(root, 'state/operations');
  const waitForWorker = async () => {
    const until = Date.now() + 3000;
    while (true) {
      const pending = await fs.readdir(leases).catch(error => {
        if (error.code === 'ENOENT') return [];
        throw error;
      });
      const staged = (await fs.readdir(share)).some(name => name.startsWith('.airdrop-'));
      if (staged && pending.some(name => name.startsWith(child.pid + '-'))) return;
      assert.ok(Date.now() < until, 'Rust upload did not register a lease and stage the file');
      await new Promise(resolve => setTimeout(resolve, 10));
    }
  };

  const { request: upload, response } = startUpload('in-progress.txt');
  await waitForWorker();
  const { marker } = updater.statePaths(root);
  await fs.writeFile(marker, '{}');
  await assert.rejects(maintenance.drain(root, 0), /Transfers are still running/);
  const blocked = await fetch(base + '/files/blocked.txt', { method: 'PUT', body: 'no' });
  assert.equal(blocked.status, 503);
  assert.deepEqual(await blocked.json(), { error: 'Airdrop is updating. Try again shortly.' });

  const { dev, ino } = await fs.stat(share, { bigint: true });
  const listing = await fetch(base + '/internal/folders', { headers: { 'x-airdrop-workspace': `${dev}:${ino}` } });
  assert.equal(listing.status, 200);
  assert.deepEqual((await listing.json()).entries.map(entry => entry.name), ['user.txt']);

  upload.end('done');
  assert.equal(await response, 201);
  await maintenance.drain(root, 0);
  assert.deepEqual(await fs.readdir(leases), []);
  assert.equal(await fs.readFile(path.join(share, 'in-progress.txt'), 'utf8'), 'halfdone');
  await assert.rejects(fs.access(path.join(share, 'blocked.txt')), { code: 'ENOENT' });

  await fs.unlink(marker);
  const accepted = await fetch(base + '/files/after.txt', { method: 'PUT', body: 'ok' });
  assert.equal(accepted.status, 201);
  await accepted.text();

  const aborted = startUpload('aborted.txt');
  await waitForWorker();
  await fs.writeFile(marker, '{}');
  await assert.rejects(maintenance.drain(root, 0), /Transfers are still running/);
  aborted.request.destroy();
  await assert.rejects(aborted.response);
  await maintenance.drain(root, 2000);
  assert.deepEqual(await fs.readdir(leases), []);
  assert.deepEqual((await fs.readdir(share)).sort(), ['after.txt', 'in-progress.txt', 'user.txt']);
});
