'use strict';
const byId = id => document.getElementById(id);
const views = { transfer: 'Send files', files: 'Files', clipboard: 'Clipboard', settings: 'Settings' };
let snapshot = {};
let savedClipboard = '';
let fileSignature = '';
let refreshing = false;
const sizeFormat = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

function navigate() {
  const requested = location.hash.slice(1);
  const view = Object.hasOwn(views, requested) ? requested : 'transfer';
  for (const name of Object.keys(views)) byId('view-' + name).hidden = name !== view;
  for (const button of document.querySelectorAll('nav [data-view]')) {
    const selected = button.dataset.view === view;
    if (selected) button.setAttribute('aria-current', 'page');
    else button.removeAttribute('aria-current');
  }
  document.title = 'Airdrop · ' + views[view];
}

function notice(text, kind = '') {
  const banner = byId('workspaceNotice');
  byId('noticeText').textContent = text;
  banner.dataset.kind = kind;
  banner.hidden = !text;
}

function showUpdates(update) {
  const button = byId('updateFlatpak');
  const status = byId('updateStatus');
  button.hidden = status.hidden = !update;
  byId('openDownloads').hidden = Boolean(update);
  if (!update) return;
  const messages = {
    ready: 'Updates are installed by Flatpak.',
    checking: 'Checking the installed Flatpak channel. Confirm the system prompt if it appears.',
    installing: 'Installing update… ' + update.percent + '%',
    current: 'Airdrop is up to date.',
    installed: 'Update installed. Close and reopen Airdrop to use it.',
    failed: 'Flatpak could not complete the update. Try again after checking your connection.',
  };
  const message = messages[update.status];
  if (status.textContent !== message) status.textContent = message;
  button.disabled = ['checking', 'installing', 'installed'].includes(update.status);
}

async function invoke(action, fields = {}) {
  const reply = await fetch('action', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action, ...fields }),
  });
  if (!reply.ok) throw Error('Unable to complete this action.');
  await refresh();
}

function updateFiles(files) {
  const signature = JSON.stringify(files);
  if (signature === fileSignature) return;
  fileSignature = signature;
  byId('fileCount').textContent = files.length === 1 ? '1 file' : files.length + ' files';
  const items = byId('files');
  items.replaceChildren(...files.map(file => {
    const item = document.createElement('div');
    item.className = 'file-row';
    item.innerHTML = '<span class="file-icon"><svg aria-hidden="true"><use href="#i-file"/></svg></span><div class="file-details"><span class="file-name"></span><small></small></div><button class="button quiet">Save a copy</button>';
    const name = item.querySelector('.file-name');
    name.textContent = name.title = file.name;
    item.draggable = true;
    item.ondragstart = event => {
      if (event.target.closest('button')) return;
      event.preventDefault();
      window.classic.dragFile(file.name);
    };
    const [size, unit] = file.size >= 1024 ** 2 ? [file.size / 1024 ** 2, 'MiB']
      : file.size >= 1024 ? [file.size / 1024, 'KiB'] : [file.size, 'B'];
    item.querySelector('small').textContent = sizeFormat.format(size) + ' ' + unit;
    item.querySelector('button').onclick = () => invoke('save-file', { name: file.name }).catch(error => notice(error.message, 'error'));
    return item;
  }));
  if (!files.length) {
    const empty = document.createElement('div');
    empty.className = 'empty-files';
    empty.textContent = 'No files shared yet.';
    items.append(empty);
  }
}

async function refresh() {
  if (refreshing) return;
  refreshing = true;
  try {
    const reply = await fetch('state', { cache: 'no-store' });
    if (!reply.ok) throw Error('Workspace state is unavailable.');
    const next = await reply.json();
    if (next.notice !== snapshot.notice && next.notice) notice(next.notice);
    snapshot = next;
    byId('deviceName').textContent = next.device;
    byId('applicationVersion').textContent = next.version;
    showUpdates(next.flatpakUpdate);
    byId('sharingStatus').textContent = next.share ? 'Tailscale connected' : next.connecting ? 'Tailscale connecting…' : 'Local workspace';
    byId('sharingStatus').dataset.status = next.share ? 'ready' : next.connecting ? 'connecting' : 'offline';
    document.documentElement.dataset.theme = next.theme;
    byId('themeToggle').setAttribute('aria-label', 'Switch to ' + (next.theme === 'dark' ? 'light' : 'dark') + ' theme');
    byId('connectionMessage').textContent = next.message || 'Connect Tailscale to share with your devices.';
    const connectionHelp = next.share
      ? 'Open the link on another device connected to your tailnet.'
      : next.message || 'Connect Tailscale to open this workspace on your other devices.';
    if (byId('quickConnection').textContent !== connectionHelp) byId('quickConnection').textContent = connectionHelp;
    for (const id of ['systemWarning', 'quickWarning']) {
      byId(id).textContent = next.warning;
      byId(id).hidden = !next.warning;
    }
    byId('quickConnect').hidden = byId('connect').hidden = next.connecting;
    byId('quickLogin').hidden = byId('login').hidden = !next.login;
    byId('quickCopy').hidden = byId('copyLink').hidden = !next.share;
    byId('copyDirect').hidden = !next.direct || next.direct === next.share;
    byId('dns').hidden = !['needs-https', 'https-unavailable'].includes(next.state);
    byId('disconnect').hidden = !next.connecting;
    byId('local').hidden = next.onboarded || next.connecting;
    const clipboard = byId('clipboardText');
    if (clipboard.value === savedClipboard) clipboard.value = savedClipboard = next.clipboard;
    updateFiles(next.files);
  } catch (error) { notice(error.message, 'error'); }
  finally { refreshing = false; }
}

for (const button of document.querySelectorAll('[data-view]')) button.onclick = () => { location.hash = button.dataset.view; };
for (const button of document.querySelectorAll('[data-action]')) button.onclick = () => {
  invoke(button.dataset.action).then(() => {
    if (button.dataset.action === 'local') location.hash = 'transfer';
  }).catch(error => notice(error.message, 'error'));
};
const copy = async (text, confirmation) => {
  try { if (text) { await navigator.clipboard.writeText(text); notice(confirmation); } }
  catch { notice('Could not copy to the clipboard.', 'error'); }
};
byId('quickCopy').onclick = byId('copyLink').onclick = () => copy(snapshot.share, 'Workspace link copied.');
byId('copyDirect').onclick = () => copy(snapshot.direct, 'Direct IP link copied.');
byId('copyClipboard').onclick = () => copy(byId('clipboardText').value, 'Text copied.');
byId('pasteClipboard').onclick = async () => {
  try { byId('clipboardText').value = await navigator.clipboard.readText(); }
  catch { notice('Could not read the clipboard.', 'error'); }
};
byId('loadClipboard').onclick = async () => {
  await refresh();
  byId('clipboardText').value = savedClipboard = snapshot.clipboard || '';
};
byId('saveClipboard').onclick = () => {
  const text = byId('clipboardText').value;
  invoke('save-clipboard', { text }).then(() => { savedClipboard = snapshot.clipboard; }).catch(error => notice(error.message, 'error'));
};
const zone = byId('dropZone');
async function importFiles(files, paths = []) {
  const uploads = [];
  for (const file of files) {
    const localPath = window.classic.pathForFile(file);
    if (localPath) paths.push(localPath);
    else uploads.push(file);
  }
  if (paths.length) await invoke('drop', { paths: [...new Set(paths)] });
  let uploaded = 0;
  const failures = [];
  for (const file of uploads) {
    const form = new FormData();
    form.append('file', file);
    try {
      const reply = await fetch('upload', { method: 'POST', body: form });
      if (!reply.ok) throw Error(await reply.text());
      uploaded++;
    } catch (error) {
      failures.push(file.name + ': ' + error.message);
    }
  }
  if (uploads.length) {
    await refresh();
    notice(uploaded + ' file(s) added. ' + failures.join(' '), failures.length ? 'error' : '');
  }
}

document.addEventListener('dragover', event => {
  if (!event.dataTransfer.types.includes('Files')) return;
  event.preventDefault();
  zone.classList.add('active');
});
document.addEventListener('dragleave', () => zone.classList.remove('active'));
document.addEventListener('drop', event => {
  event.preventDefault();
  zone.classList.remove('active');
  importFiles([...event.dataTransfer.files]).catch(error => notice(error.message, 'error'));
});
document.addEventListener('paste', async event => {
  if (!event.clipboardData) return;
  const files = [...event.clipboardData.files];
  const editing = event.target instanceof Element
    && event.target.closest('textarea, input, [contenteditable="true"]');
  if (!files.length && editing) return;
  const text = event.clipboardData.getData('text/plain');
  event.preventDefault();
  try {
    const paths = !files.length ? await window.classic.clipboardFiles().catch(error => {
      if (!text) throw error;
      return [];
    }) : [];
    if (files.length || paths.length) {
      await importFiles(files, paths);
    } else if (text) {
      location.hash = 'clipboard';
      navigate();
      const editor = byId('clipboardText');
      editor.setRangeText(text, editor.selectionStart, editor.selectionEnd, 'end');
      editor.focus();
    }
  } catch (error) { notice(error.message, 'error'); }
});
byId('dismissNotice').onclick = () => notice('');
byId('themeToggle').onclick = () => {
  const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
  invoke('theme', { theme: next }).catch(error => notice(error.message, 'error'));
};
window.addEventListener('hashchange', navigate);
document.addEventListener('visibilitychange', () => { if (!document.hidden) refresh(); });
navigate();
refresh();
setInterval(() => { if (!document.hidden) refresh(); }, 1000);
