'use strict';
const fs = require('node:fs');
const fsp = fs.promises;
const path = require('node:path');
const crypto = require('node:crypto');
const { pipeline } = require('node:stream/promises');
const { Readable, Transform } = require('node:stream');
const { execFile, spawn } = require('node:child_process');
const { createInterface } = require('node:readline');
const { promisify } = require('node:util');
const exec = promisify(execFile);
const REPOSITORY = 'fluffydisk/airdrop-linux';
const FEED = `https://api.github.com/repos/${REPOSITORY}/releases/latest`;
function version(value) { if (typeof value !== 'string' || !/^\d+\.\d+\.\d+$/.test(value)) throw new Error('Invalid stable release version'); return value.split('.').map(Number); }
function newer(a, b) { const av = version(a), bv = version(b); for (let i = 0; i < 3; i++) { if (av[i] !== bv[i]) return av[i] > bv[i]; } return false; }
function assetUrl(value, tag, name) {
  const expected = `https://github.com/${REPOSITORY}/releases/download/${tag}/${name}`;
  if (value !== expected) throw new Error('Unexpected update asset URL');
  return value;
}
async function json(url, fetcher = fetch) {
  const response = await fetcher(url, { headers: { Accept: 'application/vnd.github+json' }, signal: AbortSignal.timeout(30000) });
  if (!response.ok) throw new Error(`Update server returned HTTP ${response.status}`);
  const text = await response.text(); if (Buffer.byteLength(text) > 1024 * 1024) throw new Error('Update metadata is too large');
  return JSON.parse(text);
}
async function check(current, { fetcher = fetch, arch = process.arch, metadataOnly = false } = {}) {
  version(current);
  const response = await fetcher(FEED, { headers: { Accept: 'application/vnd.github+json' }, signal: AbortSignal.timeout(30000) });
  if (response.status === 404) return { status: 'current', current, message: `Airdrop ${current}. No stable release has been published yet.` };
  if (!response.ok) throw new Error(`Update check failed (HTTP ${response.status})`);
  const release = await response.json(); const target = String(release.tag_name || '').replace(/^v/, '');
  if (release.draft || release.prerelease || !newer(target, current)) return { status: 'current', current, message: `Airdrop ${current} is up to date.` };
  if (release.tag_name !== `v${target}`) throw new Error('Invalid stable release tag');
  const details = { releaseUrl: `https://github.com/${REPOSITORY}/releases/tag/v${target}`, notes: typeof release.body === 'string' ? release.body.slice(0, 16000) : '' };
  // Package managers own their repositories and may publish after GitHub. This
  // is release discovery only; it never asserts that a repository has caught up.
  if (metadataOnly) return { status: 'available', current, version: target, ...details, message: `Airdrop ${target} has been released. Check your package manager for availability.` };
  const manifestAsset = release.assets?.find(asset => asset.name === 'airdrop-update.json');
  if (!manifestAsset) throw new Error('This release has no application update packages yet.');
  const manifest = await json(assetUrl(manifestAsset.browser_download_url, release.tag_name, manifestAsset.name), fetcher);
  if (manifest.version !== target) throw new Error('Release version does not match its manifest');
  version(manifest.minimumNode);
  const pkg = manifest.packages?.[arch];
  if (!pkg || !['x64', 'arm64'].includes(arch)) throw new Error('No update package for this CPU architecture');
  if (pkg.name !== `airdrop-linux-${arch}-${target}.zip` || !/^[0-9a-f]{64}$/.test(pkg.sha256) || !Number.isSafeInteger(pkg.size) || pkg.size <= 0 || pkg.size > 1024 ** 3) throw new Error('Invalid update package metadata');
  const asset = release.assets.find(asset => asset.name === pkg.name);
  if (!asset || asset.size !== pkg.size) throw new Error('Release package is missing or incomplete');
  let appImage;
  const image = manifest.appImages?.[arch];
  if (image) {
    const suffix = arch === 'x64' ? 'x86_64' : 'aarch64';
    const imageAsset = release.assets.find(asset => asset.name === image.name);
    if (image.name !== `Airdrop-${target}-${suffix}.AppImage` || !/^[0-9a-f]{64}$/.test(image.sha256) || !Number.isSafeInteger(image.size) || image.size <= 0 || image.size > 1024 ** 3 || !imageAsset || imageAsset.size !== image.size) throw new Error('Invalid AppImage release metadata');
    appImage = { ...image, url: assetUrl(imageAsset.browser_download_url, release.tag_name, image.name) };
  }
  return { status: 'available', current, version: target, appImage, ...details, message: `Airdrop ${target} is available (installed: ${current}).`, package: { ...pkg, url: assetUrl(asset.browser_download_url, release.tag_name, pkg.name) }, minimumNode: manifest.minimumNode };
}
async function syncDirectory(directory) {
  const handle = await fsp.open(directory, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY);
  try { await handle.sync(); } finally { await handle.close(); }
}
async function atomicJSON(file, value) {
  await fsp.mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const temp = file + '.' + crypto.randomUUID();
  const handle = await fsp.open(temp, 'wx', 0o600);
  try { await handle.writeFile(JSON.stringify(value)); await handle.sync(); }
  finally { await handle.close(); }
  await fsp.rename(temp, file); await syncDirectory(path.dirname(file));
}
function statePaths(root) { return { state: path.join(root, 'state/updates'), journal: path.join(root, 'state/updates/transaction.json'), marker: path.join(root, 'state/update-lock.json') }; }
async function safeRoot(root) { const stat = await fsp.lstat(root); if (!stat.isDirectory() || stat.isSymbolicLink() || await fsp.realpath(root) !== root) throw new Error('Updates require a real application root'); }

function installedWorker(root) {
  return require('./rust-runtime').bundledRustBinary(path.join(root, 'app/desktop/resources/app/core'), 'airdrop-workspace');
}
function runnerDirectory(root) { return path.join(statePaths(root).state, 'runner'); }
async function copyWorker(root, worker) {
  const directory = path.join(runnerDirectory(root), 'bin');
  await fsp.mkdir(directory, { recursive: true, mode: 0o700 });
  await safeRoot(directory);
  const temporary = path.join(directory, '.worker-' + crypto.randomUUID());
  const destination = path.join(directory, 'airdrop-workspace');
  try {
    await fsp.copyFile(worker, temporary, fs.constants.COPYFILE_EXCL);
    await fsp.chmod(temporary, 0o700);
    const handle = await fsp.open(temporary, 'r');
    try { await handle.sync(); } finally { await handle.close(); }
    await fsp.rename(temporary, destination);
    await syncDirectory(directory);
    return destination;
  } finally { await fsp.rm(temporary, { force: true }); }
}
async function recoveryWorker(root) {
  const helper = path.join(runnerDirectory(root), 'bin/airdrop-workspace');
  try { await fsp.access(helper, fs.constants.X_OK); return helper; }
  catch (error) { if (error.code !== 'ENOENT') throw error; }
  // Older recovery runners can still rely on the original JS implementation.
  if (!fs.existsSync(path.join(__dirname, 'rust-runtime.js'))) return undefined;
  const worker = installedWorker(root);
  if (worker) return copyWorker(root, worker);
}
function transaction(worker, root, action, input = {}) {
  return new Promise((resolve, reject) => {
    const child = execFile(worker, ['update-transaction-stdio', root], (error, stdout, stderr) => {
      if (error) return reject(new Error(stderr.trim() || error.message, { cause: error }));
      try { resolve(JSON.parse(stdout)); }
      catch (cause) { reject(new Error('Invalid update transaction response', { cause })); }
    });
    child.stdin.on('error', () => {});
    child.stdin.end(JSON.stringify({ action, pid: process.pid, ...input }));
  });
}

async function prepareWithRust(worker, stage, body, { package: { size, sha256 }, version }, progress) {
  const child = spawn(worker, ['prepare-update-stdio', stage, String(size), sha256, version], { stdio: ['pipe', 'pipe', 'pipe'] });
  let stderr = '', failure, incomingError;
  const abort = error => { failure ||= error; child.kill(); };
  const completed = new Promise(resolve => {
    child.on('error', error => { failure = error; });
    child.once('close', code => resolve(failure || (code === 0 ? null : Error(stderr.trim() || 'Update package verification failed'))));
  });
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-8192); });
  child.stderr.on('error', abort);
  const progressLines = createInterface({ input: child.stdout, crlfDelay: Infinity });
  progressLines.on('error', abort);
  progressLines.on('line', line => {
    const bytes = Number(line);
    if (failure || !Number.isSafeInteger(bytes) || bytes <= 0 || bytes > size) return;
    try { progress(bytes / size); }
    catch (error) { abort(error); }
  });
  try { await pipeline(Readable.fromWeb(body), child.stdin); }
  catch (error) { incomingError = error; child.stdin.destroy(); }
  const verificationError = await completed;
  if (verificationError) throw verificationError;
  if (incomingError) throw incomingError;
}

async function prepare(root, release, { fetcher = fetch, progress = () => {} } = {}) {
  require('./installation').assertWritableInstallation(root);
  await safeRoot(root);
  const { state } = statePaths(root); await fsp.mkdir(state, { recursive: true, mode: 0o700 });
  const runtime = JSON.parse(await fsp.readFile(path.join(root, 'state/runtime.json'), 'utf8'));
  if (!path.isAbsolute(runtime.node)) throw new Error('Re-run the installers once to enable application updates.');
  const { stdout } = await exec(runtime.node, ['-p', 'process.versions.node']);
  if (newer(release.minimumNode, stdout.trim())) throw new Error(`This update needs Node.js ${release.minimumNode} or later. Run the installer to upgrade the runtime.`);
  // Keep a stand-alone runner outside app/, so replacing the application cannot
  // remove either the running helper or the files needed after a crash.
  const runner = runnerDirectory(root); await fsp.mkdir(runner, { recursive: true, mode: 0o700 });
  await safeRoot(runner);
  for (const name of ['updater.js', 'maintenance.js', 'paths.js', 'installation.js', 'rust-runtime.js']) await fsp.copyFile(path.join(__dirname, name), path.join(runner, name));
  const stage = await fsp.mkdtemp(path.join(root, '.app-update-'));
  const archive = path.join(stage, 'package.zip');
  try {
    const worker = installedWorker(root);
    const response = await fetcher(release.package.url, { signal: AbortSignal.timeout(15 * 60 * 1000) });
    if (!response.ok || !response.body) throw new Error('Could not download update');
    if (worker) {
      await prepareWithRust(worker, stage, response.body, release, progress);
      await copyWorker(root, worker);
    }
    else {
      let size = 0;
      const hash = crypto.createHash('sha256');
      const meter = new Transform({ transform(chunk, encoding, callback) { size += chunk.length; if (size > release.package.size) return callback(new Error('Update package size mismatch')); hash.update(chunk); progress(size / release.package.size); callback(null, chunk); } });
      await pipeline(Readable.fromWeb(response.body), meter, fs.createWriteStream(archive, { flags: 'wx', mode: 0o600 }));
      if (size !== release.package.size || hash.digest('hex') !== release.package.sha256) throw new Error('Update package checksum mismatch');
      await unpackLegacy(stage, archive, release.version);
    }
    return { stage, version: release.version, node: runtime.node, runner: path.join(runner, 'updater.js'), rustTransaction: Boolean(worker) };
  } catch (error) { await fsp.rm(stage, { recursive: true, force: true }); throw error; }
}

async function unpackLegacy(stage, archive, version) {
  const zip = await require('jszip').loadAsync(await fsp.readFile(archive), { checkCRC32: false, createFolders: false });
  let unpacked = 0;
  for (const file of Object.values(zip.files)) {
    const name = file.unsafeOriginalName || file.name;
    const segments = name.replace(/\/$/, '').split('/');
    const type = (Number(file.unixPermissions) || 0) & 0o170000;
    if (segments[0] !== 'app' || segments.some(part => !part || part === '.' || part === '..' || /[\\\x00-\x1f]/.test(part)) || (type && type !== 0o100000 && type !== 0o040000)) throw new Error('Unsafe entry in update package');
    const destination = path.join(stage, ...segments);
    if (file.dir) { await fsp.mkdir(destination, { recursive: true, mode: 0o755 }); continue; }
    await fsp.mkdir(path.dirname(destination), { recursive: true, mode: 0o755 });
    const limit = new Transform({ transform(chunk, encoding, callback) { unpacked += chunk.length; if (unpacked > 2 * 1024 ** 3) return callback(new Error('Unpacked update is too large')); callback(null, chunk); } });
    await pipeline(file.nodeStream(), limit, fs.createWriteStream(destination, { flags: 'wx', mode: (Number(file.unixPermissions) & 0o111) ? 0o755 : 0o644 }));
  }
  await fsp.unlink(archive);
  for (const name of ['server/push-server.js', 'server/package.json', 'ui/index.html', 'desktop/Airdrop']) await fsp.access(path.join(stage, 'app', name));
  const pkg = JSON.parse(await fsp.readFile(path.join(stage, 'app/server/package.json'), 'utf8'));
  if (pkg.version !== version) throw new Error('Installed server version does not match release');
}

async function service(action, { elevated = true } = {}) {
  if (!['stop', 'start'].includes(action)) throw new Error('Invalid service action');
  const args = [action, 'airdrop-push.service', 'airdropshare.service'];
  await exec(elevated ? '/usr/bin/pkexec' : '/usr/bin/systemctl', elevated ? ['/usr/bin/systemctl', ...args] : args, { timeout: 120000 });
}
async function healthy(root, timeout = 30000) {
  const until = Date.now() + timeout;
  while (Date.now() < until) {
    try {
      const [api, files] = await Promise.all([fetch('http://127.0.0.1:6001/push/version', { signal: AbortSignal.timeout(2000) }), fetch('http://127.0.0.1:5000/?json', { signal: AbortSignal.timeout(2000) })]);
      const pkg = JSON.parse(await fsp.readFile(path.join(root, 'app/server/package.json'), 'utf8'));
      if (api.ok && files.ok && (await api.json()).version === pkg.version) return;
    } catch {}
    await new Promise(resolve => setTimeout(resolve, 250));
  }
  throw new Error('Updated services did not pass their health check');
}
async function readJournal(root) { try { return JSON.parse(await fsp.readFile(statePaths(root).journal, 'utf8')); } catch (error) { if (error.code === 'ENOENT') return null; throw error; } }
function validateJournal(root, journal) {
  if (journal.root !== root || !/^\.app-update-[A-Za-z0-9]+$/.test(path.basename(journal.stage)) || path.dirname(journal.stage) !== root || journal.backup !== path.join(root, 'backups', `app-${journal.id}`) || !/^[a-f0-9-]{36}$/.test(journal.id)) throw new Error('Invalid update recovery journal');
}
async function recover(root, { control = service } = {}) {
  require('./installation').assertWritableInstallation(root);
  await safeRoot(root);
  const worker = await recoveryWorker(root);
  if (worker) return recoverRust(worker, root, control);
  try {
    const marker = JSON.parse(await fsp.readFile(statePaths(root).marker, 'utf8'));
    if (marker.pid !== process.pid) {
      try { process.kill(marker.pid, 0); } catch (error) { if (error.code !== 'ESRCH') throw error; marker.pid = null; }
      if (marker.pid) throw new Error('An update is already running. Wait for it to finish.');
    }
  } catch (error) { if (error.code !== 'ENOENT') throw error; }
  const journal = await readJournal(root);
  if (!journal || ['complete', 'rolled-back'].includes(journal.phase)) {
    // A recorded success/failure may have preceded cleanup during a power loss.
    if (journal) validateJournal(root, journal);
    await fsp.unlink(statePaths(root).marker).catch(error => { if (error.code !== 'ENOENT') throw error; });
    return false;
  }
  validateJournal(root, journal);
  // Stop services before any directory replacement, even after interruption.
  await control('stop');
  const app = path.join(root, 'app');
  if (fs.existsSync(journal.backup)) {
    if (fs.existsSync(app)) await fsp.rename(app, path.join(journal.stage, 'failed-app-' + crypto.randomUUID()));
    await fsp.rename(journal.backup, app);
    await syncDirectory(root); await syncDirectory(path.dirname(journal.backup));
  }
  await control('start');
  journal.phase = 'rolled-back'; await atomicJSON(statePaths(root).journal, journal);
  await fsp.unlink(statePaths(root).marker).catch(error => { if (error.code !== 'ENOENT') throw error; });
  return true;
}
async function recoverRust(worker, root, control, error) {
  if (!await transaction(worker, root, 'claim-recovery')) return false;
  await control('stop');
  await transaction(worker, root, 'restore');
  await control('start');
  await transaction(worker, root, 'roll-back', { error });
  return true;
}
async function waitForDesktop(pid) {
  if (!pid) return;
  const until = Date.now() + 30000;
  while (true) {
    try { process.kill(pid, 0); } catch (error) { if (error.code === 'ESRCH') return; throw error; }
    if (Date.now() >= until) throw new Error('Desktop application did not close');
    await new Promise(resolve => setTimeout(resolve, 100));
  }
}
function reopen(root) {
  spawn(path.join(root, 'app/desktop/Airdrop'), [], { detached: true, stdio: 'ignore', env: { ...process.env, AIRDROP_HOME: root } }).unref();
}
async function activateRust(worker, root, prepared, { control, health, drain, relaunch, waitForPid, onDrained }) {
  await transaction(worker, root, 'begin', { stage: prepared.stage, version: prepared.version });
  let stopped = false;
  try {
    try {
      await drain(root);
      await onDrained?.();
      await waitForDesktop(waitForPid);
      await control('stop'); stopped = true;
      await transaction(worker, root, 'swap');
      await control('start'); await health(root);
      await transaction(worker, root, 'complete');
    } catch (error) {
      if (stopped) await recoverRust(worker, root, control, error.message);
      else await transaction(worker, root, 'roll-back', { error: error.message });
      throw error;
    }
    await fsp.rm(prepared.stage, { recursive: true, force: true });
  } finally {
    if (relaunch) reopen(root);
  }
}
async function activate(root, prepared, { control = service, health = healthy, drain = require('./maintenance').drain, relaunch = true, waitForPid, onDrained } = {}) {
  require('./installation').assertWritableInstallation(root);
  await safeRoot(root);
  if (prepared.rustTransaction) {
    const worker = await recoveryWorker(root);
    if (!worker) throw new Error('The Rust update helper is missing');
    return activateRust(worker, root, prepared, { control, health, drain, relaunch, waitForPid, onDrained });
  }
  const { journal: journalFile, marker } = statePaths(root);
  const previous = await readJournal(root);
  if (previous && !['complete', 'rolled-back'].includes(previous.phase)) throw new Error('Recover the previous update before installing another.');
  const id = crypto.randomUUID();
  const journal = { id, root, stage: prepared.stage, backup: path.join(root, 'backups', `app-${id}`), version: prepared.version, phase: 'prepared' };
  validateJournal(root, journal);
  await fsp.writeFile(marker, JSON.stringify({ pid: process.pid }), { flag: 'wx', mode: 0o600 });
  let stopped = false;
  try {
    await atomicJSON(journalFile, journal);
    await drain(root);
    await onDrained?.();
    await waitForDesktop(waitForPid);
    await control('stop'); stopped = true;
    journal.phase = 'stopped'; await atomicJSON(journalFile, journal);
    await fsp.mkdir(path.dirname(journal.backup), { recursive: true, mode: 0o700 });
    await fsp.rename(path.join(root, 'app'), journal.backup);
    await syncDirectory(root); await syncDirectory(path.dirname(journal.backup));
    journal.phase = 'old-moved'; await atomicJSON(journalFile, journal);
    await fsp.rename(path.join(prepared.stage, 'app'), path.join(root, 'app'));
    await syncDirectory(root); await syncDirectory(prepared.stage);
    journal.phase = 'activated'; await atomicJSON(journalFile, journal);
    await control('start'); await health(root);
    journal.phase = 'complete'; await atomicJSON(journalFile, journal);
    await fsp.unlink(marker);
    await fsp.rm(prepared.stage, { recursive: true, force: true });
  } catch (error) {
    journal.error = error.message; await atomicJSON(journalFile, journal).catch(() => {});
    if (stopped || fs.existsSync(journal.backup)) await recover(root, { control });
    else { journal.phase = 'rolled-back'; await atomicJSON(journalFile, journal); await fsp.unlink(marker).catch(() => {}); }
    throw error;
  } finally {
    if (relaunch) reopen(root);
  }
}
function launch(root, prepared, pid) {
  require('./installation').assertWritableInstallation(root);
  const child = spawn(prepared.node, [prepared.runner, '--activate', root, JSON.stringify(prepared), String(pid)], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'ipc'], env: { ...process.env, AIRDROP_HOME: root } });
  return new Promise((resolve, reject) => {
    let ready = false;
    child.once('error', reject);
    child.once('exit', code => { if (!ready) reject(new Error(`Update helper stopped before transfers finished (${code})`)); });
    child.on('message', message => {
      if (message.ready) { ready = true; child.disconnect(); child.unref(); resolve(); }
      else if (message.error) reject(new Error(message.error));
    });
  });
}
if (require.main === module) {
  const [action, root, data, pid] = process.argv.slice(2);
  if (action === '--recover') recover(root).catch(error => { console.error(error.message); process.exitCode = 1; });
  else if (action === '--activate') activate(root, JSON.parse(data), { waitForPid: Number(pid), onDrained: () => { if (process.connected) process.send({ ready: true }); } }).catch(error => { if (process.connected) process.send({ error: error.message }); console.error(error.message); process.exitCode = 1; });
  else process.exitCode = 2;
}
module.exports = { check, prepare, activate, recover, readJournal, launch, newer, statePaths };
