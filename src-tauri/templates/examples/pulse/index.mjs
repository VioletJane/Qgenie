/**
 * 事件插件。演示：
 *   1. ctx.on('act') 订阅 agent 对设备做的每个动作
 *   2. 用 store 累计统计（跨重启保留）
 *   3. 布景和面板各取所需：布景看"现在"，面板看"累计"
 *
 * 注意 overlay.html 收到的动作是**宿主直接推给页面的**，不经过这里——
 * 布景要跟手，绕一圈进程再回来会慢半拍。这里只负责统计。
 */
import { definePlugin } from './sdk/index.js';

const PREFIX = 'count:';

export default definePlugin(async (ctx) => {
  const s = ctx.store;

  async function bump(kind) {
    const k = PREFIX + kind;
    const n = (await s.get(k)) || 0;
    await s.set(k, n + 1);
  }

  async function stats() {
    const keys = await s.keys(PREFIX);
    const out = {};
    for (const k of keys) {
      out[k.slice(PREFIX.length)] = (await s.get(k)) || 0;
    }
    return out;
  }

  ctx.on('act', (e) => {
    // 这里不能 await 到阻塞事件流：宿主是一条条串行推的，
    // 一次慢写入会让后面的动作全排在它后面
    bump(e.kind).catch((err) => ctx.log('记数失败：' + err.message));
    ctx.log('act ' + e.kind + (e.text ? ' 在 ' + e.text : ''));
  });

  ctx.handle('ui.stats', async () => {
    const st = await stats();
    const total = Object.values(st).reduce((a, b) => a + b, 0);
    return { stats: st, total };
  });

  ctx.handle('ui.reset', async () => {
    const keys = await s.keys(PREFIX);
    if (keys.length) await s.tx(keys.map((k) => ['del', k]));
    return { ok: true };
  });

  ctx.log('脉冲插件就绪，历史统计：' + JSON.stringify(await stats()));
});
