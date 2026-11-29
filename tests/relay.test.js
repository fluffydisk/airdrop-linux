'use strict';
const test = require('node:test'), assert = require('node:assert/strict');
const fs = require('node:fs/promises'), os = require('node:os'), path = require('node:path');
const http = require('node:http'), https = require('node:https'), crypto = require('node:crypto');
const net = require('node:net');
const { execFile, spawn } = require('node:child_process'), { promisify } = require('node:util');
const { once } = require('node:events');
const { createInterface } = require('node:readline');
const { createRelay } = require('../lib/relay-server');
const { RelayClient } = require('../lib/relay-client');
const { RustRelayClient } = require('../lib/rust-relay-client');
const { enrollDevice } = require('../lib/connection-service');
const { createShareGateway } = require('../lib/device-share');
const { relayUrl, proxyHeaders } = require('../lib/relay-protocol');
const lookup = (host, options, cb) => options.all ? cb(null, [{address:'127.0.0.1',family:4}]) : cb(null, '127.0.0.1', 4);
async function listen(server) { await new Promise(r => server.listen(0, '127.0.0.1', r)); return server.address().port; }
async function certificates(t) {
 const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'airdrop-relay-')); t.after(() => fs.rm(dir, {recursive:true,force:true}));
 await promisify(execFile)('openssl', ['req','-x509','-newkey','rsa:2048','-nodes','-days','1','-keyout',path.join(dir,'key'),'-out',path.join(dir,'cert'),'-subj','/CN=relay.test','-addext','subjectAltName=DNS:relay.test,DNS:*.relay.test']);
 const cert=await fs.readFile(path.join(dir,'cert')), key=await fs.readFile(path.join(dir,'key'));
 return {dir, cert, key};
}
async function fixture(t, options={}) {
 const {dir, cert, key} = await certificates(t);
 const accessKey=crypto.randomBytes(32).toString('hex');
 let port;
 if (process.env.AIRDROP_TEST_RUST_RELAY) {
   const child = spawn(process.env.AIRDROP_TEST_RUST_RELAY, [], {
     env: { ...process.env, HOST: '127.0.0.1', PORT: '0', AIRDROP_RELAY_DOMAIN: 'relay.test',
       AIRDROP_RELAY_ACCESS_KEY: accessKey, AIRDROP_RELAY_CERT: path.join(dir, 'cert'),
       AIRDROP_RELAY_KEY: path.join(dir, 'key'), AIRDROP_RELAY_ENROLLMENT: options.enrollment ? '1' : '0',
       AIRDROP_RELAY_ENROLLMENT_LIMIT: String(options.enrollmentLimit ?? 30) },
     stdio: ['ignore', 'pipe', 'inherit']
   });
   const exited = once(child, 'exit');
   t.after(async () => { if (child.exitCode === null && child.signalCode === null) child.kill(); await exited; });
   port = await Promise.race([
     (async () => {
       for await (const line of createInterface({ input: child.stdout })) {
         const match = /^Airdrop relay listening on 127\.0\.0\.1:(\d+)$/.exec(line);
         if (match) return Number(match[1]);
       }
       throw Error('Rust relay did not report its port');
     })(),
     exited.then(() => { throw Error('Rust relay exited during startup'); })
   ]);
 } else {
   const relay = createRelay({domain:'relay.test',accessKey,tls:{cert,key},...options});
   t.after(() => relay.close());
   port = await listen(relay.server);
 }
 const url='https://relay.test:'+port;
 const clientBinary = process.env.AIRDROP_TEST_RUST_RELAY_CLIENT;
 const connections = new Set();
 if (clientBinary) {
   // Keep the advertised port while letting the test interrupt the client's TLS connection.
   const bridge = net.createServer(socket => {
     const upstream = net.connect(port, '127.0.0.1');
     connections.add(socket);
     socket.once('close', () => { connections.delete(socket); upstream.destroy(); });
     socket.once('error', () => upstream.destroy());
     upstream.once('error', () => socket.destroy());
     upstream.once('close', () => socket.destroy());
     socket.pipe(upstream).pipe(socket);
   });
   bridge.listen(port, '127.0.0.2');
   await once(bridge, 'listening');
   t.after(async () => {
     for (const connection of connections) connection.destroy();
     await new Promise(resolve => bridge.close(resolve));
   });
 }
 function request(target, options={}, body) { return new Promise((resolve,reject)=>{
   const req=https.request(target,{ca:cert,lookup,...options},res=>{const chunks=[];res.on('data',c=>chunks.push(c));res.on('error',reject);res.on('end',()=>resolve({status:res.statusCode,headers:res.headers,body:Buffer.concat(chunks)}));});
   req.on('error',reject);req.end(body);
 }); }
 const backend=http.createServer((req,res)=>{
   if(req.url==='/push/health'){res.setHeader('content-type','application/json');res.end('{"push":true,"share":true}');return;}
   if(req.method==='PUT'){req.pipe(res);return;}
   res.setHeader('content-type','text/plain');res.end('private file: '+req.url);
 });
 const backendPort=await listen(backend);t.after(()=>{backend.closeAllConnections();backend.close();});
 const guestRoot=path.join(dir,'guest');
 const gateway=createShareGateway({backend:'http://127.0.0.1:'+backendPort,secure:true,guestRoot});const target=await gateway.listen();t.after(()=>gateway.close());
 const deviceKey = crypto.randomBytes(32).toString('base64url');
 const createClient = overrides => {
   const config = { url, accessKey, deviceKey, target: target.target, retryDelay: 50,
     transportOptions: { ca: cert, lookup }, caFile: path.join(dir, 'cert'), connectIp: '127.0.0.2', ...overrides };
   return clientBinary ? new RustRelayClient(clientBinary, config) : new RelayClient(config);
 };
 const states=[];let connected, failed;
 const ready=new Promise((resolve,reject)=>{connected=resolve;failed=reject;});
 const client = createClient({onState:event=>{
   if (!event.origin) { states.push(event); return; }
   Promise.resolve(gateway.setOrigin(event.origin)).then(()=>{
     states.push(event); connected(event);
   },failed);
 }});
 t.after(()=>client.stop());client.start();await ready;
 const dropConnection = () => {
   if (clientBinary) {
     for (const connection of connections) connection.destroy();
   } else client.control.destroy();
 };
 const headers = { authorization: 'Bearer ' + accessKey, 'x-airdrop-device': deviceKey };
 return {client,gateway,url,request,states,cert,certFile:path.join(dir,'cert'),accessKey,headers,dropConnection,createClient,guestRoot};
}
test('TLS reverse tunnel pairs a browser, streams uploads/downloads and revokes access on disconnect', {timeout:20000}, async t=>{
 const f=await fixture(t), origin=f.gateway.origin;
 assert.equal((await f.request(origin+'/file')).status,401);
 const pair=await f.request(origin+'/pair/',{method:'POST',headers:{origin,'content-type':'application/json'}},JSON.stringify({token:f.gateway.token}));
 assert.equal(pair.status,204);assert.match(pair.headers['set-cookie'][0],/Secure/);
 const cookie=pair.headers['set-cookie'][0].split(';')[0];
 assert.equal((await f.request(origin+'/file.txt',{headers:{cookie}})).body.toString(),'private file: /file.txt');
 const payload=crypto.randomBytes(4*1024*1024+17);
 const uploaded=await f.request(origin+'/upload',{method:'PUT',headers:{cookie,'content-type':'application/octet-stream'}},payload);
 assert.equal(uploaded.status,200);assert.deepEqual(uploaded.body,payload);
 const invitation=await f.gateway.guest.start([]);
 const guest=await f.request(origin+'/guest/session',{method:'POST',headers:{origin,authorization:'Bearer '+invitation.token}});
 assert.equal(guest.status,200);assert.match(guest.headers['set-cookie'][0],/Secure/);
 const guestCookie=guest.headers['set-cookie'][0].split(';')[0];
 const guestUpload=await f.request(origin+'/guest/upload?name=relay.bin',{method:'PUT',headers:{cookie:guestCookie,origin}},payload);
 assert.equal(guestUpload.status,201);assert.equal(JSON.parse(guestUpload.body).size,payload.length);
 const [inbox]=await fs.readdir(f.guestRoot);
 assert.deepEqual(await fs.readFile(path.join(f.guestRoot,inbox,'relay.bin')),payload);
 assert.equal((await f.request(origin+'/file',{headers:{cookie:guestCookie}})).status,401);
 assert.equal((await f.request(origin+'/file',{headers:{cookie,origin:'https://evil.test'}})).status,403);
 assert.equal((await f.request(origin+'/pair/',{method:'POST',headers:{origin},body:''},JSON.stringify({token:'wrong'}))).status,403);
 await f.client.stop();await new Promise(r=>setTimeout(r,30));
 assert.equal((await f.request(origin+'/file',{headers:{cookie}})).status,503);
});
test('relay denies untrusted TLS and wrong registration keys; reconnect restores the same workspace', {timeout:20000},async t=>{
 const f=await fixture(t);
 const denied=await f.request(f.url+'/v1/control',{method:'POST',headers:{authorization:'Bearer wrong','x-airdrop-device':crypto.randomBytes(32).toString('base64url')}});
 assert.equal(denied.status,401);
 const duplicate = await f.request(f.url+'/v1/control', {method:'POST',headers:f.headers});
 assert.equal(duplicate.status,409);
 await assert.rejects(new Promise((resolve,reject)=>{const req=https.get(f.url+'/health',{lookup},resolve);req.on('error',reject);}),/self-signed/);
 const origin=f.gateway.origin;f.dropConnection();
 for(let i=0;i<100 && f.states.filter(s=>s.origin).length<2;i++)await new Promise(r=>setTimeout(r,20));
 assert.ok(f.states.some(s=>s.status==='reconnecting'));assert.equal(f.states.filter(s=>s.origin).length,2);assert.equal(f.gateway.origin,origin);
 const health=await f.request(origin+'/push/health',{headers:{authorization:'Bearer '+f.gateway.token}});
 assert.equal(health.status,200);assert.equal(JSON.parse(health.body).share,true);
});

test('Rust relay client rejects an untrusted certificate and reports denied access', {
  skip: !process.env.AIRDROP_TEST_RUST_RELAY_CLIENT,
  timeout: 10000
}, async t => {
  const f = await fixture(t);
  const stateAfterConnecting = async (options) => {
    let resolve;
    const state = new Promise(done => { resolve = done; });
    const client = f.createClient({
      deviceKey: crypto.randomBytes(32).toString('base64url'),
      ...options,
      onState: event => { if (event.status !== 'connecting') resolve(event); }
    });
    t.after(() => client.stop());
    client.start();
    try {
      return await state;
    } finally {
      await client.stop();
    }
  };
  const untrusted = await stateAfterConnecting({ caFile: null });
  assert.equal(untrusted.status, 'reconnecting');
  assert.equal(untrusted.origin, undefined);
  const denied = await stateAfterConnecting({ accessKey: 'wrong' });
  assert.equal(denied.status, 'error');
  assert.match(denied.message, /access was denied/);
});
test('relay configuration requires HTTPS and strips dynamic hop headers',()=>{
 for(const url of ['http://example.com','https://user:pass@example.com','https://example.com/path','https://example.com/#secret'])assert.throws(()=>relayUrl(url));
 assert.equal(relayUrl('https://relay.example.com:8443').origin,'https://relay.example.com:8443');
 assert.deepEqual(proxyHeaders({connection:'x-secret','x-secret':'hidden',cookie:'pair','x-forwarded-host':'evil',upgrade:'websocket'}),{cookie:'pair'});
 assert.throws(()=>createRelay({domain:'relay.example.com',accessKey:'a'.repeat(32)}),/TLS/);
});

test('automatic enrollment issues a device-scoped credential and enforces rate limits', {timeout:20000}, async t=>{
 const f=await fixture(t,{enrollment:true,enrollmentLimit:2});
 const a=crypto.randomBytes(32).toString('base64url'), b=crypto.randomBytes(32).toString('base64url');
 const headers={'x-airdrop-device':a,'content-length':'0'};
 const first=await f.request(f.url+'/v1/enroll',{method:'POST',headers});assert.equal(first.status,200);
 const key=JSON.parse(first.body).accessKey;assert.match(key,/^device\.[a-f0-9]{64}$/);assert.notEqual(key,f.accessKey);
 const foreign=await f.request(f.url+'/v1/control',{method:'POST',headers:{authorization:'Bearer '+key,'x-airdrop-device':b}});assert.equal(foreign.status,401);
 const binary = process.env.AIRDROP_TEST_RUST_RELAY_CLIENT;
 const enroll = binary
   ? () => require('../lib/rust-relay-client').enrollRust(binary, {url:f.url,deviceKey:a,caFile:f.certFile,connectIp:'127.0.0.1'})
   : () => enrollDevice({url:f.url,deviceKey:a,transportOptions:{ca:f.cert,lookup}});
 assert.equal(await enroll(),key);
 const limited=await f.request(f.url+'/v1/enroll',{method:'POST',headers});assert.equal(limited.status,429);
 const {deviceId}=require('../lib/relay-protocol');
 const events=[];const client=f.createClient({accessKey:key,deviceKey:a,target:'http://127.0.0.1:1',onState:e=>events.push(e)});t.after(()=>client.stop());client.start();
 for(let i=0;i<100&&!events.some(e=>e.origin);i++)await new Promise(r=>setTimeout(r,10));
 assert.equal(new URL(events.find(e=>e.origin).origin).hostname,deviceId(a)+'.relay.test');
});

test('desktop Rust enrollment rejects invalid replies and closes an aborted TLS request', {
  skip: !process.env.AIRDROP_TEST_RUST_RELAY_CLIENT,
  timeout: 10000
}, async t => {
  const {dir, cert, key} = await certificates(t);
  const settings = {
    AIRDROP_RUST_RELAY_CLIENT_BIN: process.env.AIRDROP_TEST_RUST_RELAY_CLIENT,
    AIRDROP_RELAY_CA_FILE: path.join(dir, 'cert'),
    AIRDROP_RELAY_CONNECT_IP: '127.0.0.1'
  };
  for (const [name, value] of Object.entries(settings)) {
    const previous = process.env[name];
    process.env[name] = value;
    t.after(() => { if (previous === undefined) delete process.env[name]; else process.env[name] = previous; });
  }
  let reply;
  let connected, disconnected;
  const pending = new Promise(resolve => { connected = resolve; });
  const closed = new Promise(resolve => { disconnected = resolve; });
  const requests = [];
  const server = https.createServer({cert,key}, (req, res) => {
    requests.push({method:req.method, path:req.url, authorization:req.headers.authorization,
      deviceKey:req.headers['x-airdrop-device'], length:req.headers['content-length']});
    if (reply !== undefined) return res.end(reply);
    res.once('close', disconnected);
    connected();
  });
  const port = await listen(server);
  t.after(async () => {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  });
  const opts = { url: 'https://relay.test:' + port, deviceKey: crypto.randomBytes(32).toString('base64url') };
  reply = 'x'.repeat(2049);
  await assert.rejects(enrollDevice(opts), /Invalid connection service response/);
  reply = JSON.stringify({ accessKey: 'invalid' });
  await assert.rejects(enrollDevice(opts), /could not register this computer/);
  reply = undefined;
  const controller = new AbortController();
  const enrollment = assert.rejects(enrollDevice({ ...opts, signal: controller.signal }), { name: 'AbortError' });
  await pending;
  controller.abort();
  await Promise.all([enrollment, closed]);
  assert.equal(requests.length, 3);
  for (const request of requests) {
    assert.deepEqual(request, {
      method:'POST', path:'/v1/enroll', authorization:undefined, deviceKey:opts.deviceKey, length:'0'
    });
  }
});
