'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const {spawnSync} = require('node:child_process');
const JSZip = require('jszip');

async function fixture(t) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-managed-cli-'));
  t.after(() => fs.rm(root, {recursive:true, force:true}));
  const code = path.join(root, 'code');
  const server = path.join(code, 'server');
  await fs.mkdir(path.join(server, 'scripts'), {recursive:true});
  await fs.copyFile(path.resolve('scripts/managed-runtime.js'), path.join(server, 'scripts/managed-runtime.js'));
  await fs.copyFile(path.resolve('package.json'), path.join(server, 'package.json'));
  for (const directory of ['bin', 'lib']) await fs.symlink(path.resolve(directory), path.join(server, directory));
  await fs.writeFile(path.join(code, 'distribution.json'), JSON.stringify({source:'snap'}));
  const common = path.join(root, 'snap-common');
  const share = path.join(common, 'airdrop/files');
  const run = (args, overrides = {}) => spawnSync(process.execPath, [path.join(server, 'scripts/managed-runtime.js'), 'cli', ...args], {
    cwd:root, encoding:'utf8', timeout:10000,
    env:{...process.env, SNAP_USER_COMMON:common, WATCH_DIR:share, ...overrides}
  });
  return { root, code, common, share, run };
}

test('managed Snap CLI forwards help, exit status, file arguments and ZIP options', async t => {
  const { root, common, share, run } = await fixture(t);
  const help = run(['--help']);
  assert.equal(help.status, 0, help.stderr);
  assert.match(help.stdout, /Usage: airdrop/);
  const usage = run([]);
  assert.equal(usage.status, 2, usage.stderr);
  assert.match(usage.stdout, /Usage: airdrop/);
  await assert.rejects(fs.access(common), {code:'ENOENT'});

  await fs.mkdir(share, {recursive:true});
  const source = path.join(root, 'file with spaces.txt');
  await fs.writeFile(source, 'forwarded payload');
  const sent = run(['--', source]);
  assert.equal(sent.status, 0, sent.stderr);
  assert.equal(await fs.readFile(path.join(share, path.basename(source)), 'utf8'), 'forwarded payload');
  const zipped = run(['--zip', '--', source]);
  assert.equal(zipped.status, 0, zipped.stderr);
  const archive = (await fs.readdir(share)).find(name => name.endsWith('.zip'));
  assert.ok(archive);
  const zip = await JSZip.loadAsync(await fs.readFile(path.join(share, archive)));
  assert.equal(await zip.file(path.basename(source)).async('string'), 'forwarded payload');
});

test('managed Rust CLI uses the configured workspace, update lock and clipboard', {
  skip: !process.env.AIRDROP_TEST_RUST_CLI
}, async t => {
  const { root, code, common, run } = await fixture(t);
  const install = path.join(common, 'airdrop');
  const binaries = path.join(code, 'desktop/resources/app/core/bin');
  const utilities = path.join(root, 'utilities');
  const share = path.join(root, 'configured share');
  const clipboardCopy = path.join(root, 'clipboard-copy.txt');
  const input = path.join(root, 'local file.txt');
  await fs.mkdir(binaries, { recursive: true });
  await fs.copyFile(process.env.AIRDROP_TEST_RUST_CLI, path.join(binaries, 'airdrop'));
  await fs.mkdir(path.join(install, 'config'), { recursive: true });
  await fs.writeFile(path.join(install, 'config/server.env'), `WATCH_DIR="${share}"\n`);
  await fs.writeFile(input, 'desktop payload');
  await fs.mkdir(utilities);
  await fs.writeFile(path.join(utilities, 'wl-paste'), '#!/bin/sh\nprintf "%s" "İstanbul 👋"\n', {mode:0o700});
  await fs.writeFile(path.join(utilities, 'wl-copy'), '#!/bin/sh\ncat > "$AIRDROP_TEST_CLIPBOARD_COPY"\n', {mode:0o700});
  const options = { WATCH_DIR:undefined, AIRDROP_ENV_FILE:undefined, AIRDROP_MAINTENANCE_ROOT:undefined, PATH:utilities + path.delimiter + process.env.PATH,
    XDG_SESSION_TYPE:'wayland', AIRDROP_TEST_CLIPBOARD_COPY:clipboardCopy };
  const send = run(['--', path.basename(input)], options);
  assert.equal(send.status, 0, send.stderr);
  assert.equal(await fs.readFile(path.join(share, path.basename(input)), 'utf8'), 'desktop payload');
  const zipped = run(['--zip', '--', input], options);
  assert.equal(zipped.status, 0, zipped.stderr);
  const archive = (await fs.readdir(share)).find(name => name.endsWith('.zip'));
  const zip = await JSZip.loadAsync(await fs.readFile(path.join(share, archive)));
  assert.equal(await zip.file(path.basename(input)).async('string'), 'desktop payload');
  const lock = path.join(install, 'state/update-lock.json');
  await fs.writeFile(lock, '{}');
  const blocked = run(['paste-clipboard'], options);
  assert.equal(blocked.status, 1);
  assert.match(blocked.stderr, /Airdrop is updating/);
  await fs.unlink(lock);
  const paste = run(['paste-clipboard'], options);
  assert.equal(paste.status, 0, paste.stderr);
  assert.equal(await fs.readFile(path.join(share, '.clipboard.txt'), 'utf8'), 'İstanbul 👋');
  const copy = run(['copy-clipboard'], options);
  assert.equal(copy.status, 0, copy.stderr);
  assert.equal(await fs.readFile(clipboardCopy, 'utf8'), 'İstanbul 👋');
  const setup = run(['setup', '--invalid'], options);
  assert.equal(setup.status, 1);
  assert.match(setup.stderr, /Usage: airdrop setup/);
});
