'use strict';
// AgentHub 外向连接的「停止后立刻重启」回归测试。
//
// 真机现象：安装流程收尾会 hub.stopOutbound(id) + hub.syncOutbound()。旧实现里
// 被停掉的旧 WebSocket 的 close 回调只检查 outbound.has(id)，而此时新状态已经登记，
// 于是旧状态也排了一次重连 —— 两套循环同时存在，每隔几秒互相 kick，
// 日志刷屏「新连接接入」，面板上的服务器反复在线/离线。
// 这里用本地真 WebSocket 服务端 + 不完成业务握手的连接复现，并断言不会出现第三条连接。
// 运行：node agent/test-agentlink-outbound.js

const path = require('path');
const { EventEmitter } = require('events');
const { WebSocketServer } = require('ws');
const ROOT = path.join(__dirname, '..');
const { AgentHub } = require(path.join(ROOT, 'panel', 'agentlink.js'));

let pass = 0;
let total = 0;
function check(name, cond, detail = '') {
  total++;
  if (cond) pass++;
  console.log(`${cond ? 'PASS' : 'FAIL'} | ${name}${detail ? ' — ' + detail : ''}`);
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(cond, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (cond()) return true;
    await sleep(20);
  }
  return cond();
}

async function main() {
  const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise((resolve, reject) => {
    wss.once('listening', resolve);
    wss.once('error', reject);
  });
  let connections = 0;
  wss.on('connection', () => {
    connections++;
    // 故意不完成业务握手：连接停在 await-challenge / await-hello 阶段
  });

  const id = 'srv_outbound_race';
  const token = Buffer.from('0123456789abcdef0123456789abcdef').toString('base64url');
  const server = {
    id,
    host: '127.0.0.1',
    token,
    agent: { mode: 'outbound', host: '127.0.0.1', port: wss.address().port, tls: false },
  };
  const config = {
    listServers: () => [server],
    getServer: (sid) => (sid === id ? server : null),
    updateServer: () => {},
  };
  const hub = new AgentHub(config, new EventEmitter());
  try {
    hub.startOutbound(id);
    check('旧连接建立', await waitFor(() => connections === 1), `connections=${connections}`);
    await sleep(150);

    // 安装收尾里真实发生的顺序：停旧循环 → 立刻为新配置重建
    hub.stopOutbound(id);
    hub.startOutbound(id);
    check('重建后建立新连接', await waitFor(() => connections >= 2), `connections=${connections}`);

    // 旧 ws 的 close 回调若仍为旧状态安排重连，会在初始延迟 3s 后冒出第 3 条连接
    await sleep(3800);
    check('旧连接的 close 不再安排重连（没有第 3 条连接）', connections === 2, `connections=${connections}`);

    // 再快速 stop/start 几次，旧状态越多越容易露馅
    for (let i = 0; i < 3; i++) {
      hub.stopOutbound(id);
      hub.startOutbound(id);
      await sleep(80);
    }
    const afterBurst = connections;
    await sleep(3600);
    check('连续重启也只保留当前这一套重连循环', connections === afterBurst, `${afterBurst} → ${connections}`);
  } finally {
    clearInterval(hub.syncTimer);
    hub.stopOutbound(id);
    for (const client of wss.clients) {
      try {
        client.terminate();
      } catch {}
    }
    await new Promise((resolve) => wss.close(resolve));
  }

  console.log(`\n${pass}/${total} passed`);
  process.exit(pass === total ? 0 : 1);
}

main().catch((e) => {
  console.error('AgentHub 重连测试异常:', e);
  process.exit(1);
});
