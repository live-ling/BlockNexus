'use strict';
// Node-panel inbound-mode ↔ Rust-agent (`--panel`) smoke test (M1).
//
// Uses the real AgentHub.handleUpgrade (the same code path as the panel's
// HTTP server when an Agent connects in inbound mode), then checks that the
// Rust Agent's client-side handshake and encrypted RPC loop work.

const fs = require('fs');
const os = require('os');
const path = require('path');
const http = require('http');
const https = require('https');
const crypto = require('crypto');
const { spawn } = require('child_process');
const { EventEmitter } = require('events');

const ROOT = path.join(__dirname, '..', '..');
const { AgentHub } = require(path.join(ROOT, 'panel', 'agentlink.js'));

function findBinary() {
  if (process.env.BLOCKNEXUS_AGENT_BIN) return process.env.BLOCKNEXUS_AGENT_BIN;
  const exe = process.platform === 'win32' ? 'blocknexus-agent.exe' : 'blocknexus-agent';
  const candidates = [
    path.join(ROOT, 'agent-rs', 'target', 'debug', exe),
    path.join(ROOT, 'agent-rs', 'target', 'release', exe),
  ];
  for (const c of candidates) if (fs.existsSync(c)) return c;
  throw new Error(`Rust agent binary not found; tried:\n  ${candidates.join('\n  ')}\nSet BLOCKNEXUS_AGENT_BIN`);
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let pass = 0;
let total = 0;
function check(name, cond, detail = '') {
  total++;
  if (cond) pass++;
  console.log(`${cond ? 'PASS' : 'FAIL'} | ${name}${detail ? ' — ' + detail : ''}`);
}

async function main() {
  const bin = findBinary();
  const id = 'srv_rustconnect01';
  const token = crypto.randomBytes(32).toString('base64url');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'blocknexus-rust-connect-'));
  const instDir = path.join(tmp, 'instances', 'demo');
  fs.mkdirSync(instDir, { recursive: true });
  fs.writeFileSync(
    path.join(instDir, 'blocknexus.json'),
    JSON.stringify({ name: 'demo', version: '1.21.1', source: 'vanilla', port: 25566, memoryMB: 512, installState: 'ready', launch: { kind: 'jar', file: 'server.jar' } }),
  );
  fs.writeFileSync(path.join(instDir, 'server.jar'), 'stub');

  const server = { id, name: 'rust-connect-smoke', host: '127.0.0.1', token, agent: { mode: 'inbound', port: 0 } };
  const cfg = {
    listServers: () => [server],
    getServer: (sid) => (sid === id ? server : null),
    updateServer: (sid, patch) => Object.assign(server, patch),
  };
  const hub = new AgentHub(cfg, new EventEmitter());
  const tlsCert = process.env.BLOCKNEXUS_SMOKE_TLS_CERT || '';
  const tlsKey = process.env.BLOCKNEXUS_SMOKE_TLS_KEY || '';
  const useTls = !!(tlsCert && tlsKey);
  const handler = (req, res) => { res.writeHead(404); res.end(); };
  const httpServer = useTls
    ? https.createServer({ cert: fs.readFileSync(tlsCert), key: fs.readFileSync(tlsKey) }, handler)
    : http.createServer(handler);
  httpServer.on('upgrade', (req, socket, head) => hub.handleUpgrade(req, socket, head));
  await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
  const port = httpServer.address().port;

  let child = null;
  let childOut = '';
  try {
    const panelUrl = `${useTls ? 'wss' : 'ws'}://127.0.0.1:${port}`;
    const childArgs = ['--panel', panelUrl, '--token', token, '--id', id, '--dir', tmp, '--instances', path.join(tmp, 'instances')];
    if (useTls) childArgs.push('--insecure');
    child = spawn(bin, childArgs, {
      cwd: ROOT, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
    });
    child.stdout.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stdout.write('  [rs] ' + d); });
    child.stderr.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stderr.write('  [rs] ' + d); });

    const deadline = Date.now() + 15000;
    while (Date.now() < deadline && !hub.isOnline(id)) await sleep(100);
    check('Rust Agent --panel 回连并完成握手', hub.isOnline(id), childOut.trim().slice(-600));
    const hiDeadline = Date.now() + 3000;
    while (Date.now() < hiDeadline && !(server.info && server.info.runtime === 'rust')) await sleep(50);
    check('hi 事件已上报 Rust 运行时', server.info && server.info.runtime === 'rust', JSON.stringify(server.info && server.info.runtime));

    const ping = await hub.request(id, 'ping', {}, 5000);
    check('回连模式 ping RPC', ping && ping.pong === true, JSON.stringify(ping));
    const info = await hub.request(id, 'sys.info', {}, 5000);
    check('回连模式 sys.info', info && info.agentVersion === '0.5.6' && info.runtime === 'rust');
    const instances = await hub.request(id, 'instance.list', {}, 5000);
    check('回连模式 instance.list', Array.isArray(instances) && instances.length === 1 && instances[0].name === 'demo');

    // A second heartbeat/request proves the encrypted channel persists.
    await sleep(1000);
    const ping2 = await hub.request(id, 'ping', {}, 5000);
    check('加密通道持续可用', ping2 && ping2.pong === true);
  } finally {
    try { clearInterval(hub.syncTimer); } catch {}
    try { hub.stopOutbound(id); } catch {}
    for (const c of hub.conns.values()) { try { c.ws.close(); } catch {} }
    if (child) { try { child.kill(); } catch {} }
    await sleep(200);
    try { await new Promise((resolve) => httpServer.close(resolve)); } catch {}
    try { fs.rmSync(tmp, { recursive: true, force: true }); } catch {}
  }

  console.log(`\n${pass}/${total} rust-agent connect smoke checks passed`);
  process.exit(pass === total ? 0 : 1);
}

main().catch((e) => {
  console.error('Rust agent connect smoke test failed:', e && e.stack ? e.stack : e);
  process.exit(1);
});
