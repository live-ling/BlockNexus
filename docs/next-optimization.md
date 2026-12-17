# 后续优化与已知边界

> 更新于 2026-12-17。基线：面板 `0.7.0`、Agent `0.5.6`；DDNS / frp 已合入 `main`。
> 这份清单只保留**现在仍然成立**的事项。已落地功能的用法见 [features.md](features.md)，历史调研稿与一次性排期已清理。

## 本轮已补齐

- **远程安装收尾**：启动 Agent 后先确认配置的端口真的在监听（失败会带服务日志报错），再自动放行本机 `ufw` / `firewalld` / 1Panel（iptables 后端，同时更新其持久化规则）中的该端口；端口一律取 `server.agent.port`，自定义端口同样生效。
- **AgentHub 重连**：`stopOutbound` 后立刻 `syncOutbound` 时，旧 WebSocket 的回调不再为旧状态重复安排重连，避免两套循环互相 kick。
- **剩余安全审计项**：Agent token 改为通过 `POST /api/servers/:id/token/reveal` 取出（不再用 `?token=1`）；「公网访问」域名校验；面板代下核心的每一跳 URL 校验与 1GB 上限（更新包按 200MB 限额）；Spark 报告链接只允许 `https://spark.lucko.me/...`。
- **frp 配置收口**：设置页不再编辑代理列表；代理只由实例详情页的「frp 绑定」维护，后端保留已有列表。

## 正在推进：Rust Agent（M1+M2 预览）

方向已定：**面板暂不变，只把 Agent 逐步迁到 Rust 原生静态单文件**，消除远端节点必须安装 Node 的麻烦，并减小首次安装流量/常驻内存。M1 已落地：协议兼容的握手/AES-GCM 帧、ws/wss 监听与回连、`hi` 事件与基础 RPC。**M2 已落地在 `agent-rs/`**（独立 crate，未接入安装器）：实例 `start/stop/restart/command/console/delete`、控制台与 `instance.updated` 事件、信号退出清理；`mc.versions` / `core.catalogs`、`instance.create/retry-install/reinstall` 和 vanilla/paper/purpur/folia/url/upload 的直链核心下载；Linux 的 `java.list/install/use/uninstall`（Temurin JRE → `/opt/blocknexus-java` + `/usr/local/bin/java`）。M2 余量：Fabric/Forge/NeoForge 安装器、paperclip 原版预置、镜像与哈希校验、备份/编辑等；安装器改造、另一版本号约定与 M3–M5 能力见 `agent-rs/README.md`。现有 Node Agent 继续默认可用，直到 M5 切换。

## 仍待做

### P1 — 安全与可靠性

- **`data/config.json` 凭据加密**：SSH 密码/私钥、Agent token、frp token、SMTP/AI 密钥目前仍是明文。Windows 可考虑 DPAPI，Linux 可考虑显式密钥文件（可选口令）。
- **凭据与面板访问面**：默认免密 + 对外可达时已有常驻告警；仍可补「反代后未配置 `--trust-proxy`」的运行时提示，以及一键开启登录保护的入口（frp 暴露提示目前只有文字警告）。
- **Agent 降权 / 隔离**：当前 systemd 服务与 MC 实例共享运行用户（通常是 root），没有额外沙箱；这是已知限制，不是可以默默忽略的「已经安全」。
- **SSRF 边界**：AI 地址与自定义核心 URL 目前只拦截字面量的链路本地/云元数据地址，**不做 DNS 解析锁定**（本机 Ollama / 局域网推理机是正当用法，不能一刀切禁私网）。要彻底防 DNS rebinding 需另做解析后 IP 固定与重定向策略。
- **DDNS 真机回归**：请求构造已有假 fetch 单测；仍建议用真实 Cloudflare / DNSPod zone 做一次 A/AAAA、变更检测与失败退避验收。
- **备份增强**：异地（WebDAV/S3）与恢复流程的定期演练。

### P2 — 产品价值

- **Agent 侧 frpc**：远程 / 异地实例目前不能走面板托管的 frpc；需要 Agent 在本机拉 frpc、回传日志与状态。
- **frpc 按需下载**：目前坚持「用户自备二进制」；若要内置下载，必须固定版本、校验 SHA-256 并允许用户关闭。
- **指标历史**：玩家数 / 内存 / 在线时长的分钟级聚合与图表。
- **整合包 / 服务端包导入**：识别 zip 中的核心与版本后建实例。
- **Windows 本地体验**：开机自启、端口占用提示等继续打磨。

## 已知边界（不是缺陷，但请在部署前知道）

- CGNAT / 无公网 IPv4 时 DDNS 无效，只能用 frp 或 IPv6；SakuraFrp 免费节点共享带宽、按流量计费，公开服仍建议公网 VPS 或自建 frps。
- 面板前端默认使用 `127.0.0.1:3080`；经反代或自建 HTTPS 时，Cookie 的 `Secure` 与 `--trust-proxy` 要按[部署指南](deployment.md)配对设置。
- 本仓库是单用户本地面板，不提供多租户 / 细粒度权限模型。
