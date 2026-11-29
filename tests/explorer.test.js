'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const { Readable, PassThrough } = require('node:stream');
const JSZip = require('jszip');
const explorer = require('../lib/explorer');
const { createServer } = require('../push-server');
async function fixture(t) {
  const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-explorer-'));
  const root = path.join(temp, 'files'); await fs.mkdir(root);
  t.after(() => fs.rm(temp, { recursive: true, force: true }));
  return { temp, root };
}
async function bytes(stream) { const chunks = []; for await (const chunk of stream) chunks.push(chunk); return Buffer.concat(chunks); }
test('nested folders, uploads, copy, recursive download and persistent trash restore without overwriting', async t => {
  const { root } = await fixture(t);
  await explorer.mkdir(root, '', 'Belgeler'); await explorer.mkdir(root, 'Belgeler', 'İç');
  await explorer.upload(root, 'Belgeler/İç', 'ü,a.txt', Readable.from('İstanbul 👋'));
  assert.equal((await explorer.list(root, 'Belgeler/İç'))[0].path, 'Belgeler/İç/ü,a.txt');
  await explorer.copy(root, '', ['Belgeler'], 'Kopya');
  assert.equal(await fs.readFile(path.join(root, 'Kopya/Belgeler/İç/ü,a.txt'), 'utf8'), 'İstanbul 👋');
  assert.equal(await fs.readFile(path.join(root, 'Belgeler/İç/ü,a.txt'), 'utf8'), 'İstanbul 👋');
  const result = await explorer.download(root, ['Kopya']);
  const archive = await JSZip.loadAsync(await bytes(result.stream));
  assert.equal(await archive.file('Kopya/Belgeler/İç/ü,a.txt').async('string'), 'İstanbul 👋');
  const removed = await explorer.trash(root, ['Belgeler', 'Belgeler/İç']); assert.equal(removed.length, 1); assert.equal(removed[0].ok, true);
  assert.deepEqual((await explorer.list(root)).map(file => file.name), ['Kopya']);
  assert.equal((await explorer.trashList(root))[0].path, 'Belgeler');
  await explorer.mkdir(root, '', 'Belgeler');
  const restored = await explorer.restore(root, removed[0].id); assert.equal(restored.name, 'Belgeler (1)');
  assert.equal(await fs.readFile(path.join(root, restored.name, 'İç/ü,a.txt'), 'utf8'), 'İstanbul 👋');
  assert.equal((await explorer.trashList(root)).length, 0);
});
test('every explorer operation rejects root escapes and intermediate links', async t => {
  const { root, temp } = await fixture(t); const outside = path.join(temp, 'private'); await fs.mkdir(outside); await fs.writeFile(path.join(outside, 'secret'), 'PRIVATE');
  await fs.symlink(outside, path.join(root, 'link')); await fs.writeFile(path.join(root, 'safe.txt'), 'safe');
  for (const unsafe of ['../private', '/etc', 'a/../b', 'a//b', 'link', 'link/sub', 'a\\b', '.airdrop-trash']) {
    await assert.rejects(explorer.list(root, unsafe));
    await assert.rejects(explorer.mkdir(root, unsafe, 'bad'));
    await assert.rejects(explorer.upload(root, unsafe, 'bad.txt', Readable.from('bad')));
    await assert.rejects(explorer.copy(root, unsafe, ['safe.txt'], 'bad'));
  }
  for (const unsafe of ['../private/secret', '/etc/passwd', 'link/secret', 'link']) {
    await assert.rejects(explorer.download(root, [unsafe]));
    await assert.rejects(explorer.copy(root, '', [unsafe], 'bad'));
  }
  await assert.rejects(explorer.trash(root, ['']));
  await assert.rejects(explorer.restore(root, '../private'));
  assert.equal(await fs.readFile(path.join(outside, 'secret'), 'utf8'), 'PRIVATE');
  assert.deepEqual(await fs.readdir(outside), ['secret']);
});
test('opening a file passes only a regular shared file to the system opener', async t => {
  const { root, temp } = await fixture(t);
  await explorer.mkdir(root, '', 'Belgeler');
  const file = path.join(root, 'Belgeler', 'İstanbul.txt'); await fs.writeFile(file, 'hello');
  const outside = path.join(temp, 'private.txt'); await fs.writeFile(outside, 'private');
  await fs.symlink(outside, path.join(root, 'link.txt'));
  await fs.symlink(path.dirname(outside), path.join(root, 'linked-folder'));
  const opened = [];
  const open = target => { opened.push(target); return 'opened'; };
  assert.equal(await explorer.openFile(root, 'Belgeler/İstanbul.txt', open), 'opened');
  assert.deepEqual(opened, [file]);
  for (const unsafe of ['', '../private.txt', outside, 'link.txt', 'linked-folder/private.txt', 'Belgeler', '.airdrop-trash/item', 'missing.txt']) {
    await assert.rejects(explorer.openFile(root, unsafe, open));
  }
  assert.deepEqual(opened, [file]);
  await assert.rejects(explorer.openFile(root, 'Belgeler/İstanbul.txt', () => { throw new Error('No application available'); }), /No application available/);
});
test('in-flight upload stays on its opened directory when its name becomes an outside symlink', async t => {
  const { root, temp } = await fixture(t); await explorer.mkdir(root, '', 'target');
  const outside = path.join(temp, 'outside'); await fs.mkdir(outside);
  const input = new PassThrough(); const pending = explorer.upload(root, 'target', 'race.txt', input);
  input.write('first');
  for (let i = 0; i < 100; i++) { if ((await fs.readdir(path.join(root, 'target'))).some(name => name.startsWith('.airdrop-'))) break; await new Promise(resolve => setTimeout(resolve, 5)); }
  await fs.rename(path.join(root, 'target'), path.join(root, 'original'));
  await fs.symlink(outside, path.join(root, 'target')); input.end('last');
  await pending;
  assert.deepEqual(await fs.readdir(outside), []);
  assert.equal(await fs.readFile(path.join(root, 'original/race.txt'), 'utf8'), 'firstlast');
});
test('explorer HTTP routes preserve legacy routes and return direct files or recursive ZIPs', async t => {
  const { root, temp } = await fixture(t);
  const service = createServer({ watchDir: root, stateDir: path.join(temp, 'state'), watch: false });
  const server = service.app.listen(0, '127.0.0.1'); await new Promise(resolve => server.once('listening', resolve));
  t.after(async () => { service.close(); server.closeAllConnections(); await new Promise(resolve => server.close(resolve)); });
  const base = `http://127.0.0.1:${server.address().port}`;
  const post = (route, body) => fetch(base + '/explorer' + route, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  assert.equal((await post('/directories', { name: 'folder' })).status, 201);
  assert.equal((await fetch(base + '/explorer/file?directory=folder&name=test.txt', { method: 'PUT', body: 'hello' })).status, 201);
  assert.equal((await (await fetch(base + '/explorer?directory=folder')).json()).entries[0].name, 'test.txt');
  const direct = await fetch(base + '/explorer/download?path=folder%2Ftest.txt'); assert.equal(await direct.text(), 'hello');
  const prepared=await (await post('/download',{paths:['folder/test.txt'],validateOnly:true,createTicket:true})).json();
  assert.match(prepared.ticket,/^[a-f0-9]{48}$/);
  const ticketed=await fetch(base+'/explorer/download?ticket='+prepared.ticket);assert.equal(ticketed.status,200);assert.equal(await ticketed.text(),'hello');
  assert.equal((await fetch(base+'/explorer/download?ticket='+prepared.ticket)).status,410);
  assert.equal((await post('/download',{paths:['../private'],validateOnly:true,createTicket:true})).status,400);
  const zip = await post('/download', { paths: ['folder'] }); assert.ok((await JSZip.loadAsync(await zip.arrayBuffer())).file('folder/test.txt'));
  assert.equal((await fetch(base + '/files/legacy.txt', { method: 'PUT', body: 'legacy' })).status, 201);
  assert.equal((await fetch(base + '/explorer?directory=..%2Fprivate')).status, 400);
  assert.equal((await fetch(base + '/explorer?directory=missing')).status, 404);
  const trashed = await (await post('/trash', {paths:['folder']})).json();
  const removed = await post('/trash/delete', {ids:[trashed.results[0].id]});
  assert.equal(removed.status,200);assert.deepEqual(await removed.json(),{ok:true});
  assert.deepEqual((await (await fetch(base+'/explorer/trash')).json()).entries,[]);
});
test('nested arrivals notify their relative paths and trash is silent', async t => {
  const { root, temp } = await fixture(t); const notices = [];
  const service = createServer({ watchDir: root, stateDir: path.join(temp, 'state'), watch: false, stableMs: 10, sendNotification: async (sub, data) => notices.push(JSON.parse(data)) });
  t.after(service.close); service.subscribe({ endpoint: 'https://push.example', keys: {} });
  await explorer.mkdir(root, '', 'folder'); await explorer.upload(root, 'folder', 'new.txt', Readable.from('new'));
  service.scan(100); service.scan(111); await service.idle();
  assert.equal(notices[0].fileName, 'folder/new.txt');
  await explorer.trash(root, ['folder']); service.scan(120); service.scan(140); await service.idle(); assert.equal(notices.length, 1);
});
test('move keeps same-folder files unchanged, moves without copies, and never overwrites or follows links', async t => {
 const {root,temp}=await fixture(t); await fs.mkdir(path.join(root,'target'));await fs.writeFile(path.join(root,'file.txt'),'original');
 const initial=await fs.stat(path.join(root,'file.txt'));
 assert.equal((await explorer.move(root,'',['file.txt']))[0].unchanged,true);
 assert.deepEqual((await explorer.list(root)).map(f=>f.name),['target','file.txt']);
 await explorer.move(root,'target',['file.txt']);await assert.rejects(fs.access(path.join(root,'file.txt')));
 assert.equal((await fs.stat(path.join(root,'target/file.txt'))).ino,initial.ino);
 await fs.writeFile(path.join(root,'file.txt'),'second');await assert.rejects(explorer.move(root,'target',['file.txt']),{code:'EEXIST'});
 assert.equal(await fs.readFile(path.join(root,'file.txt'),'utf8'),'second');assert.equal(await fs.readFile(path.join(root,'target/file.txt'),'utf8'),'original');
 await fs.symlink(temp,path.join(root,'outside'));await assert.rejects(explorer.move(root,'outside',['file.txt']));
 await fs.symlink(path.join(root,'file.txt'),path.join(root,'link.txt'));await assert.rejects(explorer.move(root,'target',['link.txt']));
});
test('permanent trash deletion removes only selected entries, including nested content, without following links',async t=>{
 const {root,temp}=await fixture(t);await fs.mkdir(path.join(root,'folder'));await fs.writeFile(path.join(temp,'keep'),'safe');await fs.symlink(path.join(temp,'keep'),path.join(root,'folder/link'));
 await fs.writeFile(path.join(root,'other'),'keep');const trashed=await explorer.trash(root,['folder','other']);
 await explorer.deleteTrash(root,[trashed[0].id]);assert.deepEqual((await explorer.trashList(root)).map(f=>f.name),['other']);assert.equal(await fs.readFile(path.join(temp,'keep'),'utf8'),'safe');
 await assert.rejects(explorer.deleteTrash(root,['../other']));await explorer.restore(root,trashed[1].id);
});
test('sending an existing file back to its own folder does not create a duplicate',async t=>{
 const {root}=await fixture(t);await fs.writeFile(path.join(root,'same.txt'),'same');
 const results=await require('../lib/transfer').sendFiles(root,[path.join(root,'same.txt')]);assert.equal(results[0].unchanged,true);assert.deepEqual(await fs.readdir(root),['same.txt']);
});

test('standalone Rust server exposes folders, uploads, downloads, moves, copies, trash and clipboard', {
  skip: !process.env.AIRDROP_TEST_RUST_HTTP,
  timeout: 10000
}, async t => {
  const { spawn } = require('node:child_process');
  const { once } = require('node:events');
  const { generateVAPIDKeys } = require('web-push');
  const { root, temp } = await fixture(t);
  const { publicKey, privateKey } = generateVAPIDKeys();
  const config = path.join(temp, 'server.env');
  const env = { ...process.env, AIRDROP_ENV_FILE: config };
  const settings = { AIRDROP_HOME: temp, WATCH_DIR: root, AIRDROP_STATE_DIR: path.join(temp, 'state/push'),
    AIRDROP_UI_DIR: path.resolve(__dirname, '../ui'), PORT: '0', VAPID_PUBLIC_KEY: publicKey, VAPID_PRIVATE_KEY: privateKey };
  await fs.writeFile(config, Object.entries(settings).map(([key, value]) => `${key}="${value}"`).join('\n'));
  for (const key of Object.keys(settings)) delete env[key];
  const child = spawn(process.env.AIRDROP_TEST_RUST_HTTP, ['--server'], {
    env, stdio: ['ignore', 'pipe', 'inherit']
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exit = once(child, 'exit');
      child.kill();
      const [code, signal] = await exit;
      assert.deepEqual([code, signal], [0, null]);
    }
  });
  const ready = await Promise.race([
    once(child.stdout, 'data').then(([data]) => data.toString().trim()),
    once(child, 'exit').then(([code]) => { throw Error('Rust HTTP service exited: ' + code); })
  ]);
  const port = /^Airdrop API listening on localhost:(\d+)$/.exec(ready)?.[1];
  assert.ok(port, ready);
  const base = 'http://127.0.0.1:' + port + '/push/explorer';
  const mkdir = (directory, name) => fetch(base + '/directories', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ directory, name })
  });
  const list = directory => fetch(base + '/?' + new URLSearchParams({ directory }));
  for (const [directory, name, expected] of [
    ['', 'Belgeler', 'Belgeler'],
    ['Belgeler', 'İç', 'İç'],
    ['Belgeler', 'İç', 'İç (1)']
  ]) {
    const result = await mkdir(directory, name);
    assert.equal(result.status, 201);
    assert.deepEqual(await result.json(), { name: expected, path: directory ? directory + '/' + expected : expected });
  }
  await fs.writeFile(path.join(root, 'Belgeler', 'A.txt'), 'abc');
  await fs.writeFile(path.join(root, 'Belgeler', '.hidden'), 'hidden');
  await fs.symlink(temp, path.join(root, 'Belgeler', 'outside'));
  for (const name of ['z.txt', 'ä.txt', 'B.txt']) await fs.writeFile(path.join(root, 'Belgeler', name), name);
  const files = await (await list('Belgeler')).json();
  const reference = await explorer.list(root, 'Belgeler');
  assert.deepEqual(files.entries.map(({ modified, ...entry }) => {
    assert.ok(Number.isFinite(modified));
    return entry;
  }), reference.map(({ modified, ...entry }) => entry));
  assert.equal((await list('missing')).status, 404);
  assert.equal((await list('Belgeler/outside')).status, 400);
  assert.equal((await mkdir('Belgeler/outside', 'blocked')).status, 400);
  assert.equal((await mkdir('Belgeler', '..')).status, 400);
  assert.equal((await list('Belgeler/İç')).status, 200);
  const ambiguous = new URLSearchParams({ 'directory[]': 'Belgeler', name: 'ambiguous.txt' });
  assert.equal((await fetch(base + '/file?' + ambiguous, { method: 'PUT', body: 'blocked' })).status, 400);
  const response = await fetch(base + '/file?' + new URLSearchParams({ directory: 'Belgeler/İç', name: 'not.txt' }), {
    method: 'PUT', body: 'merhaba'
  });
  assert.deepEqual(await response.json(), { name: 'not.txt', size: 7, directory: 'Belgeler/İç' });
  const document = 'Belgeler/İç/ü.txt';
  await fs.writeFile(path.join(root, document), Buffer.from([0, 128, 255]));
  const download = query => fetch(base + '/download?' + new URLSearchParams(query));
  const direct = await download({ path: document });
  assert.equal(direct.status, 200);
  assert.match(direct.headers.get('content-disposition'), /^attachment;/);
  assert.equal(direct.headers.get('content-type'), 'application/octet-stream');
  assert.deepEqual(Buffer.from(await direct.arrayBuffer()), Buffer.from([0, 128, 255]));
  const post = body => fetch(base + '/download', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body)
  });
  assert.deepEqual(Buffer.from(await (await post({ paths: [document] })).arrayBuffer()), Buffer.from([0, 128, 255]));
  const prepare = paths => post({ paths, validateOnly: true, createTicket: true });
  const prepared = await prepare([document]);
  assert.equal(prepared.status, 200);
  assert.equal(prepared.headers.get('cache-control'), 'no-store');
  const { ticket } = await prepared.json();
  assert.match(ticket, /^[a-f0-9]{48}$/);
  const concurrent = await Promise.all([download({ ticket }), download({ ticket })]);
  const received = concurrent.find(response => response.status === 200);
  const consumed = concurrent.find(response => response.status === 410);
  assert.ok(received && consumed);
  assert.equal(received.headers.get('cache-control'), 'no-store');
  assert.deepEqual(Buffer.from(await received.arrayBuffer()), Buffer.from([0, 128, 255]));
  assert.deepEqual(await consumed.json(), { error: 'This download expired. Select Download again.' });
  const changed = 'Belgeler/İç/changed.txt';
  await fs.writeFile(path.join(root, changed), 'original');
  const { ticket: changedTicket } = await (await prepare([changed])).json();
  await fs.unlink(path.join(root, changed));
  await fs.symlink(path.join(root, document), path.join(root, changed));
  assert.equal((await download({ ticket: changedTicket })).status, 400);
  assert.equal((await download({ ticket: changedTicket })).status, 410);
  await fs.unlink(path.join(root, changed));
  const missing = await download({ path: 'Belgeler/İç/missing.txt' });
  assert.equal(missing.status, 404);
  assert.deepEqual(await missing.json(), { error: 'Shared file not found' });
  assert.equal((await download({ path: 'Belgeler/outside' })).status, 400);
  const archive = await download({ path: 'Belgeler/İç' });
  assert.equal(archive.headers.get('content-type'), 'application/zip');
  assert.ok((await JSZip.loadAsync(await archive.arrayBuffer())).file(document));
  const multi = await post({ paths: ['Belgeler/İç', document, 'Belgeler/A.txt', 'Belgeler/A.txt'] });
  assert.equal(multi.status, 200);
  assert.match(multi.headers.get('content-disposition'), /airdrop-\d+\.zip/);
  const zip = await JSZip.loadAsync(await multi.arrayBuffer());
  assert.deepEqual(await zip.file(document).async('nodebuffer'), Buffer.from([0, 128, 255]));
  assert.equal(await zip.file('Belgeler/A.txt').async('string'), 'abc');
  assert.equal((await download({ path: 'Belgeler' })).status, 400);
  await fs.rm(path.join(root, 'Belgeler', 'outside'));
  const withHidden = await JSZip.loadAsync(await (await download({ path: 'Belgeler' })).arrayBuffer());
  assert.equal(withHidden.file('Belgeler/.hidden'), null);
  assert.ok(withHidden.files['Belgeler/İç (1)/'].dir);
  const move = (directory, paths) => fetch(base + '/move', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ directory, paths })
  });
  const original = await fs.stat(path.join(root, document));
  const unchanged = await move('Belgeler/İç', [document, document]);
  assert.deepEqual(await unchanged.json(), [{ path: document, unchanged: true }]);
  const moved = await move('Belgeler/İç (1)', [document]);
  assert.deepEqual(await moved.json(), [{ path: 'Belgeler/İç (1)/ü.txt', unchanged: false }]);
  const newPath = path.join(root, 'Belgeler/İç (1)/ü.txt');
  assert.equal((await fs.stat(newPath)).ino, original.ino);
  await assert.rejects(fs.stat(path.join(root, document)), { code: 'ENOENT' });
  await fs.writeFile(path.join(root, document), 'new');
  const conflict = await move('Belgeler/İç (1)', [document]);
  assert.equal(conflict.status, 409);
  assert.deepEqual(await conflict.json(), { error: 'A file with this name already exists' });
  assert.equal(await fs.readFile(path.join(root, document), 'utf8'), 'new');
  assert.deepEqual(await fs.readFile(newPath), Buffer.from([0,128,255]));
  await fs.symlink(temp, path.join(root, 'Belgeler', 'outside'));
  assert.equal((await move('Belgeler/İç (1)', ['Belgeler/outside'])).status, 400);
  assert.equal((await move('Belgeler/outside', [document])).status, 400);
  assert.equal((await move('Belgeler/İç (1)', ['Belgeler/İç'])).status, 400);

  const copy = (directory, paths, name) => fetch(base + '/copy', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ directory, paths, name })
  });
  const copies = await Promise.all([copy('', ['Belgeler/İç', document], 'Kopya'), copy('', ['Belgeler/İç', document], 'Kopya')]);
  const names = [];
  for (const copyResponse of copies) {
    assert.equal(copyResponse.status, 201);
    const result = await copyResponse.json();
    assert.equal(result.path, result.name);
    names.push(result.name);
    assert.equal(await fs.readFile(path.join(root, result.name, 'İç', 'ü.txt'), 'utf8'), 'new');
  }
  assert.deepEqual(names.sort(), ['Kopya', 'Kopya (1)']);
  const failedCopy = await copy('', [document, 'Belgeler/İç (1)/ü.txt'], 'Hatalı');
  assert.equal(failedCopy.status, 409);
  assert.deepEqual(await failedCopy.json(), { error: 'Selected items have conflicting names' });
  const rootFiles = await fs.readdir(root);
  assert.ok(!rootFiles.includes('Hatalı') && !rootFiles.some(name => name.startsWith('.airdrop-copy-')));
  assert.equal((await copy('', ['Belgeler/outside'], 'Bağlantı')).status, 400);
  const trashRequest = (route, body) => fetch(base + '/trash' + route, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body)
  });
  await fs.writeFile(path.join(root, 'Belgeler', 'eski.txt'), 'legacy bytes');
  const [legacy] = await explorer.trash(root, ['Belgeler/eski.txt']);
  assert.equal(legacy.ok, true);
  const trashList = () => fetch(base + '/trash').then(response => response.json());
  assert.deepEqual((await trashList()).entries.map(entry => entry.id), [legacy.id]);
  await fs.writeFile(path.join(root, 'Belgeler', 'eski.txt'), 'new bytes');
  const restored = await trashRequest('/' + legacy.id + '/restore', {});
  assert.equal(restored.status, 200);
  assert.deepEqual(await restored.json(), { name: 'eski (1).txt', path: 'Belgeler/eski (1).txt' });
  assert.equal(await fs.readFile(path.join(root, 'Belgeler/eski (1).txt'), 'utf8'), 'legacy bytes');
  assert.equal(await fs.readFile(path.join(root, 'Belgeler/eski.txt'), 'utf8'), 'new bytes');
  assert.equal((await trashRequest('/' + legacy.id + '/restore', {})).status, 404);

  const trashed = await trashRequest('', { paths: ['Kopya', 'Kopya (1)', 'Belgeler/outside'] });
  const { results } = await trashed.json();
  assert.deepEqual(results.map(record => record.ok), [true, true, false]);
  assert.equal(results[0].type, 'directory');
  assert.deepEqual(new Set((await explorer.trashList(root)).map(entry => entry.id)), new Set(results.slice(0, 2).map(entry => entry.id)));
  const oldRestore = await explorer.restore(root, results[0].id);
  assert.equal(oldRestore.path, 'Kopya');
  assert.equal(await fs.readFile(path.join(root, 'Kopya/İç/ü.txt'), 'utf8'), 'new');
  await fs.writeFile(path.join(temp, 'external.txt'), 'keep');
  await fs.symlink(path.join(temp, 'external.txt'), path.join(root, '.airdrop-trash', results[1].id, 'item', 'outside'));
  const deleted = await trashRequest('/delete', { ids: [results[1].id, results[1].id] });
  assert.deepEqual(await deleted.json(), { ok: true });
  assert.equal(await fs.readFile(path.join(temp, 'external.txt'), 'utf8'), 'keep');
  assert.deepEqual((await trashList()).entries, []);
  assert.equal((await trashRequest('/delete', { ids: ['../Belgeler'] })).status, 400);
  const clipboard = 'http://127.0.0.1:' + port + '/.clipboard.txt';
  const { readSharedClipboard, writeSharedClipboard } = require('../desktop/clipboard');
  const put = (body, headers) => fetch(clipboard, { method: 'PUT', body, headers });
  assert.equal((await fetch(clipboard)).status, 404);
  await writeSharedClipboard(root, 'Masaüstü → tarayıcı');
  const copied = await fetch(clipboard + '?t=1');
  assert.equal(copied.headers.get('cache-control'), 'no-store');
  assert.equal(await copied.text(), 'Masaüstü → tarayıcı');
  const head = await fetch(clipboard, { method: 'HEAD' });
  assert.equal(Number(head.headers.get('content-length')), Buffer.byteLength('Masaüstü → tarayıcı'));
  assert.equal(await head.text(), '');
  assert.equal((await put('Tarayıcı → masaüstü')).status, 201);
  assert.equal(await readSharedClipboard(root), 'Tarayıcı → masaüstü');
  assert.equal((await put('x'.repeat(1024 * 1024 + 1))).status, 413);
  assert.equal((await put(Buffer.from([255]))).status, 400);
  assert.equal((await put('foreign', { Origin: 'https://unrelated.invalid' })).status, 403);
  assert.equal(await readSharedClipboard(root), 'Tarayıcı → masaüstü');
  assert.equal((await fetch(clipboard, { method: 'DELETE' })).status, 204);
  assert.equal(await readSharedClipboard(root), null);
  await fs.symlink(path.join(temp, 'external.txt'), path.join(root, '.clipboard.txt'));
  assert.equal((await fetch(clipboard)).status, 400);
  assert.equal((await put('new clipboard')).status, 201);
  assert.equal(await fs.readFile(path.join(temp, 'external.txt'), 'utf8'), 'keep');
  assert.equal(await readSharedClipboard(root), 'new clipboard');
  const archiveEndpoint = 'http://127.0.0.1:' + port + '/push/archive';
  const zipRequest = options => fetch(archiveEndpoint, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(options)
  });
  await fs.writeFile(path.join(root, 'ü,a.txt'), 'arşiv');
  const checked = await zipRequest({ files: ['ü,a.txt'], validateOnly: true });
  assert.deepEqual(await checked.json(), { ok: true });
  const legacyZip = await zipRequest({ files: ['ü,a.txt'] });
  assert.equal(legacyZip.headers.get('content-type'), 'application/zip');
  assert.match(legacyZip.headers.get('content-disposition'), /airdrop-\d{8}-\d{6}\.zip/);
  assert.equal(await (await JSZip.loadAsync(await legacyZip.arrayBuffer())).file('ü,a.txt').async('string'), 'arşiv');
  const form = await fetch(archiveEndpoint, { method: 'POST', body: new URLSearchParams({ files: JSON.stringify(['ü,a.txt']) }) });
  assert.equal(await (await JSZip.loadAsync(await form.arrayBuffer())).file('ü,a.txt').async('string'), 'arşiv');
  assert.equal((await zipRequest({ files: ['ü,a.txt', 'ü,a.txt'] })).status, 400);
  assert.equal((await zipRequest({ files: ['Belgeler'] })).status, 400);
  assert.equal((await zipRequest({ files: ['missing.txt'] })).status, 404);
  const invalidTicket = await post({ paths: ['missing.txt'], validateOnly: true, createTicket: true });
  assert.equal(invalidTicket.status, 404);
  assert.deepEqual(await invalidTicket.json(), { error: 'Shared file not found' });
});
