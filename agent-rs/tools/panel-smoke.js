'use strict';
// Node-panel ↔ Rust-agent protocol smoke test (M1).
//
// Spawns the Rust binary in `--listen` mode against a real AgentHub from the
// existing Node panel, then checks the encrypted handshake, `hi` event, and
// basic RPCs. No real MC server / Java install is required.
//
// Usage:
//   cargo build --manifest-path agent-rs/Cargo.toml
//   node agent-rs/tools/panel-smoke.js
//   BLOCKNEXUS_AGENT_BIN=/path/to/blocknexus-agent node agent-rs/tools/panel-smoke.js
//   BLOCKNEXUS_SMOKE_TLS_CERT=cert.pem BLOCKNEXUS_SMOKE_TLS_KEY=key.pem \
//     node agent-rs/tools/panel-smoke.js   # TLS listen + panel certificate pin check

const fs = require('fs');
const os = require('os');
const path = require('path');
const net = require('net');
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

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
  });
}

function waitForPort(port, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const tryOnce = () => {
      const sock = net.connect({ host: '127.0.0.1', port });
      let done = false;
      const finish = (ok) => {
        if (done) return;
        done = true;
        sock.destroy();
        if (ok) return resolve();
        if (Date.now() > deadline) return reject(new Error('Rust agent did not open its port in time'));
        setTimeout(tryOnce, 100);
      };
      sock.setTimeout(500, () => finish(false));
      sock.once('connect', () => finish(true));
      sock.once('error', () => finish(false));
    };
    tryOnce();
  });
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
  const port = await getFreePort();
  const id = 'srv_rustsmoke01';
  const token = crypto.randomBytes(32).toString('base64url');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'blocknexus-rust-smoke-'));
  const instDir = path.join(tmp, 'instances', 'demo');
  fs.mkdirSync(instDir, { recursive: true });
  fs.writeFileSync(
    path.join(instDir, 'blocknexus.json'),
    JSON.stringify({
      name: 'demo', version: '1.21.1', source: 'vanilla', port: 25566,
      memoryMB: 512, onlineMode: true, installState: 'ready',
      launch: { kind: 'jar', file: 'server.jar' }, createdAt: Date.now(),
    }),
  );
  fs.writeFileSync(path.join(instDir, 'server.properties'), 'max-players=33\n');
  fs.writeFileSync(path.join(instDir, 'server.jar'), 'stub');

  let child = null;
  let hub = null;
  let childOut = '';
  const tlsCert = process.env.BLOCKNEXUS_SMOKE_TLS_CERT || '';
  const tlsKey = process.env.BLOCKNEXUS_SMOKE_TLS_KEY || '';
  const useTls = !!(tlsCert && tlsKey);
  const tlsFingerprint = useTls
    ? new crypto.X509Certificate(fs.readFileSync(tlsCert)).fingerprint256
    : '';
  try {
    console.log(`spawn: ${bin} --listen ${port}${useTls ? ' (TLS)' : ''}`);
    const childArgs = ['--listen', String(port), '--token', token, '--id', id, '--dir', tmp, '--instances', path.join(tmp, 'instances')];
    if (useTls) childArgs.push('--tls-cert', tlsCert, '--tls-key', tlsKey);
    child = spawn(bin, childArgs, { cwd: ROOT, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    child.stdout.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stdout.write('  [rs] ' + d); });
    child.stderr.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stderr.write('  [rs] ' + d); });
    child.on('exit', (code, sig) => {
      if (process.env.DEBUG) console.log(`rust agent exited code=${code} sig=${sig}`);
    });
    await waitForPort(port);
    check('Rust Agent 已监听端口', true);

    const server = {
      id, name: 'rust-smoke', host: '127.0.0.1', token,
      agent: {
        mode: 'outbound', host: '127.0.0.1', port,
        tls: useTls, tlsFingerprint,
      },
    };
    const cfg = {
      listServers: () => [server],
      getServer: (sid) => (sid === id ? server : null),
      updateServer: (sid, patch) => Object.assign(server, patch),
    };
    hub = new AgentHub(cfg, new EventEmitter());

    const onlineDeadline = Date.now() + 10000;
    while (Date.now() < onlineDeadline && !hub.isOnline(id)) await sleep(100);
    check('Node AgentHub 通过加密握手上线', hub.isOnline(id), childOut.trim().slice(-500));

    const ping = await hub.request(id, 'ping', {}, 5000);
    check('ping RPC', ping && ping.pong === true && typeof ping.ts === 'number', JSON.stringify(ping));

    const info = await hub.request(id, 'sys.info', {}, 5000);
    check('sys.info: 身份与运行时', info && info.agentVersion === '0.5.6' && info.runtime === 'rust' && info.hostname, JSON.stringify({ agentVersion: info && info.agentVersion, runtime: info && info.runtime }));
    check('sys.info: 面板所需字段', info && typeof info.os === 'string' && info.distro && typeof info.memTotalMB === 'number' && info.java && typeof info.java === 'object');
    check('sys.info: instancesDir 指向配置目录', info && path.resolve(info.instancesDir) === path.resolve(tmp, 'instances'), info && info.instancesDir);

    const stats = await hub.request(id, 'sys.stats', {}, 5000);
    check('sys.stats 结构', stats && typeof stats.memTotalMB === 'number' && 'cpuPct' in stats && 'disk' in stats && stats.self && typeof stats.self.rssMB === 'number', JSON.stringify(stats));

    const instances = await hub.request(id, 'instance.list', {}, 5000);
    check('instance.list 读取 blocknexus.json', Array.isArray(instances) && instances.length === 1 && instances[0].name === 'demo', JSON.stringify(instances));
    check('instance.list 计算 status/maxPlayers/tracking', instances && instances[0] && instances[0].status === 'stopped' && instances[0].maxPlayers === 33 && instances[0].tracking && instances[0].tracking.players === true, JSON.stringify(instances && instances[0]));

    let unknownErr = null;
    try {
      await hub.request(id, 'does.not.exist', {}, 3000);
    } catch (e) {
      unknownErr = e;
    }
    check('未知操作返回错误而不是挂起', !!unknownErr && /未知操作/.test(String(unknownErr.message)), unknownErr && unknownErr.message);

    const hi = server.info;
    check('hi 事件把 info 落到了服务器记录', !!hi && hi.agentVersion === '0.5.6' && hi.runtime === 'rust', JSON.stringify(hi && hi.agentVersion));
  } finally {
    if (hub) {
      try { clearInterval(hub.syncTimer); } catch {}
      try { hub.stopOutbound(id); } catch {}
      for (const c of hub.conns.values()) { try { c.ws.close(); } catch {} }
      await sleep(150);
    }
    if (child) { try { child.kill(); } catch {} }
    await sleep(200);
    try { fs.rmSync(tmp, { recursive: true, force: true }); } catch {}
  }

  console.log(`\n${pass}/${total} rust-agent smoke checks passed`);
  process.exit(pass === total ? 0 : 1);
}

main().catch((e) => {
  console.error('Rust agent smoke test failed:', e && e.stack ? e.stack : e);
  process.exit(1);
});
