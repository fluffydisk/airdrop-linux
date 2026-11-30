'use strict';
const { app, BrowserWindow, session } = require('electron');
const path = require('node:path');

const address = new URL(process.env.AIRDROP_CLASSIC_URL);
if (address.protocol !== 'http:' || address.hostname !== '127.0.0.1'
    || !address.port || !/^\/[a-f0-9]{32}\/$/.test(address.pathname)) {
  throw new Error('Invalid Airdrop desktop address');
}

app.setName('Airdrop Linux');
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
  const window = new BrowserWindow({
    width: 1080, height: 840, minWidth: 620, minHeight: 650,
    title: 'Airdrop', backgroundColor: '#191c21', autoHideMenuBar: true,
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
