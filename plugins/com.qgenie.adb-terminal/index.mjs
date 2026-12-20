import { definePlugin } from './sdk/index.js';

export default definePlugin(async ctx => {
  // 历史和最近结果只驻留在运行时。收起抽屉不丢，停用插件即释放。
  const sessions = new Map();
  function session({ avd, serial }) {
    if (!avd || !serial) throw Error('请先连接设备');
    const key = JSON.stringify([avd, serial]);
    if (!sessions.has(key)) sessions.set(key, { history: [], busy: false, last: null });
    return sessions.get(key);
  }
  function command(text) {
    const cmd = String(text || '').trim();
    if (!cmd || /[\r\n\0]/.test(cmd) || cmd.length > 2000) throw Error('请输入单行命令，最多 2000 字');
    if (/^adb(?:\.exe)?(?:\s|$)/i.test(cmd)) throw Error('已连接 ADB Shell，请去掉 adb shell 前缀');
    return cmd;
  }

  ctx.handle('terminal.state', args => session(args));
  ctx.handle('terminal.run', async args => {
    const s = session(args);
    if (s.busy) throw Error('这台设备还有命令在执行');
    const cmd = command(args.cmd);
    s.busy = true;
    s.history = [cmd, ...s.history.filter(c => c !== cmd)].slice(0, 50);
    const start = Date.now();
    try {
      const { output, exit_code } = await ctx.device.shell(args.serial, cmd);
      const text = output.length > 65536 ? output.slice(0, 65536) + '\n… 输出已截断（64K 字符）' : output;
      s.last = { cmd, text, code:exit_code };
    } catch (err) {
      s.last = { cmd, text:err.message || String(err), code:null };
    } finally {
      s.busy = false;
    }
    s.last.ms = Date.now() - start;
    return s;
  });
  ctx.handle('terminal.clear', args => {
    const s = session(args);
    if (s.busy) throw Error('请等待命令执行完毕');
    s.history = [];
    s.last = null;
    return s;
  });

  // 只持久化用户明确收藏的命令，不保存输出。
  const favorites = async () => (await ctx.store.get('favorites')) || [];
  ctx.handle('terminal.favorites', favorites);
  ctx.handle('terminal.star', async ({cmd}) => {
    const text = command(cmd);
    const list = await favorites();
    const next = list.includes(text) ? list.filter(c => c !== text) : [text, ...list];
    if (next.length > 30) throw Error('最多收藏 30 条命令');
    await ctx.store.set('favorites', next);
    return next;
  });
});
