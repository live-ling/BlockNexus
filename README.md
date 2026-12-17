# BlockNexus

一个管理 Minecraft 服务器的本地面板：Windows 桌面外壳 / 浏览器打开面板，通过 SSH 把 Agent 装到 Linux 服务器（也可面板同机托管），在网页上完成开服、实例与文件管理、玩家/备份/定时任务，以及可选的 DDNS 与 frp。

## 30 秒上手

### Windows 便携包（推荐）

1. 从 [Releases](https://github.com/live-ling/BlockNexus/releases) 下载 `BlockNexus-<版本>-portable.zip`
2. **解压到任意目录**（不要在压缩包里直接运行），双击 `BlockNexus.exe`
3. 桌面窗口会自动启动并打开面板；需要手动访问时用 `http://127.0.0.1:3080`

### 从源码运行

```bash
git clone https://github.com/live-ling/BlockNexus.git
cd BlockNexus
npm install && npm run build:web
node panel/server.js        # http://127.0.0.1:3080
```

需要 Node.js >= 18。Linux 下还可以用 systemd 托管，见[部署指南](docs/deployment.md)。

## 能做什么

- **快速添加**：填 SSH 地址即可安装 Agent；可选同时创建并启动实例（默认只装 Agent）。安装器会检测 Node、注册 systemd、确认端口真正监听，并自动放行本机 `ufw` / `firewalld` / 1Panel（iptables）防火墙中的 Agent 端口；仍连不上时再检查云安全组。
- **实例管理**：创建/启动/停止/重启、实时控制台与指令、Java 多版本、核心下载与面板代下、`server.properties` 可视化编辑、Mod 与插件配置、Spark 性能诊断、世界地图。
- **日常运维**：文件管理（分块续传 / SFTP 直传 / 压缩解压）、玩家统计与聊天记录、封禁目录、备份与恢复、定时备份/重启、崩溃重启、邮件通知。
- **网络与更新**：DDNS（Cloudflare / DNSPod / DuckDNS / Callback）、frp 内网穿透（SakuraFrp 配置导入 / 自建 frps）、Agent 自动更新、面板应用内更新（签名清单 + 回滚）。
- **可选匿名遥测**（默认关闭）：只上报版本、系统、计数与错误码，不包含服务器地址、文件名或日志正文。

## 使用模式

| 场景 | 部署方式 | 说明 |
|---|---|---|
| 本地 Windows 开服 | 便携包，双击即用 | 面板与 MC 同一台机器 |
| 本地或云端 Linux | 源码 + systemd | 同机开服 |
| 面板本地、MC 远程 | 「快速添加」填 SSH | Agent 自动安装到远程 Linux；端口可自定义（默认 3099） |

## 安全三句话

- 面板默认只监听 `127.0.0.1` 且无密码；对外访问**必须**开启登录保护。
- `data/config.json` 明文保存 SSH 密码、Agent token、frp token、SMTP/AI 密钥：收紧文件权限并只备份到可信位置。
- 反代后要加 `--trust-proxy`；把面板经 frp 暴露到公网前，先确认登录保护已开启。

## 文档

- [功能说明](docs/features.md) — 用户向完整功能说明与 API 一览
- [部署指南](docs/deployment.md) — Windows 便携包 / 源码 / Linux systemd / 远程 Agent / 反代 / 安全清单
- [开发文档](docs/development.md) — 加密通道、目录结构、构建、测试、发布门禁
- [后续优化与已知边界](docs/next-optimization.md)

## 许可证

MIT License — 详见 [LICENSE](LICENSE)
