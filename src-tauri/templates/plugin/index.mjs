/**
 * 插件入口。宿主会 `node index.mjs` 起一个进程跑它。
 *
 * 这个文件里能做的事，全部由 manifest.json 决定：
 *   - 用 ctx.device.* 需要声明 device.read / device.input
 *   - 用 ctx.agent.note 需要声明 agent.invoke
 *   - 工具的名字/描述/参数写在 manifest 的 tools 里，这里只绑实现
 *
 * 日志用 ctx.log（走 stderr，会进 plugin-data/<id>/log.txt）。
 * **不要 console.log** —— stdout 是协议通道，多打一行会变成畸形帧。
 */
import { definePlugin } from './sdk/index.js';

export default definePlugin(async (ctx) => {
  ctx.log('起来了，配置是 ' + JSON.stringify(ctx.config));

  // 1) agent 能调用的工具
  ctx.tools.register({
    name: '__TOOL__',
    run: async () => {
      const list = await ctx.device.list();
      return `${ctx.config.greeting || '你好'}，现在有 ${list.length} 个实例在跑`;
    },
  });

  // 2) 给自己的界面调的方法（ui.html 里 qgenie.call('ping') 调它）
  ctx.handle('ping', (p) => ({
    from: ctx.id,
    echo: p && p.text ? String(p.text) : null,
    at: Date.now(),
  }));

  // 3) agent 每次动设备都会推过来（需要 device.read）
  ctx.on('act', (e) => ctx.log('它动了：' + e.kind));
});
