'use strict';
// 远程安装 Agent 后的「端口真的在监听 + 自动放行本机防火墙」回归测试。
//
// 真机踩到的坑（2026-12-17）：VM 上装了 1Panel（iptables 后端），1PANEL_BASIC 链里
// 没有 Agent 端口，INPUT 末尾的 1PANEL_BASIC_AFTER 把包全 DROP。systemd 报 active、
// 日志也写「安装完成。Agent 正在监听 …」，面板却一直连不上——安装器既没验证端口监听，
// 也没放行防火墙。这里用可注入的 runCmd 把探测/放行命令序列钉住（不需要真实 SSH）。
// ⚠ 放行/校验都必须走 server.agent.port（用户可能在前面的快速添加步骤里设置自定义端口），
//   所以下面主体用例故意用 24567 这种非默认端口断言，避免把 3099 写死。
// 运行：node agent/test-install-firewall.js

const path = require('path');
const ROOT = path.join(__dirname, '..');
const {
  isListeningOnPort,
  allowAgentPortFirewall,
  resolveAgentPort,
} = require(path.join(ROOT, 'panel', 'ssh.js'));

const CUSTOM = 24567;

let pass = 0;
let total = 0;
function check(name, cond, detail = '') {
  total++;
  if (cond) pass++;
  console.log(`${cond ? 'PASS' : 'FAIL'} | ${name}${detail ? ' — ' + detail : ''}`);
}

function fakeRun(handler) {
  const calls = [];
  return {
    calls,
    run: async (_conn, cmd) => {
      calls.push(cmd);
      return handler(cmd, calls.length) || { code: 0, out: '' };
    },
  };
}

const SS_OUT = [
  'State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process',
  'LISTEN 0      511          0.0.0.0:3099       0.0.0.0:*',
  'LISTEN 0      4096           [::]:22            [::]:*',
  'LISTEN 0      511          0.0.0.0:13099      0.0.0.0:*',
  `LISTEN 0      511          0.0.0.0:${CUSTOM}      0.0.0.0:*`,
].join('\n');

check('监听探测：识别 0.0.0.0:3099', isListeningOnPort(SS_OUT, 3099) === true);
check('监听探测：识别自定义端口 24567', isListeningOnPort(SS_OUT, CUSTOM) === true);
check('监听探测：识别 [::]:22', isListeningOnPort(SS_OUT, 22) === true);
check('监听探测：不把 13099 当 3099', isListeningOnPort(SS_OUT, 309) === false);
check('监听探测：空输出不算监听', isListeningOnPort('', 3099) === false);
check(
  '监听探测：兼容 netstat 输出（本地地址也在第 4 列）',
  isListeningOnPort('Proto Recv-Q Send-Q Local Address Foreign Address State\ntcp6 0 0 :::24567 :::* LISTEN', CUSTOM) === true,
);

check('端口解析：自定义端口 24567 原样使用（不能回头用默认 3099）', resolveAgentPort({ agent: { port: CUSTOM } }) === CUSTOM);
check('端口解析：字符串端口也接受', resolveAgentPort({ agent: { port: String(CUSTOM) } }) === CUSTOM);
check('端口解析：未填时才回退默认 3099', resolveAgentPort({ agent: {} }) === 3099);

async function main() {
  // ---------- 1Panel：iptables 链 + 持久化文件 ----------
  {
    const logs = [];
    let added = false;
    const f = fakeRun((cmd) => {
      if (/ufw status/.test(cmd)) return { code: 0, out: 'Status: inactive\n' };
      if (/firewall-cmd --state/.test(cmd)) return { code: 0, out: 'not running\n' };
      if (/iptables -S INPUT/.test(cmd)) return { code: 0, out: '1panel\n' };
      if (/iptables -C 1PANEL_BASIC/.test(cmd)) return { code: added ? 0 : 1, out: '' };
      if (/iptables -A 1PANEL_BASIC/.test(cmd)) {
        added = true;
        return { code: 0, out: '' };
      }
      if (/1panel_basic\.rules/.test(cmd)) return { code: 0, out: 'persisted\n' };
      return { code: 0, out: '' };
    });
    const handled = await allowAgentPortFirewall(null, '', CUSTOM, (t) => logs.push(String(t)), f.run);
    check('1Panel：识别到 1panel 后端', handled.includes('1panel'), JSON.stringify(handled));
    const addCmd = f.calls.find((c) => /iptables -A 1PANEL_BASIC/.test(c));
    check('1Panel：追加的规则放行的是用户自定义端口（不是 3099）', !!addCmd && /--dport 24567 -j ACCEPT/.test(addCmd) && !/3099/.test(addCmd), addCmd || '');
    const persistCmd = f.calls.find((c) => /1panel_basic\.rules\.tmp/.test(c));
    check(
      '1Panel：按 1Panel 自己的持久化文件格式重写 rules 文件',
      !!persistCmd && /\/opt\/1panel\/firewall/.test(persistCmd) && /iptables -S 1PANEL_BASIC/.test(persistCmd),
    );
    check('1Panel：整个放行流程没有出现硬编码的 3099', !f.calls.some((c) => /3099/.test(c)));
    const text = logs.join('');
    check('1Panel：日志说明已放行自定义端口 24567', /1Panel/.test(text) && /已放行 TCP 24567/.test(text) && /持久化/.test(text), text);

    // 幂等：再装一次（iptables -C 命中）不得重复追加
    const again = await allowAgentPortFirewall(null, '', CUSTOM, (t) => logs.push(String(t)), f.run);
    const addCount = f.calls.filter((c) => /iptables -A 1PANEL_BASIC/.test(c)).length;
    check('1Panel：已有规则时不重复追加', again.includes('1panel') && addCount === 1, `addCount=${addCount}`);
  }

  // ---------- ufw ----------
  {
    const logs = [];
    const f = fakeRun((cmd) => {
      if (/ufw status/.test(cmd)) return { code: 0, out: 'Status: active\n' };
      if (/ufw allow/.test(cmd)) return { code: 0, out: 'Rule added\n' };
      if (/firewall-cmd --state/.test(cmd)) return { code: 0, out: 'not running\n' };
      if (/iptables -S INPUT/.test(cmd)) return { code: 1, out: '' };
      return { code: 0, out: '' };
    });
    const handled = await allowAgentPortFirewall(null, '', CUSTOM, (t) => logs.push(String(t)), f.run);
    check('ufw：调用 ufw allow 24567/tcp（自定义端口）', handled.includes('ufw') && f.calls.some((c) => /ufw allow 24567\/tcp/.test(c)));
    check('ufw：不会误改 firewalld / 1Panel', !f.calls.some((c) => /firewall-cmd --permanent|iptables -A/.test(c)));
    check('ufw：日志有放行说明', /检测到 ufw 防火墙，已放行 TCP 24567/.test(logs.join('')));
  }

  // ---------- firewalld ----------
  {
    const logs = [];
    const f = fakeRun((cmd) => {
      if (/ufw status/.test(cmd)) return { code: 0, out: 'Status: inactive\n' };
      if (/firewall-cmd --state/.test(cmd)) return { code: 0, out: 'running\n' };
      if (/firewall-cmd --permanent --add-port=24567\/tcp/.test(cmd)) return { code: 0, out: 'success\n' };
      if (/firewall-cmd --reload/.test(cmd)) return { code: 0, out: 'success\n' };
      if (/iptables -S INPUT/.test(cmd)) return { code: 1, out: '' };
      return { code: 0, out: '' };
    });
    const handled = await allowAgentPortFirewall(null, 'sudo ', CUSTOM, (t) => logs.push(String(t)), f.run);
    check('firewalld：永久加自定义端口并 reload', handled.includes('firewalld') && f.calls.some((c) => /--add-port=24567\/tcp/.test(c)) && f.calls.some((c) => /firewall-cmd --reload/.test(c)));
    const actions = f.calls.filter((c) => /firewall-cmd (?:--permanent|--reload)/.test(c));
    check('firewalld：修改命令带 sudo 前缀', actions.length === 2 && actions.every((c) => /^sudo firewall-cmd/.test(c)), actions.join(' | '));
  }

  // ---------- 没有可识别的防火墙：不乱改，提示手动检查 ----------
  {
    const logs = [];
    const f = fakeRun((cmd) => {
      if (/ufw status/.test(cmd)) return { code: 0, out: 'Status: inactive\n' };
      if (/firewall-cmd --state/.test(cmd)) return { code: 0, out: 'not running\n' };
      if (/iptables -S INPUT/.test(cmd)) return { code: 1, out: '' };
      return { code: 0, out: '' };
    });
    const handled = await allowAgentPortFirewall(null, '', CUSTOM, (t) => logs.push(String(t)), f.run);
    check('无防火墙：不返回后端', handled.length === 0, JSON.stringify(handled));
    check('无防火墙：不做任何修改命令', !f.calls.some((c) => /ufw allow|--add-port|--reload|iptables -A|iptables -C/.test(c)));
    check('无防火墙：提示里带的是自定义端口', /未检测到可自动配置的本机防火墙/.test(logs.join('')) && /TCP 24567/.test(logs.join('')));
  }

  // ---------- 放行失败不能假装成功 ----------
  {
    const logs = [];
    const f = fakeRun((cmd) => {
      if (/ufw status/.test(cmd)) return { code: 0, out: 'Status: active\n' };
      if (/ufw allow/.test(cmd)) return { code: 1, out: 'ERROR: permissions\n' };
      if (/firewall-cmd --state/.test(cmd)) return { code: 0, out: 'not running\n' };
      if (/iptables -S INPUT/.test(cmd)) return { code: 1, out: '' };
      return { code: 0, out: '' };
    });
    const handled = await allowAgentPortFirewall(null, '', CUSTOM, (t) => logs.push(String(t)), f.run);
    check('放行失败：不算已处理，日志明确报错', handled.length === 0 && /⚠ ufw 放行 TCP 24567 失败/.test(logs.join('')), logs.join(''));
  }

  // ---------- 端口必须是被安装配置约束的合法整数，不能拼进 shell ----------
  {
    let threw = false;
    try {
      await allowAgentPortFirewall(null, '', '24567; rm -rf /', () => {}, async () => ({ code: 0, out: '' }));
    } catch {
      threw = true;
    }
    check('非法端口：直接抛错，不执行任何远程命令', threw);
  }

  // ---------- 源码级：安装流程确实先等监听、再调用防火墙放行，且用配置端口 ----------
  {
    const fs = require('fs');
    const src = fs.readFileSync(path.join(ROOT, 'panel', 'ssh.js'), 'utf8');
    const body = src.slice(src.indexOf('async function installAgent('), src.indexOf('async function uninstallAgent('));
    check('installAgent 启动后等待端口监听', /await waitForPortListening\(conn, port\)/.test(body));
    check('安装监听端口来自 resolveAgentPort(server)（尊重自定义端口）', /const port = resolveAgentPort\(server\);/.test(body));
    check('agent.json 的 listen 也来自同一个端口解析', /listen: resolveAgentPort\(server\)/.test(body) && !/listen: server\.agent\.port \|\| 3099/.test(body));
    check('安装逻辑里没有硬编码 3099 兜底', !/server\.agent\.port\s*\|\|\s*3099/.test(body) && !/Number\(server\.agent\.port\)\s*\|\|\s*3099/.test(body));
    check('installAgent 监听失败会抛错并带服务日志', /端口没有在监听/.test(body) && /journalctl -u blocknexus-agent/.test(body));
    check('installAgent 监听成功后调用 allowAgentPortFirewall', /await allowAgentPortFirewall\(conn, sudo, port, log\)/.test(body));
    check('不再出现未验证就宣称「正在监听」的旧日志', !/安装完成。Agent 正在监听 \$\{server\.agent\.port/.test(src));
    check('1Panel 持久化文件名为 1panel_basic.rules', /1panel_basic\.rules/.test(src));
  }

  console.log(`\n${pass}/${total} passed`);
  process.exit(pass === total ? 0 : 1);
}

main().catch((e) => {
  console.error('安装防火墙测试异常:', e);
  process.exit(1);
});
