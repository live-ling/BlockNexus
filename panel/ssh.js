'use strict';
// SSH 安装器：连接远程服务器 → 安装/检查 Node.js → 上传 agent.js 与 agent.json →
// 注册 systemd 服务（无 systemd 则用 nohup 拉起）。
// 注意：建议使用 root 账户；非 root 用户需要免密 sudo。

const { Client } = require('ssh2');
const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const NODE_MIN_MAJOR = 16;
// tarball 回退用的 Node LTS 版本（distro 源/NodeSource 都装不上时）
const NODE_TARBALL_VERSION = 'v20.18.1';
// 仅在服务器记录里没填端口时才用的默认值；有配置时必须用 server.agent.port
// （用户在快速添加/服务器设置里可能改成任意自定义端口）。
const DEFAULT_AGENT_PORT = 3099;
function resolveAgentPort(server) {
  return Number(server && server.agent && server.agent.port) || DEFAULT_AGENT_PORT;
}

/**
 * 校验 server.host 是合法主机名 / IP。审计 R4 报告：
 * `server.host` 拼进远端 `sh -c` 命令（openssl -subj 的双引号嵌套可破出 → 命令注入）。
 * 主防线在 panel/api.js 的 isValidHost（拦截添加/修改服务器时的输入），
 * 本函数是**纵深防御**：哪怕将来引入新入口漏了校验，这里也会拒绝执行。
 * （注意：本函数**不替换** server.host，只是断言它是安全的——既不丢掉合法边界情形，
 * 也不会在「认为无毒」的口径下默默改写用户的值。）
 */
const HOSTNAME_LABEL_RE = /^[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?$/;
function assertSafeHost(h) {
  if (typeof h !== 'string') throw new Error(`server.host 非字符串：${typeof h}`);
  const v = h.trim();
  if (!v || v.length > 253) throw new Error(`server.host 长度异常：${v.length}`);
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(v)) {
    if (!v.split('.').every((o) => { const n = Number(o); return n >= 0 && n <= 255 && String(n) === String(Number(o)); })) {
      throw new Error(`server.host 不是合法 IPv4：${v}`);
    }
    return v;
  }
  if (v.includes(':') && /^(\[[0-9a-fA-F:]+\]|[0-9a-fA-F:]+)$/.test(v)) return v;
  if (v.endsWith('.') || !v.split('.').every((l) => HOSTNAME_LABEL_RE.test(l))) {
    throw new Error(`server.host 不是合法主机名/IP：${v}`);
  }
  return v;
}

/** SSH 主机密钥指纹（OpenSSH 风格 SHA256 base64，去掉尾部 = 填充） */
function hostKeyFingerprint(key) {
  const buf = Buffer.isBuffer(key) ? key : Buffer.from(String(key), 'binary');
  return 'SHA256:' + crypto.createHash('sha256').update(buf).digest('base64').replace(/=+$/, '');
}

/**
 * TOFU 主机密钥判定（单独成函数以便直接测试——它是这条防线的全部逻辑）。
 *
 * 不做校验的后果：任何能做中间人的人都能拿到 SSH 凭据并完全接管服务器。
 * 而「首次就必须人工核对指纹」对本项目的单人使用场景太重——用户手上通常
 * 没有服务器指纹，逼他核对只会让人把整个功能关掉。
 *
 * 因此采 TOFU（首次使用即信任），与 agent.tlsFingerprint 同一思路：
 *   · 首次（记录为空）：记录并放行；
 *   · 之后：比对，不一致即拒绝——挡住**后续**的中间人，
 *     以及服务器被重装/换机导致的密钥变更（会明确报错，而不是静默连到陌生主机）。
 *
 * ⚠ 已知边界：首次连接本身仍可能被中间人利用（TOFU 的固有代价）。
 *
 * @returns {{ ok: boolean, fingerprint: string, recorded: boolean, error: string|null }}
 */
function verifyHostKey(server, key) {
  const fp = hostKeyFingerprint(key);
  const known = String((server.ssh && server.ssh.hostKeyFingerprint) || '');
  if (!known) return { ok: true, fingerprint: fp, recorded: true, error: null };
  if (known === fp) return { ok: true, fingerprint: fp, recorded: false, error: null };
  return {
    ok: false,
    fingerprint: fp,
    recorded: false,
    error:
      'SSH 主机密钥与首次记录的不一致，已拒绝连接。\n' +
      `  记录的指纹: ${known}\n` +
      `  本次的指纹: ${fp}\n` +
      '  这可能是服务器被重装/换机（若确属正常，清除该服务器的 SSH 指纹后重试），\n' +
      '  也可能是中间人攻击——请在确认前不要继续。',
  };
}

function sshConnect(server, readyTimeout = 20000) {
  return new Promise((resolve, reject) => {
    const conn = new Client();
    // hostVerifier 只能返回布尔值，带不出原因；把原因记在这里，连接报错时替换掉
    // ssh2 那句没信息量的 "Host verification failed"。
    let hostKeyError = null;
    let recordedFingerprint = false;
    const opts = {
      host: server.host,
      port: server.ssh.port,
      username: server.ssh.user,
      readyTimeout,
      keepaliveInterval: 10000,
      // ---------- 主机密钥校验（TOFU：首次信任）----------
      // 不做校验的后果：任何能做中间人的人都能拿到 SSH 凭据并完全接管服务器。
      // 而「首次就必须人工核对指纹」对本项目的单人使用场景太重——用户手上
      // 通常没有服务器指纹，逼他核对只会让人直接跳过这个功能。
      //
      // 因此采 TOFU（首次使用即信任），与 agent.tlsFingerprint 同一思路：
      //   · 首次连接：记录指纹并放行；
      //   · 之后每次：比对，不一致即**拒绝**（返回 false 让 ssh2 中断连接）。
      // 能挡住的是**后续**的中间人，以及服务器被重装/换机导致的密钥变更——
      // 后者会明确报错，而不是静默连到一台陌生主机上。
      //
      // ⚠ 已知边界：首次连接本身仍可能被中间人利用（TOFU 的固有代价）。
      hostVerifier: (key) => {
        const r = verifyHostKey(server, key);
        if (!r.ok) {
          hostKeyError = r.error;
          return false;
        }
        if (r.recorded) {
          server.ssh.hostKeyFingerprint = r.fingerprint; // 记在配置记录上，由调用方持久化
          recordedFingerprint = true;
        }
        return true;
      },
    };
    if (server.ssh.auth === 'key') {
      const key = server.ssh.key || fs.readFileSync(server.ssh.keyPath, 'utf8');
      opts.privateKey = key;
    } else {
      opts.password = server.ssh.password;
      opts.tryKeyboard = false;
    }
    conn.on('ready', () => {
      // 暴露给调用方：本次是否新记录了指纹（据此决定要不要落盘）
      conn._bnRecordedHostKey = recordedFingerprint;
      resolve(conn);
    });
    conn.on('error', (e) => reject(new Error(hostKeyError || 'SSH 连接失败: ' + e.message)));
    conn.connect(opts);
  });
}

function run(conn, cmd, onOut) {
  return new Promise((resolve, reject) => {
    conn.exec(cmd, (err, stream) => {
      if (err) return reject(err);
      let out = '';
      stream.on('data', (d) => {
        out += d.toString();
        if (onOut) onOut(d.toString());
      });
      stream.stderr.on('data', (d) => {
        out += d.toString();
        if (onOut) onOut(d.toString());
      });
      stream.on('close', (code) => resolve({ code, out }));
    });
  });
}

async function runChecked(conn, cmd, log) {
  const { code, out } = await run(conn, cmd, (chunk) => log(chunk, true));
  if (code !== 0) throw new Error(`命令失败 (exit ${code}): ${cmd}\n${out.slice(-2000)}`);
  return out.trim();
}

function detectPM(out) {
  if (out.includes('apt')) return 'apt';
  if (out.includes('dnf')) return 'dnf';
  if (out.includes('yum')) return 'yum';
  if (out.includes('apk')) return 'apk';
  return null;
}

// Node tarball 回退：npmmirror（国内快）→ TUNA → 官方 dist，按 CPU 架构选包
function nodeTarballUrls(arch) {
  const name = `node-${NODE_TARBALL_VERSION}-linux-${arch}`;
  return [
    `https://npmmirror.com/mirrors/node/${NODE_TARBALL_VERSION}/${name}.tar.gz`,
    `https://mirrors.tuna.tsinghua.edu.cn/nodejs-release/${NODE_TARBALL_VERSION}/${name}.tar.gz`,
    `https://nodejs.org/dist/${NODE_TARBALL_VERSION}/${name}.tar.gz`,
  ];
}

async function ensureNode(conn, sudo, log) {
  const probe = 'node -v 2>/dev/null || /usr/local/bin/node -v 2>/dev/null || true';
  const versionNow = async () => {
    const r = await run(conn, probe);
    const m = /v(\d+)\./.exec(r.out.trim());
    return m ? { full: r.out.trim(), major: Number(m[1]) } : null;
  };
  let cur = await versionNow();
  if (cur && cur.major >= NODE_MIN_MAJOR) {
    log(`检测到 Node.js ${cur.full}\n`);
    return;
  }
  log(`未检测到 Node.js (>=${NODE_MIN_MAJOR})，开始安装…\n`);
  const osInfo = await run(
    conn,
    'cat /etc/os-release 2>/dev/null; command -v apt-get dnf yum apk curl wget 2>/dev/null; uname -m',
  );
  const pm = detectPM(osInfo.out);
  const arch = /aarch64|arm64/.test(osInfo.out) ? 'arm64' : 'x64';
  const hasCurl = /curl/.test(osInfo.out);
  const hasWget = /wget/.test(osInfo.out);

  // 发行版源：失败不中断（源可能被墙/残缺），后面还有回退链
  if (pm === 'apt') {
    await run(conn, `${sudo}apt-get update -y`, log);
    await run(conn, `${sudo}apt-get install -y nodejs npm`, log);
  } else if (pm === 'dnf' || pm === 'yum') {
    await run(conn, `${sudo}dnf install -y nodejs || ${sudo}yum install -y nodejs`, log);
  } else if (pm === 'apk') {
    await run(conn, `${sudo}apk add --no-cache nodejs npm`, log);
  }
  cur = await versionNow();
  if (cur && cur.major >= NODE_MIN_MAJOR) {
    log(`Node.js 安装完成: ${cur.full}\n`);
    return;
  }

  // NodeSource（apt 系，发行版 Node 过旧时）：连接/安装失败也继续走 tarball 回退
  if (pm === 'apt' && (!cur || cur.major < NODE_MIN_MAJOR)) {
    log('发行版 Node 版本过旧或不可用，尝试 NodeSource 20.x…\n');
    await run(conn, `${sudo}apt-get install -y ca-certificates curl gnupg`, log);
    await run(
      conn,
      `curl -fsSL --connect-timeout 10 --max-time 120 https://deb.nodesource.com/setup_20.x | ${sudo}bash -`,
      log,
    );
    await run(conn, `${sudo}apt-get install -y nodejs`, log);
    cur = await versionNow();
    if (cur && cur.major >= NODE_MIN_MAJOR) {
      log(`Node.js 安装完成: ${cur.full}\n`);
      return;
    }
  }

  // tarball 兜底：多镜像逐个试，解压到 /usr/local（systemd 默认 PATH 含 /usr/local/bin）
  if (!hasCurl && !hasWget) {
    if (pm === 'apt') await run(conn, `${sudo}apt-get install -y curl`, log);
    else if (pm === 'dnf' || pm === 'yum') await run(conn, `${sudo}dnf install -y curl || ${sudo}yum install -y curl`, log);
    else if (pm === 'apk') await run(conn, `${sudo}apk add --no-cache curl`, log);
  }
  log(`改用 Node 官方二进制包（${NODE_TARBALL_VERSION}, ${arch}），多镜像尝试…\n`);
  const urls = nodeTarballUrls(arch).map((u) => `'${u}'`).join(' ');
  // ⚠ 必须用 `mktemp -d` 造**私有且不可预测**的临时目录，不能用固定的
  //   /tmp/blocknexus-node.tar.gz：
  //   /tmp 全局可写，本地低权限用户可以**抢先**在固定路径上放一个符号链接或投毒文件。
  //   随后 root 的下载会顺着符号链接把内容写到任意路径（覆盖 /etc/sudoers 之类），
  //   解压更直接——root 执行攻击者提供的 tar 包 = 本地提权到 root。
  //   mktemp -d 建出的目录是 700 且名字随机，别人既猜不到也进不去。
  //
  //  下载与解压合并成**一条**脚本：分开执行的话 $tmpd 不会留在下一个会话里，
  //  又会退回到「用一个固定文件把路径传过去」的老问题。
  const install = [
    'tmpd=$(mktemp -d) || exit 1',
    "trap 'rm -rf \"$tmpd\"' EXIT",
    'ok=0',
    'for u in ' + urls + '; do',
    '  if command -v curl >/dev/null 2>&1; then',
    '    curl -fL --connect-timeout 8 --retry 2 -o "$tmpd/node.tar.gz" "$u" && ok=1 && break',
    '  elif command -v wget >/dev/null 2>&1; then',
    '    wget -q --timeout=30 -O "$tmpd/node.tar.gz" "$u" && ok=1 && break',
    '  fi',
    'done',
    '[ "$ok" = 1 ] && [ -s "$tmpd/node.tar.gz" ]',
    `${sudo}tar -xzf "$tmpd/node.tar.gz" -C /usr/local --strip-components=1`,
  ].join('\n');
  await runChecked(conn, install, log);
  cur = await versionNow();
  if (!cur || cur.major < NODE_MIN_MAJOR) {
    throw new Error('Node 安装后仍不可用，请手动安装 Node.js >= 16 后重试');
  }
  log(`Node.js 安装完成: ${cur.full}（/usr/local）\n`);
}

async function ensureSudo(conn, log) {
  const who = await run(conn, 'id -u');
  if (who.out.trim() === '0') return '';
  const { code } = await run(conn, 'sudo -n true 2>/dev/null');
  if (code !== 0) {
    throw new Error('当前 SSH 用户不是 root 且没有免密 sudo，请改用 root 账户或配置免密 sudo');
  }
  log('非 root 用户，使用 sudo 执行\n');
  return 'sudo ';
}

function sftpWrite(sftp, remote, content) {
  return new Promise((resolve, reject) => {
    const ws = sftp.createWriteStream(remote);
    ws.on('error', reject);
    ws.on('close', () => resolve());
    ws.end(content);
  });
}

function sftpPut(sftp, local, remote) {
  return new Promise((resolve, reject) => {
    sftp.fastPut(local, remote, (err) => (err ? reject(err) : resolve()));
  });
}

// SFTP 直传：把可读流写到远端绝对路径（自动逐级建目录）。
// 供文件管理器大文件上传使用——跳过加密通道的 512KB 分块与 200MB 上限。
async function sftpUploadStream(server, remotePath, readStream) {
  const conn = await sshConnect(server);
  try {
    const sftp = await new Promise((resolve, reject) =>
      conn.sftp((e, s) => (e ? reject(e) : resolve(s))),
    );
    // 逐级创建目录（相当于 mkdir -p；已存在时 mkdir 报错，忽略即可）
    const segs = String(remotePath).split('/').filter(Boolean);
    let cur = '';
    for (const seg of segs.slice(0, -1)) {
      cur += '/' + seg;
      await new Promise((resolve) => sftp.mkdir(cur, () => resolve()));
    }
    return await new Promise((resolve, reject) => {
      const ws = sftp.createWriteStream(remotePath);
      let settled = false;
      let received = 0;
      const fail = (err) => {
        if (settled) return;
        settled = true;
        try {
          ws.destroy();
        } catch {}
        reject(err);
      };
      ws.on('error', fail);
      ws.on('close', () => {
        if (!settled) resolve(ws.bytesWritten || received);
      });
      readStream.on('data', (c) => (received += c.length));
      readStream.on('error', fail);
      readStream.pipe(ws);
    });
  } finally {
    conn.end();
  }
}

const UNIT = `[Unit]
Description=BlockNexus Agent
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/bin/env node {DIR}/agent.js
WorkingDirectory={DIR}
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
`;

// Agent 脚本热更新：仅替换 agent.js 并重启 systemd 服务——不动 token/TLS/单元文件/Java。
// 面板检测到远端 Agent 版本落后（hi 上报的 agentVersion ≠ 随附版本）时自动调用。
async function updateAgentScript(server, log) {
  const agentFile = path.join(__dirname, '..', 'agent', 'agent.js');
  if (!fs.existsSync(agentFile)) throw new Error('找不到 agent/agent.js');
  const dir = server.agent.installDir || '/opt/blocknexus-agent';

  log(`连接 ${server.ssh.user}@${server.host}:${server.ssh.port} …\n`);
  const conn = await sshConnect(server);
  try {
    const sudo = await ensureSudo(conn, log);
    log('上传新 agent.js …\n');
    const sftp = await new Promise((resolve, reject) => conn.sftp((e, s) => (e ? reject(e) : resolve(s))));
    // 先落 .new 再原子改名：避免传一半被 systemd 拉起的进程读到半截脚本
    await sftpPut(sftp, agentFile, `${dir}/agent.js.new`);
    await runChecked(
      conn,
      `${sudo}sh -c 'mv ${dir}/agent.js.new ${dir}/agent.js && systemctl restart blocknexus-agent'`,
      log,
    );
    log('已重启 blocknexus-agent，等待 Agent 以新版本回连 …\n');
  } finally {
    try { conn.end(); } catch {}
  }
}

/** 本地监听地址列是否包含指定端口（兼容 ss / netstat 的 IPv4 / IPv6 写法）。 */
function isListeningOnPort(output, port) {
  const suffix = ':' + Number(port);
  return String(output || '')
    .split(/\r?\n/)
    .some((line) => {
      const cols = line.trim().split(/\s+/);
      if (cols.length < 4) return false;
      return cols[3].endsWith(suffix);
    });
}

/** 等 Agent 真正开始监听端口——systemd 的 start 返回成功不等于 node 进程没有立刻退出。 */
async function waitForPortListening(conn, port, timeoutMs = 12000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const r = await run(conn, 'ss -ltn 2>/dev/null || netstat -ltn 2>/dev/null || true');
    if (isListeningOnPort(r.out, port)) return true;
    if (Date.now() >= deadline) return false;
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
}

/**
 * 放行 Agent 监听端口对应的本机防火墙。
 *
 * 为什么安装器要管这件事：默认 outbound 模式下 Agent 只监听端口、不会主动回连。
 * 主机装了 ufw / firewalld，或 1Panel 的 iptables 防火墙时，新端口默认被拦，
 * 安装日志刚说「安装完成」，面板却连不上——用户只能自己再去开一次防火墙。
 * 这里只针对安装的这一个 TCP 端口追加 ACCEPT 规则，不动其它规则：
 *   · ufw：`ufw allow <port>/tcp`
 *   · firewalld：`firewall-cmd --permanent --add-port=<port>/tcp` + `--reload`
 *   · 1Panel（iptables 后端）：往 `1PANEL_BASIC` 链追加 ACCEPT，并按 1Panel 自己的格式
 *     重写 `/opt/1panel/firewall/1panel_basic.rules`（它启动/重载时从这个文件恢复规则，
 *     只改内存里的 iptables 链的话，1Panel 重启后规则会丢）。
 *
 * runCmd 可注入，便于单元测试不连真实服务器就能断言探测与放行的命令序列。
 * @returns {Promise<string[]>} 本次识别到的防火墙后端（ufw / firewalld / 1panel）
 */
async function allowAgentPortFirewall(conn, sudo, port, log, runCmd = run) {
  const p = Number(port);
  if (!Number.isInteger(p) || p < 1 || p > 65535) throw new Error(`端口不合法：${port}`);
  const sh = async (cmd) => {
    const r = await runCmd(conn, cmd);
    return { code: r.code, out: String(r.out || '').trim() };
  };
  const tail = (s) => String(s || '').trim().split(/\r?\n/).slice(-3).join('\n');
  const handled = [];

  // ufw
  const ufw = await sh(
    `if command -v ufw >/dev/null 2>&1; then ${sudo}ufw status 2>/dev/null | head -n 1; fi`,
  );
  if (/^Status:\s*active\b/im.test(ufw.out)) {
    const r = await sh(`${sudo}ufw allow ${p}/tcp`);
    if (r.code === 0) {
      handled.push('ufw');
      log(`检测到 ufw 防火墙，已放行 TCP ${p}\n`);
    } else {
      log(`⚠ ufw 放行 TCP ${p} 失败（exit ${r.code}）：${tail(r.out)}\n`);
    }
  }

  // firewalld
  const fwd = await sh(
    `if command -v firewall-cmd >/dev/null 2>&1; then ${sudo}firewall-cmd --state 2>/dev/null || true; fi`,
  );
  if (/^running$/m.test(fwd.out)) {
    const add = await sh(`${sudo}firewall-cmd --permanent --add-port=${p}/tcp`);
    const reload = add.code === 0 ? await sh(`${sudo}firewall-cmd --reload`) : add;
    if (add.code === 0 && reload.code === 0) {
      handled.push('firewalld');
      log(`检测到 firewalld 防火墙，已放行 TCP ${p}\n`);
    } else {
      log(`⚠ firewalld 放行 TCP ${p} 失败（exit ${add.code !== 0 ? add.code : reload.code}）：${tail(add.code !== 0 ? add.out : reload.out)}\n`);
    }
  }

  // 1Panel 的 iptables 防火墙后端（链被 INPUT 引用才认为启用，避免只有一个遗留链时误判）
  const onePanel = await sh(
    `${sudo}iptables -S INPUT 2>/dev/null | grep -q -- '-j 1PANEL_BASIC' && ` +
      `${sudo}iptables -S 1PANEL_BASIC >/dev/null 2>&1 && echo 1panel`,
  );
  if (onePanel.out.split(/\r?\n/).includes('1panel')) {
    const exists = await sh(`${sudo}iptables -C 1PANEL_BASIC -p tcp --dport ${p} -j ACCEPT 2>/dev/null`);
    if (exists.code === 0) {
      handled.push('1panel');
      log(`检测到 1Panel 防火墙：TCP ${p} 已放行\n`);
    } else {
      const add = await sh(`${sudo}iptables -A 1PANEL_BASIC -p tcp --dport ${p} -j ACCEPT`);
      if (add.code !== 0) {
        log(`⚠ 1Panel 防火墙放行 TCP ${p} 失败（exit ${add.code}）：${tail(add.out)}\n`);
      } else {
        handled.push('1panel');
        const persist = await sh(
          `${sudo}sh -c 'd=/opt/1panel/firewall; ` +
            `if [ ! -d "$d" ]; then echo no-dir; exit 0; fi; ` +
            `iptables -S 1PANEL_BASIC | grep "^-A 1PANEL_BASIC " > "$d/1panel_basic.rules.tmp" && ` +
            `mv "$d/1panel_basic.rules.tmp" "$d/1panel_basic.rules" && echo persisted'`,
        );
        if (persist.out.includes('persisted')) {
          log(`检测到 1Panel 防火墙，已放行 TCP ${p} 并更新持久化规则\n`);
        } else if (persist.out.includes('no-dir')) {
          log(`检测到 1Panel 防火墙，已放行 TCP ${p}（未找到默认持久化目录，1Panel 重载后可能失效）\n`);
        } else {
          log(`检测到 1Panel 防火墙，已放行 TCP ${p}，但持久化规则写入失败（1Panel 重启后可能失效）：${tail(persist.out)}\n`);
        }
      }
    }
  }

  if (!handled.length) {
    log(`未检测到可自动配置的本机防火墙（ufw / firewalld / 1Panel）；如面板仍连不上，请检查云安全组或其它防火墙是否放行 TCP ${p}\n`);
  } else {
    log('如面板仍未上线，请确认云服务器安全组是否另行拦截了该端口\n');
  }
  return handled;
}

// 安装/重装 agent。log(text) 用于向前端推送进度。
async function installAgent(server, log) {
  // 纵深防御：audit R4 报告里 server.host 会被拼进远端 `sh -c` 命令。
  // 主防线在 panel/api.js（添加/修改服务器时的输入校验），这里再断言一遍。
  assertSafeHost(server.host);
  const agentFile = path.join(__dirname, '..', 'agent', 'agent.js');
  if (!fs.existsSync(agentFile)) throw new Error('找不到 agent/agent.js');
  const dir = server.agent.installDir || '/opt/blocknexus-agent';

  log(`连接 ${server.ssh.user}@${server.host}:${server.ssh.port} …\n`);
  const conn = await sshConnect(server);
  try {
    // 先判平台再看权限：Windows 的 OpenSSH 上没有 sudo，先跑 ensureSudo 会报一句
    // 让人摸不着头脑的「需要 root 或免密 sudo」，而真正的原因是平台不支持。
    // 用容错的探针：Windows 没有 uname，`ver` 能给出 "Microsoft Windows [Version …]"
    const probe = await run(conn, 'uname -s -m 2>&1 || ver 2>&1');
    const uname = String(probe.out || '').trim().split(/\r?\n/)[0] || '';
    log(`系统: ${uname || '未知'}\n`);
    if (!uname.startsWith('Linux')) {
      throw new Error(
        `该主机不是 Linux（${uname || '未知系统'}）：SSH 自动安装只支持 Linux。` +
          'Windows / macOS 请在目标机器上手动运行 agent.js（服务器详情页「手动安装」里有带 token 的命令）。',
      );
    }
    const sudo = await ensureSudo(conn, log);

    await ensureNode(conn, sudo, log);
    await runChecked(conn, `${sudo}mkdir -p ${dir}`, log);

    log('上传 agent.js …\n');
    const sftp = await new Promise((resolve, reject) => conn.sftp((e, s) => (e ? reject(e) : resolve(s))));
    await sftpPut(sftp, agentFile, `${dir}/agent.js`);

    // 需要 TLS 时先生成自签证书（用服务器上的 openssl），并把指纹回传给面板做固定校验
    let tlsFingerprint = null;
    if (server.agent.tls && server.agent.mode !== 'inbound') {
      const cn = server.host;
      log('生成自签 TLS 证书 …\n');
      await runChecked(
        conn,
        `${sudo}sh -c 'command -v openssl >/dev/null 2>&1 && ` +
          `[ -f ${dir}/cert.pem ] || ` +
          `openssl req -x509 -newkey rsa:2048 -nodes -days 3650 ` +
          `-keyout ${dir}/key.pem -out ${dir}/cert.pem -subj "/CN=${cn}" ` +
          `-addext "subjectAltName=IP:${cn},DNS:${cn}" 2>&1 | tail -2'`,
        log,
      ).catch((e) => {
        throw new Error('TLS 证书生成失败（需要 openssl 1.1.1+）：' + e.message);
      });
      const fp = await runChecked(
        conn,
        `openssl x509 -in ${dir}/cert.pem -noout -fingerprint -sha256 | cut -d= -f2`,
        log,
      );
      tlsFingerprint = fp.trim().toUpperCase();
      await runChecked(conn, `${sudo}chmod 600 ${dir}/key.pem ${dir}/cert.pem`, log);
      log(`证书指纹(SHA-256): ${tlsFingerprint}\n`);
    }

    // outbound（默认）：Agent 监听端口等面板连入；inbound：Agent 主动回连面板地址
    const agentCfg = JSON.stringify(
      server.agent.mode === 'inbound'
        ? { panel: server.agent.panelUrl, token: server.token, id: server.id }
        : {
            listen: resolveAgentPort(server),
            token: server.token,
            id: server.id,
            ...(tlsFingerprint ? { tls: { cert: `${dir}/cert.pem`, key: `${dir}/key.pem` } } : {}),
          },
    );
    await sftpWrite(sftp, `${dir}/agent.json`, agentCfg);
    await runChecked(conn, `${sudo}chmod 600 ${dir}/agent.json`, log);

    const hasSystemd = (await run(conn, '[ -d /run/systemd/system ] && echo yes || echo no')).out.trim() === 'yes';
    if (hasSystemd) {
      log('注册 systemd 服务 blocknexus-agent …\n');
      await sftpWrite(sftp, '/etc/systemd/system/blocknexus-agent.service', UNIT.replaceAll('{DIR}', dir));
      await runChecked(conn, `${sudo}systemctl daemon-reload`, log);
      await runChecked(conn, `${sudo}systemctl enable --now blocknexus-agent`, log);
      await runChecked(conn, `${sudo}systemctl restart blocknexus-agent`, log);
    } else {
      log('无 systemd，使用 nohup 拉起 …\n');
      await runChecked(
        conn,
        `${sudo}pkill -f "node ${dir}/agent.js" 2>/dev/null; sleep 1; ${sudo}sh -c 'nohup node ${dir}/agent.js >${dir}/agent.log 2>&1 & echo $! > ${dir}/agent.pid'`,
        log
      );
    }
    if (server.agent.mode === 'inbound') {
      log('安装完成，等待 Agent 回连面板…\n');
    } else {
      const port = resolveAgentPort(server);
      // 不轻信 systemctl 的退出码：进程可能刚起来就崩了。先确认端口真的在监听，
      // 否则把服务日志尾部带进错误里，别让用户拿着「安装完成」去猜。
      const listening = await waitForPortListening(conn, port);
      if (!listening) {
        const diag = hasSystemd
          ? `${sudo}journalctl -u blocknexus-agent -n 30 --no-pager 2>/dev/null || true`
          : `${sudo}tail -n 30 ${dir}/agent.log 2>/dev/null || true`;
        const detail = String((await run(conn, diag)).out || '').trim();
        throw new Error(
          `Agent 服务已启动，但 ${port} 端口没有在监听` +
            (detail ? `，服务日志：\n${detail.slice(-2000)}` : '（没有可用的服务日志）'),
        );
      }
      log(`✓ Agent 已监听 ${port} 端口${server.agent.tls ? '（TLS）' : ''}\n`);
      await allowAgentPortFirewall(conn, sudo, port, log);
      log('安装完成。\n');
    }
    return { tlsFingerprint };
  } finally {
    conn.end();
  }
}

// 卸载 Agent：停服务 → 删单元 → 递归删除安装目录（含 instances / .backups）→ **后置核验**
//
// 「后置核验」是这一版的重点：以前只检查了目录是否删掉，服务停没停、进程还在不在全凭
// `systemctl ... || true` 的运气——失败也会显示「✓ Agent 已卸载」，用户下次安装才发现
// 端口被旧进程占着。现在逐项核对，任何一项没通过就抛错（面板据此判 ok=false）。
async function uninstallAgent(server, log) {
  const dir = server.agent.installDir || '/opt/blocknexus-agent';
  log(`连接 ${server.ssh.user}@${server.host}:${server.ssh.port} …\n`);
  const conn = await sshConnect(server);
  try {
    const sudo = await ensureSudo(conn, log);
    const hasSystemd =
      (await run(conn, '[ -d /run/systemd/system ] && echo yes || echo no')).out.trim() === 'yes';
    const unitExists =
      (await run(conn, '[ -f /etc/systemd/system/blocknexus-agent.service ] && echo yes || echo no')).out.trim() ===
      'yes';
    const dirExists = (await run(conn, `[ -e ${dir} ] && echo yes || echo no`)).out.trim() === 'yes';
    // 用固定串匹配进程，避免把路径里的 . 当成正则通配
    const procCount = async () =>
      Number(
        (
          await run(
            conn,
            `ps -eo args 2>/dev/null | grep -F "node ${dir}/agent.js" | grep -v grep | wc -l`,
          )
        ).out.trim() || 0,
      );

    if (!unitExists && !dirExists && (await procCount()) === 0) {
      log('✓ 未检测到 Agent 安装（服务、目录、进程都不存在），无需卸载\n');
      return { alreadyGone: true };
    }

    if (hasSystemd) {
      log('停止并禁用 systemd 服务 blocknexus-agent …\n');
      await run(conn, `${sudo}systemctl disable --now blocknexus-agent 2>&1 || true`, (c) => log(c, true));
      await run(conn, `${sudo}rm -f /etc/systemd/system/blocknexus-agent.service`);
      await run(conn, `${sudo}systemctl daemon-reload`);
    }
    // 无 systemd、或 systemd 停不掉（旧版 nohup 残留）：都再按进程名兜一刀
    log('结束残留的 agent.js 进程（如有）…\n');
    await run(conn, `${sudo}pkill -f "node ${dir}/agent.js" 2>&1 || true`, (c) => log(c, true));
    // 给进程一点退出时间，随后再核验
    await run(conn, 'sleep 1');

    log(`递归删除安装目录 ${dir}（含实例与备份）…\n`);
    await runChecked(conn, `${sudo}rm -rf ${dir}`, log);

    // ---------- 后置核验：服务 / 进程 / 目录，逐项确认 ----------
    const problems = [];
    if (hasSystemd) {
      const active = (await run(conn, 'systemctl is-active blocknexus-agent 2>/dev/null || true')).out.trim();
      if (active === 'active' || active === 'activating' || active === 'deactivating') {
        problems.push(`服务仍是 ${active}`);
      } else {
        log(`✓ 服务已停止（systemd: ${active || 'unknown'}）\n`);
      }
    }
    const leftProcs = await procCount();
    if (leftProcs > 0) problems.push(`仍有 ${leftProcs} 个 agent.js 进程在运行`);
    else log('✓ 进程已结束\n');

    const left = (await run(conn, `[ -e ${dir} ] && echo exists || echo gone`)).out.trim();
    if (left !== 'gone') problems.push(`安装目录仍存在：${dir}`);
    else log('✓ 安装目录已删除\n');

    if (problems.length) {
      throw new Error(
        `卸载未完成：${problems.join('；')}。请在服务器上手动检查（可先执行 ` +
          `systemctl status blocknexus-agent 与 ps aux | grep agent.js）。`,
      );
    }
    log('✓ Agent 已卸载（服务/进程/目录均已清理）\n');
    return { alreadyGone: false };
  } finally {
    conn.end();
  }
}

module.exports = {
  installAgent,
  updateAgentScript,
  uninstallAgent,
  sftpUploadStream,
  hostKeyFingerprint,
  verifyHostKey,
  // 安装后置检查/防火墙放行的内部实现，导出供单元测试直接断言（不改变对外 SSH API）
  isListeningOnPort,
  waitForPortListening,
  allowAgentPortFirewall,
  resolveAgentPort,
};
