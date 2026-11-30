'use strict';
const { app, BrowserWindow, clipboard, ipcMain, session } = require('electron');
const fs = require('node:fs');
const path = require('node:path');
const { fileURLToPath } = require('node:url');

const address = new URL(process.env.AIRDROP_CLASSIC_URL);
const workspace = process.env.AIRDROP_CLASSIC_FILES;
if (address.protocol !== 'http:' || address.hostname !== '127.0.0.1'
    || !address.port || !/^\/[a-f0-9]{32}\/$/.test(address.pathname)
    || !workspace || !path.isAbsolute(workspace)) {
  throw new Error('Invalid Airdrop desktop address');
}

async function clipboardFiles() {
  const items = await clipboard.read();
  for (const item of items) {
    for (const type of item.types) {
      if (!['text/uri-list', 'x-special/gnome-copied-files',
        'electron application/osclipboard;format="text/uri-list"',
        'electron application/osclipboard;format="x-special/gnome-copied-files"'].includes(type)) continue;
      const data = await item.getType(type);
      const paths = (await data.text()).split(/\r?\n/).flatMap(line => {
        if (!line.startsWith('file:///')) return [];
        try { return [fileURLToPath(line)]; }
        catch { return []; }
      });
      if (paths.length) return [...new Set(paths)];
    }
  }
  return [];
}

app.setName('Airdrop Linux');
if (process.env.FLATPAK_ID === 'io.github.fluffydisk.airdrop-linux') {
  app.setDesktopName(process.env.FLATPAK_ID + '.desktop');
  app.commandLine.appendSwitch('class', process.env.FLATPAK_ID);
}
app.on('window-all-closed', () => app.quit());
app.whenReady().then(() => {
  const local = 'persist:airdrop-classic';
  const profile = session.fromPartition(local);
  const isWorkspace = value => {
    try {
      const url = new URL(value);
      return url.origin === address.origin && url.pathname === address.pathname;
    } catch { return false; }
  };
  profile.setPermissionRequestHandler((_, permission, callback, details) => {
    callback(['clipboard-sanitized-write', 'clipboard-read'].includes(permission) && isWorkspace(details.requestingUrl));
  });
  const isMainFrame = event => event.sender === window.webContents
    && event.senderFrame === window.webContents.mainFrame
    && isWorkspace(event.senderFrame.url);
  ipcMain.handle('workspace:clipboard-files', event => isMainFrame(event) ? clipboardFiles() : []);
  ipcMain.on('workspace:drag-file', (event, name) => {
    if (!isMainFrame(event) || typeof name !== 'string' || !name || name.startsWith('.')
        || name === 'ui' || Buffer.byteLength(name) > 240 || /[\\/\x00-\x1f\x7f]/u.test(name)) return;
    const file = path.join(workspace, name);
    if (!fs.lstatSync(file, { throwIfNoEntry: false })?.isFile()) return;
    window.webContents.startDrag({ file, icon: path.join(__dirname, 'icon-192.png') });
  });
  const window = new BrowserWindow({
    width: 1080, height: 840, minWidth: 620, minHeight: 650,
    title: 'Airdrop', backgroundColor: '#f5f6f0', autoHideMenuBar: true,
    icon: path.join(__dirname, 'icon-192.png'),
    webPreferences: {
      partition: local, sandbox: true, contextIsolation: true, nodeIntegration: false,
      preload: path.join(__dirname, 'preload.cjs'),
    },
  });
  window.removeMenu();
  window.webContents.on('will-navigate', (event, url) => {
    if (!isWorkspace(url)) event.preventDefault();
  });
  window.webContents.setWindowOpenHandler(() => ({ action: 'deny' }));
  window.loadURL(address.href).catch(() => app.exit(1));
});
