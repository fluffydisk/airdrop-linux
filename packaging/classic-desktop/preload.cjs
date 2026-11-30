'use strict';
const { contextBridge, ipcRenderer, webUtils } = require('electron');
contextBridge.exposeInMainWorld('classic', {
  pathForFile: file => webUtils.getPathForFile(file),
  clipboardFiles: () => ipcRenderer.invoke('workspace:clipboard-files'),
  dragFile: name => ipcRenderer.send('workspace:drag-file', name),
});
