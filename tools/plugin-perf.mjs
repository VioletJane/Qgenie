#!/usr/bin/env node
/**
 * 插件框架性能基线（P6-4）。
 *
 * 数字要能复现，所以全部现场测量，不抄历史结论：
 *   - 冷启动：进程 spawn → CDP 页面可连 → 页面 IPC 就绪
 *   - 常驻内存：主进程 WorkingSet + 每个 sidecar 的 WorkingSet
 *   - sidecar 数量：逐个启用 tasks 模板，看内存是否线性
 *   - overlay 对帧率的影响：同一页面，挂/不挂一个持续动画的 overlay，
 *     各测 3 秒 requestAnimationFrame 的实际帧率
 *
 * 用独立 QGENIE_HOME 起实例，不碰用户插件和数据。
 * 用法：node tools/plugin-perf.mjs [--exe ...] [--port 9346] [--plugins 8]
 */
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';

const argv = process.argv.slice(2);
const arg = (name, fallback) => {
  const i = argv.indexOf('--' + name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};
const PORT = Number(arg('port', '9346'));
const PLUGINS = Number(arg('plugins', '8'));
/* --cpu：只量 CPU（P2-7 的"窗口切走时面 display:none，渲染真的停了吗"）。
   这条路径**不能**带 --disable-background-timer-throttling 之类：
   它们的作用正是阻止浏览器在后台降频，带着测就永远测不出"停没停"。 */
const CPU_MODE = argv.includes('--cpu');
const EXE = path.resolve(arg('exe', 'Qgenie-debug.exe'));
if (!fs.existsSync(EXE)) {
  console.error('找不到可执行文件：' + EXE);
  process.exit(2);
}

const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'qgenie-perf-'));
const LOG = path.join(TMP, 'qgenie.log');
const out = fs.openSync(LOG, 'w');
const t0 = Date.now();
const child = spawn(EXE, [], {
  cwd: path.dirname(EXE),
  env: {
    ...process.env,
    QGENIE_HOME: TMP,
    QGENIE_NODE: process.execPath,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: CPU_MODE
      ? `--remote-debugging-port=${PORT}`
      : `--remote-debugging-port=${PORT} --disable-background-timer-throttling `
        + '--disable-renderer-backgrounding --disable-backgrounding-occluded-windows',
  },
  stdio: ['ignore', out, out],
});
let appExit = null;
child.on('exit', (c) => { appExit = c; });

function stop(code) {
  try { execFileSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' }); } catch (e) {}
  try { fs.closeSync(out); } catch (e) {}
  try { fs.rmSync(TMP, { recursive: true, force: true }); } catch (e) {}
  process.exit(code);
}

async function pageReady(timeout = 30000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    if (appExit !== null) throw new Error('实例提前退出：' + appExit + '（看 ' + LOG + '）');
    try {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json();
      const page = list.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
      if (page) return page;
    } catch (e) {}
    await new Promise((r) => setTimeout(r, 200));
  }
  throw new Error('等不到调试端口');
}

class Cdp {
  constructor(ws) { this.ws = ws; this.id = 0; this.pending = new Map(); }
  static async connect(url) {
    const ws = new WebSocket(url);
    await new Promise((res, rej) => {
      ws.addEventListener('open', res, { once: true });
      ws.addEventListener('error', rej, { once: true });
    });
    const c = new Cdp(ws);
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(ev.data);
      const p = c.pending.get(m.id);
      if (p) { c.pending.delete(m.id); p(m); }
    });
    return c;
  }
  send(method, params) {
    const id = ++this.id;
    this.ws.send(JSON.stringify({ id, method, params: params || {} }));
    return new Promise((res) => this.pending.set(id, res));
  }
  async eval(expr) {
    const m = await this.send('Runtime.evaluate', { expression: expr, returnByValue: true, awaitPromise: true, userGesture: true });
    if (m.result && m.result.exceptionDetails) {
      const e = m.result.exceptionDetails.exception || m.result.exceptionDetails;
      throw new Error(e.description || e.value || 'eval failed');
    }
    return m.result && m.result.result ? m.result.result.value : undefined;
  }
}

function ps(script) {
  const p = execFileSync('powershell.exe', ['-NoProfile', '-Command', script], { encoding: 'utf8' });
  return p.trim();
}

function memSnapshot() {
  const app = Number(ps(`(Get-Process -Id ${child.pid}).WorkingSet64`)) || 0;
  // sidecar 是主进程直接 spawn 的 node 子进程；按 ParentProcessId 认，
  // 不按命令行里的路径认——spawn 用的是相对入口（current_dir + index.mjs），
  // 命令行里根本没有临时目录。
  const json = ps(`@(Get-CimInstance Win32_Process -Filter "Name='node.exe'" | Where-Object { $_.ParentProcessId -eq ${child.pid} } | Select-Object ProcessId,WorkingSetSize) | ConvertTo-Json -Compress`);
  let procs = [];
  try { procs = JSON.parse(json || '[]'); } catch (e) { procs = []; }
  if (!Array.isArray(procs)) procs = [procs];
  const sidecars = procs.map((p) => Number(p.WorkingSetSize) || 0);
  return {
    appMB: +(app / 1048576).toFixed(1),
    sidecarCount: sidecars.length,
    sidecarMB: sidecars.map((n) => +(n / 1048576).toFixed(1)),
    sidecarTotalMB: +(sidecars.reduce((a, b) => a + b, 0) / 1048576).toFixed(1),
  };
}

function mksid() { return 'com.example.perf' + Math.floor(Math.random() * 1e9); }

/* 进程累计 CPU 时间（秒）。取两次差值就是这段时间真正烧掉的 CPU——
   比看任务管理器的瞬时百分比稳，也不受采样时机影响。 */
function cpuSeconds() {
  const v = ps(`(Get-Process -Id ${child.pid}).TotalProcessorTime.TotalSeconds`);
  return Number(v) || 0;
}

/* 一个持续动画的 overlay 夹具。CPU 那条路径要用同一个页面：
   换一个更花哨的页面，测出来的数字就没法和帧率那组对照。 */
function writeOverlayFixture() {
  const ovId = 'com.example.perfoverlay';
  const ovDir = path.join(TMP, 'plugins', ovId);
  fs.mkdirSync(ovDir, { recursive: true });
  fs.writeFileSync(path.join(ovDir, 'manifest.json'), JSON.stringify({
    manifest_version: 2, id: ovId, name: '性能 overlay', version: '0.1.0',
    surfaces: { overlay: { entry: 'overlay.html' } }, capabilities: [],
  }, null, 2));
  fs.writeFileSync(path.join(ovDir, 'overlay.html'), `<!doctype html><html><head><meta charset="utf-8"><style>
      html,body{margin:0;height:100%;background:transparent;overflow:hidden}
      .dot{position:absolute;width:160px;height:160px;border-radius:50%;
        background:radial-gradient(circle,#8b7cf6aa,transparent 70%);
        animation:fly 2s linear infinite alternate}
      @keyframes fly{from{transform:translate(-40px,-40px)}to{transform:translate(70vw,70vh)}}
    </style></head><body><div class="dot"></div></body></html>`);
  return ovId;
}

const MOUNT_OVERLAY = (id) => `(async()=>{
  const inv = (window.__TAURI__&&window.__TAURI__.core)?window.__TAURI__.core.invoke
    :(c,a)=>window.__TAURI_INTERNALS__.invoke(c,a||{},{});
  await inv('plugin_reload',{id:${JSON.stringify(id)}});
  await loadPlugins();
  const p=(PLUG_DATA.items||[]).find(x=>x.id===${JSON.stringify(id)});
  if(!p) return 'no-plugin';
  mountSurface('overlay', p);
  await new Promise(r=>setTimeout(r,700));
  return 'mounted:'+(!document.getElementById('surfOverlay').hidden && !!SURF.overlay);
})()`;

async function measureFps(cdp, ms = 3000) {
  const r = await cdp.eval(`(async()=>{
    const t0 = performance.now(); let frames = 0; let last = t0; const gaps = [];
    await new Promise((done) => {
      function tick(t) { frames++; gaps.push(t - last); last = t;
        if (t - t0 >= ${ms}) done(); else requestAnimationFrame(tick); }
      requestAnimationFrame(tick);
    });
    const span = performance.now() - t0;
    gaps.sort((a,b)=>a-b);
    return { fps: +(frames / (span / 1000)).toFixed(1),
             p95gap: +(gaps[Math.floor(gaps.length * 0.95)] || 0).toFixed(2),
             frames };
  })()`);
  return r;
}

(async () => {
  try {
    const page = await pageReady();
    const tPage = Date.now();
    const cdp = await Cdp.connect(page.webSocketDebuggerUrl);
    let ipc = false;
    for (let i = 0; i < 100 && !ipc; i++) {
      ipc = await cdp.eval("!!(window.__TAURI__ && window.__TAURI__.core) || !!(window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke)");
      if (!ipc) await new Promise((r) => setTimeout(r, 100));
    }
    const tIpc = Date.now();
    if (!ipc) throw new Error('IPC 没起来');

    /* ---- 渲染暂停模式（P2-7）----
       要验证的是"面被藏起来之后，iframe 还画不画"。
       一开始用 ShowWindow 最小化窗口来模拟，实测不行：WebView2 的
       document.visibilityState 一直报 visible，rAF 帧数一点没降，
       拿到的 CPU 差异全是噪声。所以改成直接验证实现本身：
       把面设成 display:none（这正是 visibilitychange 处理里做的事），
       再数**iframe 自己**的 rAF——父页面的帧数和 iframe 是否在画是两回事。 */
    if (CPU_MODE) {
      const ovId = writeOverlayFixture();
      await new Promise((r) => setTimeout(r, 800));
      const mounted = await cdp.eval(MOUNT_OVERLAY(ovId));
      await new Promise((r) => setTimeout(r, 1000));

      // iframe 在 WebView2 里是独立 target，单独连上去数它自己的帧
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json();
      const ft = list.find((t) => (t.url || '').includes(ovId) && t.webSocketDebuggerUrl);
      if (!ft) throw new Error('找不到 overlay iframe 的调试目标：' + list.map((t) => t.url).join(' | '));
      const fcdp = await Cdp.connect(ft.webSocketDebuggerUrl);

      const countFrames = async (ms) => {
        await fcdp.eval(`(()=>{ window.__f = 0; window.__stop = false;
          const tick = () => { if (window.__stop) return; window.__f++; requestAnimationFrame(tick); };
          requestAnimationFrame(tick); return 'go'; })()`);
        await new Promise((r) => setTimeout(r, ms));
        const n = await fcdp.eval(`(()=>{ window.__stop = true; return window.__f || 0; })()`);
        return Number(n) || 0;
      };

      const cpu0 = cpuSeconds();
      const shownFrames = await countFrames(2500);
      const shownCpu = cpuSeconds() - cpu0;

      // 模拟"窗口切走"：visibilitychange 的处理就是给面加 display:none
      await cdp.eval(`(()=>{ const el = document.getElementById('surfOverlay');
        el.style.display = 'none'; return el.style.display; })()`);
      await new Promise((r) => setTimeout(r, 400));
      const cpu1 = cpuSeconds();
      const hiddenFrames = await countFrames(2500);
      const hiddenCpu = cpuSeconds() - cpu1;

      // 还原，确认还能继续画（隐藏不是不可逆的）
      await cdp.eval(`(()=>{ document.getElementById('surfOverlay').style.display = ''; return 'ok'; })()`);
      await new Promise((r) => setTimeout(r, 400));
      const backFrames = await countFrames(1500);

      const report = {
        mode: 'render-pause',
        overlay: mounted,
        shown: { frames: shownFrames, fps: +(shownFrames / 2.5).toFixed(1), cpuSec: +shownCpu.toFixed(3) },
        hidden: { frames: hiddenFrames, fps: +(hiddenFrames / 2.5).toFixed(1), cpuSec: +hiddenCpu.toFixed(3) },
        backToShown: { frames: backFrames, fps: +(backFrames / 1.5).toFixed(1) },
        /* 隐藏后帧数应当接近 0。留着一点也不是错——iframe 里的定时器
           还可能跑，只是不再绘制；判据是"降了一个数量级"。 */
        paused: hiddenFrames < Math.max(5, shownFrames * 0.1),
      };
      console.log(JSON.stringify(report, null, 2));
      stop(0);
      return;
    }

    // 让首屏渲染和启动扫描跑完，再量内存
    await new Promise((r) => setTimeout(r, 1200));
    const base = memSnapshot();
    const fpsBase = await measureFps(cdp);

    // overlay 夹具：一个持续动画的布景，不需要运行时和能力
    const ovId = writeOverlayFixture();

    const mounted = await cdp.eval(MOUNT_OVERLAY(ovId));
    const fpsOverlay = await measureFps(cdp);

    // 逐个启用运行时插件，量 sidecar 规模
    const enabled = [];
    for (let i = 0; i < PLUGINS; i++) {
      const id = 'com.example.perfrt' + i;
      const r = await cdp.eval(`(async()=>{
        const inv = (window.__TAURI__&&window.__TAURI__.core)?window.__TAURI__.core.invoke
          :(c,a)=>window.__TAURI_INTERNALS__.invoke(c,a||{},{});
        const id=${JSON.stringify(id)};
        await inv('plugin_create_template',{id,name:'perf '+${i},kind:'tasks'});
        await inv('plugin_set_enabled',{id,enabled:true});
        for(let k=0;k<40;k++){
          try{ const items=await inv('plugin_rt_call',{id,method:'ui.list',params:{}}); if(Array.isArray(items)) return 'ready'; }catch(e){}
          await new Promise(r=>setTimeout(r,100));
        }
        return 'timeout';
      })()`);
      if (r !== 'ready') throw new Error('sidecar ' + id + ' 没就绪：' + r);
      enabled.push(id);
    }
    await new Promise((r) => setTimeout(r, 800));
    const loaded = memSnapshot();

    const report = {
      coldStartMs: { toPage: tPage - t0, toIpc: tIpc - t0 },
      baseline: Object.assign({}, base, { fps: fpsBase }),
      overlay: Object.assign({ mounted }, { fps: fpsOverlay }),
      sidecars: Object.assign({ plugins: PLUGINS, enabled: enabled.length }, loaded),
      avgSidecarMB: loaded.sidecarCount ? +(loaded.sidecarTotalMB / loaded.sidecarCount).toFixed(1) : 0,
    };
    console.log(JSON.stringify(report, null, 2));
    stop(0);
  } catch (e) {
    console.error('PERF FAIL：' + (e && e.message ? e.message : e));
    console.error('日志：' + LOG);
    stop(1);
  }
})();
