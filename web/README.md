# BlockNexus 前端

React 19 + TypeScript + Vite + Tailwind CSS 4（shadcn/beUI 组件）。由 `panel/server.js` 托管构建产物 `web/dist/`。

```bash
npm install
npm run dev       # Vite 开发服务器；/api、/agent.js 代理到 127.0.0.1:3080
npm test          # Vitest 单元测试（纯逻辑，node 环境）
npm run lint      # oxlint
npm run build     # tsc -b && vite build → web/dist
```

完整说明见 [../docs/development.md](../docs/development.md)；仓库级构建用 `npm run build:web`。
