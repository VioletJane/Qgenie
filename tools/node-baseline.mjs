#!/usr/bin/env node
/**
 * 单个插件进程的内存里，有多少是 Node 本身的？
 *
 * 背景：性能基线量到 sidecar 约 42MB/个，但那个数字里混着三部分：
 *   1. Node 运行时自己（空进程也要占）
 *   2. SDK（sdk/index.js 的协议循环 + ctx）
 *   3. 插件自己的代码和数据
 * 不拆开就不知道优化空间在哪：如果空 Node 就 40MB，那"优化插件框架"
 * 基本是白费力气；如果空 Node 只有 20MB，说明 SDK 或插件代码有空间。
 *
 * 做法：起三个进程，各等 3 秒让 GC 稳定，读 WorkingSet 和 Private Bytes：
 *   A. node -e ""                     纯空进程
 *   B. node -e "setInterval(...)"     常驻空进程（和 sidecar 一样不退）
 *   C. 加载 SDK + definePlugin        常驻 + SDK
 *   D. 真实 tasks 示例                常驻 + SDK + 插件代码
 *
 * 用法：node tools/node-baseline.mjs [--exe path/to/qgenie.exe]
 * 退出码 0 = 量完；非 0 = 起不来（会打印原因）。
 */
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';

const NODE = process.execPath;
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'qgenie-baseline-'));

function ps(script) {
  return execFileSync('powershell.exe', ['-NoProfile', '-Command', script], { encoding: 'utf8' }).trim();
}

/** 读一个 pid 的 WorkingSet 和 Private Bytes（字节）。进程没了返回 null。 */
function memOf(pid) {
  try {
    const out = ps(`$p = Get-Process -Id ${pid} -ErrorAction Stop; "$($p.WorkingSet64) $($p.PrivateMemorySize64)"`);
    const [ws, priv] = out.split(/\s+/).map(Number);
    if (!ws) return null;
    return { ws, priv };
  } catch (e) {
    return null;
  }
}

const mb = (n) => +(n / 1048576).toFixed(1);

async function measure(label, args, cwd) {
  const child = spawn(NODE, args, { cwd, stdio: ['ignore', 'ignore', 'ignore'] });
  // 3 秒：足够 V8 完成首轮 GC 和惰性初始化。太短会把启动期的临时对象算进去。
  await new Promise((r) => setTimeout(r, 3000));
  const m = memOf(child.pid);
  let out = null;
  if (m) {
    out = { label, pid: child.pid, workingSetMB: mb(m.ws), privateMB: mb(m.priv) };
  }
  try {
    child.kill('SIGKILL');
  } catch (e) { /* 已经退了 */ }
  return out;
}

(async () => {
  try {
    // A：什么都不做，立刻退出——量不到（进程已经没了），所以只作对照说明
    // 实际用 B 作为"空 Node 常驻"的基线
    const empty = path.join(TMP, 'empty.js');
    fs.writeFileSync(empty, 'setInterval(() => {}, 1000);\n');

    // C：加载 SDK 并 definePlugin 一个空 setup
    const sdkDir = path.resolve('sdk');
    if (!fs.existsSync(path.join(sdkDir, 'index.js'))) {
      throw new Error('找不到 sdk/index.js，请在仓库根目录运行');
    }
    const withSdk = path.join(TMP, 'with-sdk.mjs');
    fs.writeFileSync(withSdk, `import { definePlugin } from ${JSON.stringify('file:///' + path.join(sdkDir, 'index.js').replace(/\\/g, '/'))};
export default definePlugin(async (ctx) => { ctx.log('baseline'); });
`);

    // D：真实示例（tasks 有 store 调用和两个工具）
    const tasksDir = path.resolve('src-tauri/templates/examples/tasks');
    const hasTasks = fs.existsSync(path.join(tasksDir, 'index.mjs'));

    const rows = [];
    rows.push(await measure('B 空 Node（常驻）', [empty], TMP));
    rows.push(await measure('C + SDK（空 setup）', [withSdk], TMP));
    if (hasTasks) {
      // 示例用相对路径 import ./sdk/index.js，所以要拷一份 sdk 过去
      const dir = path.join(TMP, 'tasks');
      fs.cpSync(tasksDir, dir, { recursive: true });
      fs.cpSync(sdkDir, path.join(dir, 'sdk'), { recursive: true });
      rows.push(await measure('D + SDK + tasks 示例', ['index.mjs'], dir));
    }

    const ok = rows.filter(Boolean);
    if (ok.length < 2) throw new Error('进程没起来，量不到内存');
    const base = ok[0];
    const report = {
      node: process.version,
      rows: ok.map((r) => ({
        ...r,
        sdkOverBaseMB: +(r.workingSetMB - base.workingSetMB).toFixed(1),
      })),
      /* 关键结论：SDK 自己占多少。如果这个数很小，说明 42MB 里绝大部分是 Node，
         优化插件框架的收益就有限，该考虑的是"少开进程"或换运行时。 */
      sdkCostMB: ok.length > 1 ? +(ok[1].workingSetMB - base.workingSetMB).toFixed(1) : null,
    };
    console.log(JSON.stringify(report, null, 2));
    fs.rmSync(TMP, { recursive: true, force: true });
    process.exit(0);
  } catch (e) {
    console.error('BASELINE FAIL：' + (e && e.message ? e.message : e));
    try { fs.rmSync(TMP, { recursive: true, force: true }); } catch (err) {}
    process.exit(1);
  }
})();
