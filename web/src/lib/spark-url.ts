/**
 * Spark 报告链接白名单。
 *
 * Agent 端按 `https://spark.lucko.me/<code>` 生成链接，但渲染来自控制台解析的远端数据时，
 * 前端仍应再做一次协议 + 主机白名单（审计 R3 的纵深缺失）：即使某天上游数据被改成
 * `javascript:` 或任意外链，也不会在面板里变成可点击的链接。
 */
export function safeSparkReportUrl(raw: string): string | null {
  try {
    const u = new URL(raw);
    if (u.protocol !== 'https:' || u.hostname !== 'spark.lucko.me') return null;
    return u.toString();
  } catch {
    return null;
  }
}
