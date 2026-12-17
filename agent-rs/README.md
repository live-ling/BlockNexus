# BlockNexus Agent（Rust，M1 预览）

现有的 Node Agent（`../agent/agent.js`）继续作为默认 Agent；本目录是 **Rust 原生单文件 Agent** 的第一个垂直切片（M0 + M1），用于逐步替换「服务器上必须装 Node」的部署方式。当前**还没有接入面板的安装/自动更新流程**，不要直接拿它替换现有 Agent。

## 当前 M1 范围

- 复用 `agent.json` / CLI / `BLOCKNEXUS_*` 环境变量，参数与 Node 版一致：
  `--listen <port>`（`LISTEN`）、`--panel <ws(s)://...>`、`--token`、`--id`、`--dir`、`--instances`、`--tls-cert` / `--tls-key`、`--insecure`、`--config`。
  - 不区分 `listen`/`panel` 时按 Node 规则：有 listen 就进监听模式。
  - `token` 与 Node 版一样按 base64url 解码（面板的 `randomToken()` 就是 base64url）。
- WebSocket RFC6455 + 自研 WebSocket 状态机对应的兼容实现（`tokio-tungstenite`）：
  - 监听模式 `ws/wss://<host>:<port>/agent/ws`，只接受 `/agent/ws` 路径；
  - 回连模式 `--panel ws://...` / `wss://...`，断了按 1s→30s 退避重连；
  - TLS 监听用 `--tls-cert` + `--tls-key`；自签面板可用 `--insecure`（与 Node 的 `--insecure` / `BLOCKNEXUS_INSECURE` 语义一致：只认 `1/true/yes/on`）。
- **协议逐字节兼容**（由 Node 生成的 golden vector 断言）：
  - `hello → challenge → proof → ready` 握手、时钟偏差校验、token 双向证明；
  - HKDF-SHA256 标签 `blocknexus/a2p`、`blocknexus/p2a`、`blocknexus/proof`；
  - AES-256-GCM 帧 `[1][prefix:4][counter:8 BE][ciphertext+tag]`，严格单调计数器防重放；
  - 加密后的 JSON 请求/响应：`{t:'req',id,action,params}` → `{t:'res',id,ok,result|error}`；事件 `{t:'evt',event,data}`。
- 连上后立即发 `hi` 事件（`{info, instances}`），面板可据此展示在线信息和实例列表。
- 已实现的 RPC：`ping`、`sys.info`、`sys.stats`、`instance.list`；其它 action 返回 `未知操作: <action>`。
- Linux 真实读取：`/etc/os-release`、`/proc/cpuinfo`、`/proc/meminfo`、`/proc/stat`、`statvfs`、`/proc/self/statm`；Windows 分支仅保证编译/协议测试可用（Windows 本机 Agent 仍用 Node 版）。
- 独立 TLS 客户端/监听都用 `rustls`（ring provider），不依赖 OpenSSL。

> 版本号暂时与 Node Agent 一致（`BlockNexus/0.5.6`），避免现有面板在 `hi` 后把 Agent 当成旧版并尝试上传 JS 热更。等面板接 Rust 制品/版本契约后再切换版本策略。

## 构建与测试

要求 Rust ≥ 1.80（本机验证用 1.97）。Linux 生产目标是静态 musl：

```bash
cd agent-rs
cargo test
cargo build --release

# Linux x64 / arm64 静态目标（需要对应 musl 工具链 / cargo 配置）
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

Windows 上若 MSVC 报 `cl.exe ... D8050 ... 无法将命令行放入调试记录中`（当前机器长路径/MSVC 环境问题），可用短一些的 target 目录绕开：

```powershell
$env:CARGO_TARGET_DIR = 'C:\bn-agent-rs-target'
cargo test
cargo build
```

### Rust 内测试

`cargo test` 共 14 个用例：
- `crypto.rs`：Node 端生成的 HKDF / proof / AES-GCM frame golden vector（含重放与篡改拒绝）；
- `protocol.rs`：nonce 解码与协议版本；
- `config.rs`：CLI/环境变量、listen/panel 选择、端口校验、panel URL 拼接；
- `system.rs`：`sys.info` 字段契约、`instance.list` 的默认值/状态/maxPlayers/tracking 计算；
- `tests/handshake.rs`：真实本机 WS 握手 + 加密请求往返；错误 token 必须被拒绝。

### 与现有 Node 面板的协议冒烟（必须跑）

两个脚本会启动真实 Rust 二进制，并与 `panel/agentlink.js` 的真实 `AgentHub` 走加密握手（只用临时目录，不动用户数据）：

```bash
# 先构建二进制（默认找 agent-rs/target/debug|release 下的名字；也可用环境变量指定）
cargo build
node agent-rs/tools/panel-smoke.js            # 监听模式 + 面板主动连入
node agent-rs/tools/panel-connect-smoke.js     # 回连模式 + 面板 handleUpgrade 入站

# 可选：TLS 监听 / WSS 回连（自签证书）
BLOCKNEXUS_SMOKE_TLS_CERT=/tmp/cert.pem BLOCKNEXUS_SMOKE_TLS_KEY=/tmp/key.pem \
  node agent-rs/tools/panel-smoke.js
BLOCKNEXUS_SMOKE_TLS_CERT=/tmp/cert.pem BLOCKNEXUS_SMOKE_TLS_KEY=/tmp/key.pem \
  node agent-rs/tools/panel-connect-smoke.js
```

Windows 上设置了 `CARGO_TARGET_DIR` 时，需要显式给二进制路径：
`BLOCKNEXUS_AGENT_BIN=C:\bn-agent-rs-target\debug\blocknexus-agent.exe node agent-rs/tools/panel-smoke.js`。
两个脚本期望分别输出 `11/11` 和 `6/6`（TLS 也相同）。

## 目录

```
src/
  main.rs        参数入口、--version/--help、日志
  lib.rs         导出给集成测试与后续模块复用
  config.rs      CLI / env / agent.json 解析（与 Node loadConfig 对齐）
  crypto.rs      HKDF / HMAC proof / AES-256-GCM 帧 + Node golden vectors
  protocol.rs    双向握手状态机
  transport.rs   TCP / TLS / WS 升级（ws/wss、服务端/客户端）
  agent.rs       连接生命周期、重连、加密消息循环、M1 RPC 派发
  system.rs      sys.info / sys.stats / java 探测 / instance.list 只读计算
tests/handshake.rs
tools/panel-smoke.js
tools/panel-connect-smoke.js
```

## 后续里程碑（M2+）

- M2：`instance.start/stop/restart/command/console/delete`、Java 检测/安装、核心下载与安装。
- M3：文件分块传输、压缩/解压安全边界、备份/恢复/定时任务。
- M4：玩家/聊天/属性/Mod/图标/地图/Spark/域名检测/面板代下等。
- M5：面板安装器识别远端架构并上传静态二进制、SHA-256 校验、systemd 指向单文件、原子替换与回滚；同时把 Agent 版本/自动更新从 `agent.js` 契约切到 Rust 制品契约。
- 注意：M2 子进程统一遵守 `windowsHide` 约定（本机 Windows Agent 若后续切 Rust，需显式 `CREATE_NO_WINDOW`）。
- 在 M5 之前，本 crate 不参与 `npm run test:agent` 与现有发布包；它默认不改变线上 Agent。
