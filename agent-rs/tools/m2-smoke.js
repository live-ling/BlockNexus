'use strict';
// Rust Agent M2 smoke test against a real Node AgentHub:
//   - instance.create (source:url) downloads a tiny fake server jar via HTTP
//   - instance.list / instance.start / instance.console / instance.command
//   - instance.restart / instance.stop / instance.delete
//   - optional real network checks for mc.versions / core.catalogs (BLOCKNEXUS_SMOKE_NET=1)
//
// Requires a JDK (`javac` + `jar`) on the machine running the smoke test.
//   cargo build --manifest-path agent-rs/Cargo.toml
//   node agent-rs/tools/m2-smoke.js
//   BLOCKNEXUS_SMOKE_NET=1 node agent-rs/tools/m2-smoke.js

const fs = require('fs');
const os = require('os');
const path = require('path');
const net = require('net');
const http = require('http');
const crypto = require('crypto');
const { spawn, execFileSync } = require('child_process');
const { EventEmitter } = require('events');

const ROOT = path.join(__dirname, '..', '..');
const { AgentHub } = require(path.join(ROOT, 'panel', 'agentlink.js'));

function findBinary() {
  if (process.env.BLOCKNEXUS_AGENT_BIN) return process.env.BLOCKNEXUS_AGENT_BIN;
  const exe = process.platform === 'win32' ? 'blocknexus-agent.exe' : 'blocknexus-agent';
  for (const d of ['debug', 'release']) {
    const p = path.join(ROOT, 'agent-rs', 'target', d, exe);
    if (fs.existsSync(p)) return p;
  }
  throw new Error('Rust agent binary not found; set BLOCKNEXUS_AGENT_BIN');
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
    const once = () => {
      const sock = net.connect({ host: '127.0.0.1', port });
      let done = false;
      const finish = (ok) => {
        if (done) return;
        done = true;
        sock.destroy();
        if (ok) return resolve();
        if (Date.now() > deadline) return reject(new Error('Rust agent did not open its port'));
        setTimeout(once, 100);
      };
      sock.setTimeout(500, () => finish(false));
      sock.once('connect', () => finish(true));
      sock.once('error', () => finish(false));
    };
    once();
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

async function waitUntil(fn, timeoutMs, what) {
  const deadline = Date.now() + timeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    try {
      last = await fn();
      if (last) return last;
    } catch {}
    await sleep(200);
  }
  throw new Error(`等待超时: ${what} (last=${JSON.stringify(last)})`);
}

function buildFakeJar(dir) {
  if (process.env.BLOCKNEXUS_SMOKE_FAKE_JAR) return process.env.BLOCKNEXUS_SMOKE_FAKE_JAR;
  const javaFile = path.join(dir, 'FakeServer.java');
  const classes = path.join(dir, 'classes');
  fs.mkdirSync(classes, { recursive: true });
  fs.writeFileSync(
    javaFile,
    [
      'import java.io.*;',
      'public class FakeServer {',
      '  public static void main(String[] args) throws Exception {',
      '    System.out.println("FakeServer starting");',
      '    System.out.println("Done (0.123s)! For help, type \\"help\\"");',
      '    BufferedReader r = new BufferedReader(new InputStreamReader(System.in));',
      '    String line;',
      '    while ((line = r.readLine()) != null) {',
      '      System.out.println("[FakeServer] got: " + line);',
      '      if (line.trim().equals("stop")) { System.out.println("Stopping server"); break; }',
      '    }',
      '  }',
      '}',
    ].join('\n'),
  );
  execFileSync('javac', ['-d', classes, javaFile], { stdio: 'pipe', windowsHide: true });
  const manifest = path.join(dir, 'MANIFEST.MF');
  fs.writeFileSync(manifest, 'Manifest-Version: 1.0\nMain-Class: FakeServer\n\n');
  const jarFile = path.join(dir, 'fake-server.jar');
  execFileSync('jar', ['cfm', jarFile, manifest, '-C', classes, '.'], { stdio: 'pipe', windowsHide: true });
  return jarFile;
}

async function main() {
  const bin = findBinary();
  const port = await getFreePort();
  const id = 'srv_rustm2';
  const token = crypto.randomBytes(32).toString('base64url');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'blocknexus-rust-m2-'));
  const jarDir = path.join(tmp, 'jar-build');
  fs.mkdirSync(jarDir, { recursive: true });
  const fakeJar = buildFakeJar(jarDir);
  const jarBytes = fs.readFileSync(fakeJar);

  const httpServer = http.createServer((req, res) => {
    if (req.url === '/fake-server.jar') {
      res.writeHead(200, { 'Content-Type': 'application/java-archive', 'Content-Length': String(jarBytes.length) });
      res.end(jarBytes);
    } else {
      res.writeHead(404);
      res.end();
    }
  });
  await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
  const fileUrl = `http://127.0.0.1:${httpServer.address().port}/fake-server.jar`;

  let child = null;
  let hub = null;
  let childOut = '';
  try {
    child = spawn(
      bin,
      ['--listen', String(port), '--token', token, '--id', id, '--dir', tmp, '--instances', path.join(tmp, 'instances')],
      { cwd: ROOT, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true },
    );
    child.stdout.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stdout.write('  [rs] ' + d); });
    child.stderr.on('data', (d) => { childOut += d.toString(); if (process.env.DEBUG) process.stderr.write('  [rs] ' + d); });
    await waitForPort(port);

    const server = {
      id, name: 'rust-m2', host: '127.0.0.1', token,
      agent: { mode: 'outbound', host: '127.0.0.1', port, tls: false },
    };
    const cfg = {
      listServers: () => [server],
      getServer: (sid) => (sid === id ? server : null),
      updateServer: (sid, patch) => Object.assign(server, patch),
    };
    hub = new AgentHub(cfg, new EventEmitter());
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline && !hub.isOnline(id)) await sleep(100);
    check('AgentHub 上线', hub.isOnline(id), childOut.slice(-400));

    const javas = await hub.request(id, 'java.list', {}, 5000);
    check('java.list 返回 active/managed/system 结构', javas && javas.active && typeof javas.active === 'object' && Array.isArray(javas.managed) && 'system' in javas, JSON.stringify(javas));

    let events = [];
    hub.bus = new EventEmitter();
    hub.bus.on('broadcast', (e) => { if (e.type === 'agent-event') events.push(e); });

    const create = await hub.request(id, 'instance.create', {
      name: 'm2demo', version: 'test', source: 'url', url: fileUrl,
      port: 25567, memoryMB: 512, onlineMode: false, eula: true,
      motd: 'Rust M2 smoke',
    }, 15000);
    check('instance.create 立即返回下载已开始', create && create.ok === true && create.download === 'started', JSON.stringify(create));

    const stopped = await waitUntil(async () => {
      const list = await hub.request(id, 'instance.list', {}, 5000);
      const rec = list.find((x) => x.name === 'm2demo');
      return rec && rec.status === 'stopped' ? rec : null;
    }, 15000, '核心下载完成 → stopped');
    check('核心下载完成并进入 stopped', stopped.source === 'url' && stopped.version === 'test', JSON.stringify({ status: stopped.status, source: stopped.source }));
    check('自动生成 eula.txt / server.properties', fs.readFileSync(path.join(tmp, 'instances', 'm2demo', 'eula.txt'), 'utf8').includes('eula=true') && fs.readFileSync(path.join(tmp, 'instances', 'm2demo', 'server.properties'), 'utf8').includes('server-port=25567'));
    check('install.progress 事件已推送', events.some((e) => e.event === 'install.progress' && e.data && e.data.instance === 'm2demo'), JSON.stringify(events.slice(0, 2)));

    const started = await hub.request(id, 'instance.start', { name: 'm2demo' }, 15000);
    check('instance.start 返回 pid', started && started.ok === true && Number(started.pid) > 0, JSON.stringify(started));
    const running = await waitUntil(async () => {
      const list = await hub.request(id, 'instance.list', {}, 5000);
      const rec = list.find((x) => x.name === 'm2demo');
      return rec && rec.status === 'running' ? rec : null;
    }, 15000, 'FakeServer 打印 Done → running');
    const firstPid = running.pid;
    check('实例进入 running 且有 pid', Number(firstPid) > 0);

    await waitUntil(async () => {
      const c = await hub.request(id, 'instance.console', { name: 'm2demo', tail: 50 }, 5000);
      return c.lines.some((l) => String(l.text || l).includes('Done (0.123s)')) ? c : null;
    }, 5000, 'instance.console 出现 Done');
    check('instance.console 能读到启动日志', true);
    await waitUntil(async () => {
      const c = await hub.request(id, 'instance.console', { name: 'm2demo', tail: 50 }, 5000);
      return c.lines.some((l) => String(l.text || l).includes('服务器已就绪')) ? c : null;
    }, 5000, '就绪提示');

    await hub.request(id, 'instance.command', { name: 'm2demo', cmd: 'hello-from-panel' }, 5000);
    await waitUntil(async () => {
      const c = await hub.request(id, 'instance.console', { name: 'm2demo', tail: 80 }, 5000);
      return c.lines.some((l) => String(l.text || l).includes('[FakeServer] got: hello-from-panel')) ? c : null;
    }, 5000, '指令进入 Java stdin');
    check('instance.command 写入 stdin 并有回显', true);

    const restarted = await hub.request(id, 'instance.restart', { name: 'm2demo' }, 20000);
    check('instance.restart 返回 ok', restarted && restarted.ok === true, JSON.stringify(restarted));
    const afterRestart = await waitUntil(async () => {
      const list = await hub.request(id, 'instance.list', {}, 5000);
      const rec = list.find((x) => x.name === 'm2demo');
      return rec && rec.status === 'running' && rec.pid !== firstPid ? rec : null;
    }, 15000, '重启后 running 且 pid 变化');
    check('重启后是新的 Java 进程', afterRestart.pid !== firstPid, `${firstPid} → ${afterRestart.pid}`);

    const stoppedRes = await hub.request(id, 'instance.stop', { name: 'm2demo' }, 5000);
    check('instance.stop 返回 stopping', stoppedRes && stoppedRes.ok === true && stoppedRes.stopping === true, JSON.stringify(stoppedRes));
    await waitUntil(async () => {
      const list = await hub.request(id, 'instance.list', {}, 5000);
      const rec = list.find((x) => x.name === 'm2demo');
      return rec && rec.status === 'stopped' ? rec : null;
    }, 10000, 'stop 后变为 stopped');
    check('instance.stop 后进程退出且状态为 stopped', true);

    const del = await hub.request(id, 'instance.delete', { name: 'm2demo', backupFirst: false, force: false }, 15000);
    check('instance.delete 成功', del && del.ok === true, JSON.stringify(del));
    const listAfter = await hub.request(id, 'instance.list', {}, 5000);
    check('delete 后实例从列表/目录消失', !listAfter.some((x) => x.name === 'm2demo') && !fs.existsSync(path.join(tmp, 'instances', 'm2demo')));

    if (process.env.BLOCKNEXUS_SMOKE_NET === '1') {
      console.log('检查真实核心目录 API（依赖外网）…');
      const mv = await hub.request(id, 'mc.versions', {}, 90000);
      check('mc.versions 返回版本列表', mv && Array.isArray(mv.versions) && mv.versions.length > 0 && !!mv.latest, JSON.stringify({ latest: mv && mv.latest, n: mv && mv.versions && mv.versions.length }));
      const cats = await hub.request(id, 'core.catalogs', {}, 120000);
      check('core.catalogs: vanilla/paper 有版本', cats && cats.catalogs && cats.catalogs.vanilla && cats.catalogs.vanilla.ok && cats.catalogs.paper && cats.catalogs.paper.ok, JSON.stringify(Object.fromEntries(Object.entries(cats.catalogs || {}).map(([k, v]) => [k, { ok: v.ok, err: v.error }]))));

      if (process.env.BLOCKNEXUS_SMOKE_REAL_CORE) {
        const kind = process.env.BLOCKNEXUS_SMOKE_REAL_CORE;
        const version = process.env.BLOCKNEXUS_SMOKE_CORE_VERSION || '1.21.8';
        console.log(`下载真实 ${kind} ${version} 核心（约几十 MB，仅到 ready 不启动）…`);
        const rc = await hub.request(id, 'instance.create', {
          name: 'realcore', version, source: kind, port: 25568, memoryMB: 512,
          onlineMode: false, eula: true,
        }, 15000);
        check(`真实 ${kind} instance.create 返回`, rc && rc.ok === true);
        const realTimeout = Number(process.env.BLOCKNEXUS_SMOKE_REAL_TIMEOUT || 600000);
        const realDeadline = Date.now() + realTimeout;
        let ready = null;
        let lastRec = null;
        while (Date.now() < realDeadline) {
          const list = await hub.request(id, 'instance.list', {}, 5000);
          const rec = list.find((x) => x.name === 'realcore');
          lastRec = rec || null;
          if (rec && rec.status === 'failed') throw new Error(`核心安装失败: ${rec.error}`);
          if (rec && rec.status === 'stopped') { ready = rec; break; }
          await sleep(500);
        }
        if (!ready) throw new Error(`等待超时: 真实 ${kind} 核心下载完成 → stopped (last=${JSON.stringify(lastRec)})`);
        const jarPath = path.join(tmp, 'instances', 'realcore', 'server.jar');
        const jarSize = fs.existsSync(jarPath) ? fs.statSync(jarPath).size : 0;
        check(`真实 ${kind} 核心落位 server.jar`, jarSize > 1024 * 1024 && ready.version === version && !!ready.build, JSON.stringify({ kind, version: ready.version, build: ready.build, bytes: jarSize }));
        await hub.request(id, 'instance.delete', { name: 'realcore', backupFirst: false, force: false }, 15000);
      }
    }
  } finally {
    if (hub) {
      try { clearInterval(hub.syncTimer); } catch {}
      try { hub.stopOutbound(id); } catch {}
      for (const c of hub.conns.values()) { try { c.ws.close(); } catch {} }
      await sleep(200);
    }
    if (child) { try { child.kill(); } catch {} }
    await sleep(300);
    try { await new Promise((r) => httpServer.close(r)); } catch {}
    try { fs.rmSync(tmp, { recursive: true, force: true }); } catch {}
  }

  console.log(`\n${pass}/${total} rust-agent M2 smoke checks passed`);
  process.exit(pass === total ? 0 : 1);
}

main().catch((e) => {
  console.error('Rust agent M2 smoke failed:', e && e.stack ? e.stack : e);
  process.exit(1);
});
