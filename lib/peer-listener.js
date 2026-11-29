'use strict';
const { spawn } = require('node:child_process');
const fs = require('node:fs/promises');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { createInterface } = require('node:readline');

async function startPeerListener(binary, identity, host, port, handle) {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-nearby-bridge-'));
  const bridge = path.join(directory, 'socket');
  const server = http.createServer((req, res) => handle(req, res, req.headers['x-airdrop-nearby-peer']));
  const sockets = new Set();
  server.on('connection', socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  });
  server.requestTimeout = 120000;
  server.headersTimeout = 10000;
  let child, closed, timer, failure, stderr = '';
  const close = async () => {
    clearTimeout(timer);
    child?.stdin.end();
    for (const socket of sockets) socket.destroy();
    if (server.listening) await new Promise(resolve => server.close(resolve));
    await closed;
    await fs.rm(directory, { recursive: true, force: true });
  };
  try {
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(bridge, () => { server.removeListener('error', reject); resolve(); });
    });
    child = spawn(binary, ['peer-listen-stdio']);
    child.stdin.on('error', () => {});
    child.stderr.setEncoding('utf8').on('data', data => { stderr = (stderr + data).slice(-8192); });
    child.on('error', error => { failure = error; });
    closed = new Promise(resolve => child.once('close', resolve));
    const exitError = () => failure || Error(stderr.trim() || 'Nearby HTTPS listener stopped');
    const lines = createInterface({ input: child.stdout });
    const listening = new Promise((resolve, reject) => {
      lines.once('line', line => {
        const actualPort = Number(line);
        if (Number.isInteger(actualPort) && actualPort > 0 && actualPort <= 65535) resolve(actualPort);
        else reject(Error('Invalid Nearby listener port'));
      });
      timer = setTimeout(() => {
        child.kill();
        reject(Error('Nearby HTTPS listener did not start'));
      }, 10000);
      timer.unref();
    });
    child.stdin.write(JSON.stringify({ ...identity, host, port, bridge }) + '\n');
    const actualPort = await Promise.race([listening, closed.then(() => { throw exitError(); })]);
    clearTimeout(timer);
    lines.close();
    return { server, port: actualPort, close, closed, exitError };
  } catch (error) {
    await close();
    throw error;
  }
}

module.exports = { startPeerListener };
