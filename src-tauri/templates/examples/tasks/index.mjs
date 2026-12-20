/**
 * 任务清单。演示三件事：
 *   1. 用 ctx.store 存数据（不用自己开文件，写是原子的）
 *   2. 给 agent 两个工具（它自己会决定什么时候用）
 *   3. 界面和运行时双向：界面加任务 → 运行时存；agent 加任务 → 界面刷新
 *
 * 键的设计：`task:<时间戳>`。用前缀是因为宿主只提供「按键名前缀列出来」，
 * 没有"遍历所有值"这种接口——一次把几百条内容全传过去没有意义。
 */
import { definePlugin } from './sdk/index.js';

const PREFIX = 'task:';

export default definePlugin(async (ctx) => {
  const s = ctx.store;

  async function all() {
    const keys = await s.keys(PREFIX);
    const out = [];
    for (const k of keys) {
      const v = await s.get(k);
      if (v) out.push(Object.assign({ key: k }, v));
    }
    // 按加入时间排：键里的时间戳天然有序，列出来就不用再排
    return out.sort((a, b) => (a.key < b.key ? -1 : 1));
  }

  async function add(text) {
    const t = String(text || '').trim();
    if (!t) throw new Error('内容是空的');
    const key = PREFIX + Date.now() + '-' + Math.random().toString(36).slice(2, 6);
    await s.set(key, { text: t, done: false, at: Date.now() });
    return { key, count: (await s.keys(PREFIX)).length };
  }

  // ---- 给 agent 的工具 ----
  ctx.tools.register({
    name: '__TOOL___add',
    run: async (args) => {
      const r = await add(args.text);
      return `已加入「${args.text}」，现在共 ${r.count} 条`;
    },
  });

  ctx.tools.register({
    name: '__TOOL___list',
    run: async () => {
      const items = (await all()).filter((x) => !x.done);
      if (items.length === 0) return '清单是空的';
      return items.map((x, i) => `${i + 1}. ${x.text}`).join('\n');
    },
  });

  // ---- 给自己的界面 ----
  ctx.handle('ui.list', () => all());

  ctx.handle('ui.add', async (p) => {
    const r = await add(p && p.text);
    return { ok: true, count: r.count };
  });

  ctx.handle('ui.toggle', async (p) => {
    const key = String((p && p.key) || '');
    if (!key.startsWith(PREFIX)) throw new Error('键不对');
    const v = await s.get(key);
    if (!v) throw new Error('这一条已经没了');
    v.done = !v.done;
    await s.set(key, v);
    return { ok: true };
  });

  ctx.handle('ui.clear_done', async () => {
    const done = (await all()).filter((x) => x.done).map((x) => x.key);
    if (done.length) await s.tx(done.map((k) => ['del', k]));
    return { removed: done.length };
  });

  ctx.log('任务清单就绪，现有 ' + (await all()).length + ' 条');
});
