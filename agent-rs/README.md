# BlockNexus Agent（Rust，M1 + M2 预览）

现有的 Node Agent（`../agent/agent.js`）继续作为默认 Agent；本目录是 **Rust 原生单文件 Agent** 的前两个垂直切片（M0 骨架 + M1 协议 + M2 实例生命周期/核心/Java）。当前**还没有接入面板的安装/自动更新流程**，不要直接拿它替换现有 Agent。

## 已实现范围

### M1 — 协议与基础 RPC

- 复用 `agent.json` / CLI / `BLOCKNEXUS_*` 环境变量，参数与 Node 版一致：
  `--listen <port>`（`LISTEN`）、`--panel <ws(s)://...>`、`--token`、`--id`、`--dir`、`--instances`、`--tls-cert` / `--tls-key`、`--insecure`、`--config`。
  - 不区分 `listen`/`panel` 时按 Node 规则：有 listen 就进监听模式。
  - `token` 与 Node 版一样按 base64url 解码（面板的 `randomToken()` 就是 base64url）。
- WebSocket（tokio-tungstenite）：
  - 监听模式 `ws/wss://<host>:<port>/agent/ws`，只接受 `/agent/ws` 路径；
  - 回连模式 `--panel ws://...` / `wss://...`，断了按 1s→30s 退避重连；
  - TLS 监听用 `--tls-cert` + `--tls-key`；自签面板可用 `--insecure`（只认 `1/true/yes/on`）。
- **协议逐字节兼容**（Node 生成的 golden vector 断言）：
  - `hello → challenge → proof → ready` 握手、时钟偏差校验、token 双向证明；
  - HKDF-SHA256 标签 `blocknexus/a2p`、`blocknexus/p2a`、`blocknexus/proof`；
  - AES-256-GCM 帧 `[1][prefix:4][counter:8 BE][ciphertext+tag]`，严格单调计数器防重放；
  - 加密 JSON：`{t:'req',id,action,params}` → `{t:'res',id,ok,result|error}`；事件 `{t:'evt',event,data}`。
- 连上后立即发 `hi`（`{info, instances}`）；支持 `ping`、`sys.info`、`sys.stats`、`instance.list`。
- Linux 真实读取 `/proc`、`/etc/os-release`、`statvfs`；Windows 分支只保证编译/协议测试可用（Windows 本机 Agent 仍用 Node 版）。

### M2 — 实例生命周期、核心与 Java

**实例进程生命周期**

- `instance.start` / `instance.stop`（`force` 可用）/ `instance.restart` / `instance.command` / `instance.console` / `instance.delete` / `instance.logLine`。
- `instance.list` 现在由常驻 `InstanceManager` 计算：运行中 `starting/running`、`pid`、`startedAt` 为实时值；`maxPlayers`、`sparkInstalled`、`tracking` 等仍与 Node 版兼容。
- 启动参数与 Node 版一致：`-Xms{min(memory,1024)}M -Xmx{memory}M -XX:+UseG1GC`，jar 为 `-jar <file> nogui`，args-file 为 `@user_jvm_args.txt @<argsFile> nogui`；Windows 下加 `-Djava.io.tmpdir=<实例>/.tmp`。
- 实时读取 Java stdout/stderr 进 500 行控制台环形缓冲，并通过加密通道推送 `console`（`{instance,lines:[string]}`）与 `instance.updated` 事件；检测 `Done (` 标记进入 `running`，300 秒超时兜底。`instance.console` 返回 `{lines:[{ts,text}],status}`（也兼容面板的两种日志形态）。
- `instance.stop` 先走 MC `stop` 指令；删除/超时会强制终止。收到 SIGINT / SIGTERM 时停止所有运行中的实例（最多等 20 秒再强杀），避免 Agent 退出后遗留 Java 进程。

**核心目录 / 下载 / 建实例**

- 已实现 `mc.versions` 与 `core.catalogs`。支持目录并可直接安装的来源：`vanilla`、`paper`、`folia`、`purpur`、`url`、`upload`。
  - 原版从 Mojang manifest（官方失败时回退 BMCLAPI 镜像）解析版本 JSON 与服务端 URL；
  - Paper/Folia 走 `fill.papermc.io/v3/projects/*` 构建列表（取最新或指定 `build`）；
  - Purpur 走 `api.purpurmc.org/v2/purpur`；
  - `url` 为自定义直链；`upload` 只建元数据等待上传 `server.jar`。
- `instance.create` 校验实例名（`^[a-zA-Z0-9][a-zA-Z0-9_-]{0,31}$`）、端口 `1024-65535`、内存 `512-32768`、EULA，写 `blocknexus.json` / `eula.txt` / `server.properties`，随后**后台**解析并下载核心（立即返回 `{ok:true,download:"started"}`，进度/结果走 `install.progress`、`instance.updated`）。下载完成落位 `server.jar` 并写 `launch`、`installState:"ready"`。
- `instance.retry-install` / `instance.reinstall`（重装会清理 `server.jar`、`libraries`、`versions`、常见安装器日志/jar 后重新下载）。
- 使用内置的最小异步 HTTP/1.1 客户端（复用 rustls + WebPKI roots），不引入 reqwest/OpenSSL；仅完成 HTTP 静态核心下载的直链流程。
- `instance.delete` 默认拒绝 `backupFirst:true`（备份在 M3 才有），其余删除流程与 Node 类似（先停进程、移出 map、删目录、发 `instance.updated` deleted）。

**Java（Linux）**

- `java.list` / `java.install`（后台下载 Adoptium Temurin JRE）/ `java.use` / `java.uninstall`；`sys.info.java` 与 `instance.start` 共用同一探测逻辑。
- 沿用 Node 版托管布局：`/opt/blocknexus-java/jdk-*`，`/usr/local/bin/java` 软链；系统 `/usr/bin/java` 仍可切回（`target:"system"`）。
- `java.install` 立即返回 `{ok:true,started:true}`（并发时 `{busy:true}`）；完成后发 `java.updated`（`{done:true,ok,requested,java}`），过程中发 `install.progress`（`{phase:"java",msg,pct}`）。
- **仅 Linux 支持 Java 安装/切换/卸载**；Windows 的 `java.install/use/uninstall` 会明确报错（Windows 本机 Rust Agent 尚未启用）。

> 版本号暂时与 Node Agent 一致（`BlockNexus/0.5.6`），避免现有面板在 `hi` 后把 Agent 当成旧版并尝试上传 JS 热更。等面板接 Rust 制品/版本契约后再切换。

## 尚未迁入（M2 余量 / 后续）

- Fabric / Forge / NeoForge 的目录与安装器流程：`core.catalogs` 中 `fabric`/`forge`/`neoforge` 目前返回 `ok:false`，`instance.create` 会进入 `failed` 并带明确错误。
- Paper/Purpur/Folia 的 paperclip 首启原版预置（`cache/mojang_<版本>.jar`）尚未做；首次启动由 paperclip 自行下载。
- Paper/Purpur/Folia 的 MSL 镜像回退、下载文件 sha256/sha1 校验、Java 的 TUNA 镜像回退还没迁入。
- 实例编辑、properties、备份、文件管理、玩家/聊天/Mod/地图/Spark、watchdog 自动重启、计划任务、删除前备份等仍是 Node Agent 的能力；Rust 侧调用会返回未知操作/未实现错误（不会静默成功）。
- 面板安装器/自动更新尚不识别 Rust 制品，M5 再切换。

## 构建与测试

要求 Rust ≥ 1.80（本机验证用过 1.97 / 1.100）。Linux 生产目标是静态 musl：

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

`cargo test` 默认 **15 个用例**（13 单元 + 2 集成），外加 1 个默认忽略的外网解析测试：
- `crypto.rs`：Node 端生成的 HKDF / proof / AES-GCM frame golden vector（含重放与篡改拒绝）；
- `protocol.rs`：nonce 解码与协议版本；
- `config.rs`：CLI/环境变量、listen/panel 选择、端口校验、panel URL 拼接；
- `system.rs`：`sys.info` 字段契约；
- `instance.rs`：管理器的实例列表默认值/状态计算、实例名校验与版本排序；`online_core_resolvers` 外网测试可用 `cargo test online_core_resolvers -- --ignored --nocapture` 单独跑（验证 Paper API 构建与 Mojang 版本解析）；
- `tests/handshake.rs`：真实本机 WS 握手 + 加密请求往返；错误 token 必须被拒绝。

### 与现有 Node 面板的协议冒烟（必须跑）

脚本启动真实 Rust 二进制并与 `panel/agentlink.js` 真实 `AgentHub` 走加密握手（只用临时目录，不动用户数据）：

```bash
cargo build
node agent-rs/tools/panel-smoke.js            # M1 监听模式，11/11
node agent-rs/tools/panel-connect-smoke.js     # M1 回连模式，6/6

# M2：假 Java 服务端 jar + 本地 HTTP 下载 → start/console/command/restart/stop/delete（16/16）
# 需要 javac/jar；没有 JDK 时可用 BLOCKNEXUS_SMOKE_FAKE_JAR 指向已编好的假 core jar
node agent-rs/tools/m2-smoke.js

# 可选：真实外网核心目录（依赖网络），总 18/18
BLOCKNEXUS_SMOKE_NET=1 node agent-rs/tools/m2-smoke.js

# 可选：真实下载 Paper 1.21.8 build 60（约 52MB，仅下载到 ready，不启动；慢网需较久）
BLOCKNEXUS_SMOKE_NET=1 BLOCKNEXUS_SMOKE_REAL_CORE=paper node agent-rs/tools/m2-smoke.js
# 慢网可设 BLOCKNEXUS_SMOKE_REAL_TIMEOUT=900000（毫秒）
```

Windows 上设置了 `CARGO_TARGET_DIR` 时，需要显式给二进制路径：
`BLOCKNEXUS_AGENT_BIN=C:\bn-agent-rs-target\debug\blocknexus-agent.exe node agent-rs/tools/panel-smoke.js`。
已在本机 Windows（JDK 17）与 Ubuntu 24.04 VM（Java 21）跑通 M2 的 16 项基础冒烟；真实 Paper 1.21.8 build 60 的 52,811,717 字节 jar 也在 Windows 上经 Rust Agent 下载落位成功（当时 19 项全过；现脚本新增 `java.list` 检查后带真实核心共 20 项）。TLS 冒烟用 `BLOCKNEXUS_SMOKE_TLS_CERT/KEY`，与 M1 相同。

## 目录

```
src/
  main.rs        参数入口、--version/--help、信号退出清理
  lib.rs         导出给集成测试与后续模块复用
  config.rs      CLI / env / agent.json 解析（与 Node loadConfig 对齐）
  crypto.rs      HKDF / HMAC proof / AES-256-GCM 帧 + Node golden vectors
  protocol.rs    双向握手状态机
  transport.rs   TCP / TLS / WS 升级（ws/wss、服务端/客户端）
  http.rs        最小异步 HTTP/1.1 客户端（JSON、重定向、chunked、下载）
  agent.rs       连接生命周期、重连、加密消息循环、RPC 派发、事件广播
  instance.rs    InstanceManager：实例列表、进程生命周期、控制台、核心目录/解析/下载/建实例
  java.rs        Linux Temurin JRE 安装、多版本列表/切换/卸载
  system.rs      sys.info / sys.stats / java 探测
tests/handshake.rs
tools/panel-smoke.js
tools/panel-connect-smoke.js
tools/m2-smoke.js
```

## 后续里程碑

- M2 余量：Fabric/Forge/NeoForge 安装器、paperclip 原版预置、镜像回退与哈希校验、实例编辑/属性；
- M3：文件分块传输、压缩/解压安全边界、备份/恢复/定时任务、删除前备份；
- M4：玩家/聊天/属性/Mod/图标/地图/Spark/域名检测/面板代下等；
- M5：面板安装器识别远端架构并上传静态二进制、SHA-256 校验、systemd 指向单文件、原子替换与回滚；同时把 Agent 版本/自动更新从 `agent.js` 契约切到 Rust 制品契约。
- 注意：M2 之后的子进程统一遵守隐藏窗口约定（Linux 无窗口问题；Windows 本地 Rust Agent 若未来启用，需显式 `CREATE_NO_WINDOW`，当前代码已对 taskkill/Java 探测等这样处理）。
- 在 M5 之前，本 crate 不参与 `npm run test:agent` 与现有发布包；它默认不改变线上 Agent。
