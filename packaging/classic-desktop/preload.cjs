'use strict';
const { contextBridge, webUtils } = require('electron');
contextBridge.exposeInMainWorld('classic', {
  pathForFile: file => webUtils.getPathForFile(file),
});
