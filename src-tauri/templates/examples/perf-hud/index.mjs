/**
 * Qgenie 官方性能悬浮窗运行时。
 *
 * - 通过受 `device.read` 能力门控的 `ctx.device.metrics(serial)` 采集真实设备性能数据；
 * - 维护每个实例最近 60 条环形采样供 overlay 小折线与 panel 趋势图共用；
 * - 面板里微调位置 / 样式 / 透明度时写入 `ctx.store`，overlay 下一次采样立即生效，无需重启插件。
 */
import { definePlugin } from './sdk/index.js';

const MAX_POINTS = 60;
const PREFS_KEY = 'hud_prefs';
const VALID_MODE = new Set(['full', 'compact']);

export default definePlugin(async (ctx) => {
  const historyBySerial = new Map();
  let lastSerial = '';
  let cachedPrefs = null;
  let lastBadge = null;

  function basePrefs() {
    const c = ctx.config || {};
    return {
      mode: VALID_MODE.has(c.mode) ? c.mode : 'full',
      interval_ms: clampNum(c.interval_ms, 500, 5000, 1000),
      opacity: clampNum(c.opacity, 35, 100, 84),
    };
  }

  function clampNum(v, lo, hi, def) {
    const n = Number(v);
    if (!Number.isFinite(n)) return def;
    return Math.max(lo, Math.min(hi, Math.round(n)));
  }

  async function loadPrefs() {
    if (cachedPrefs) return cachedPrefs;
    const base = basePrefs();
    const baseSig = JSON.stringify(base);
    try {
      const saved = await ctx.store.get(PREFS_KEY);
      if (saved && typeof saved === 'object' && saved._base === baseSig) {
        cachedPrefs = {
          mode: VALID_MODE.has(saved.mode) ? saved.mode : base.mode,
          interval_ms: clampNum(saved.interval_ms, 500, 5000, base.interval_ms),
          opacity: clampNum(saved.opacity, 35, 100, base.opacity),
        };
        return cachedPrefs;
      }
    } catch (e) {
      ctx.log('读取偏好失败：' + e.message);
    }
    cachedPrefs = base;
    return cachedPrefs;
  }

  async function resolveSerial(reqSerial) {
    const s = String(reqSerial || '').trim();
    if (s) {
      lastSerial = s;
      return s;
    }
    if (lastSerial) return lastSerial;
    try {
      const list = await ctx.device.list();
      if (Array.isArray(list) && list.length > 0) {
        const online = list.find((d) => d && d.state === 'device') || list[0];
        if (online && online.serial) {
          lastSerial = online.serial;
          return lastSerial;
        }
      }
    } catch (e) {
      ctx.log('列举设备失败：' + e.message);
    }
    return '';
  }

  ctx.handle('perf.sample', async (params) => {
    const p = params || {};
    const prefs = await loadPrefs();
    const serial = await resolveSerial(p.serial);
    if (!serial) {
      return { online: false, serial: '', sample: null, history: [], prefs };
    }
    let m;
    try {
      m = await ctx.device.metrics(serial);
    } catch (e) {
      return {
        online: false,
        serial,
        error: String((e && e.message) || e),
        sample: null,
        history: historyBySerial.get(serial) || [],
        prefs,
      };
    }

    const hintFps = Number(p.fpsHint);
    const fps =
      Number(m && m.fps) > 0
        ? Math.round(Number(m.fps))
        : Number.isFinite(hintFps) && hintFps > 0
          ? Math.round(hintFps)
          : 0;

    const sample = {
      ts: (m && m.ts) || Date.now(),
      serial,
      fps,
      cpu_pct: m && typeof m.cpu_pct === 'number' ? m.cpu_pct : null,
      mem_used_mb: m && typeof m.mem_used_mb === 'number' ? m.mem_used_mb : 0,
      mem_total_mb: m && typeof m.mem_total_mb === 'number' ? m.mem_total_mb : 0,
      mem_pct: m && typeof m.mem_pct === 'number' ? m.mem_pct : 0,
      battery_pct: m && typeof m.battery_pct === 'number' ? m.battery_pct : null,
      temp_c: m && typeof m.temp_c === 'number' ? m.temp_c : null,
      charging: Boolean(m && m.charging),
      pkg: String(p.pkg || '').trim(),
    };

    let arr = historyBySerial.get(serial);
    if (!arr) {
      arr = [];
      historyBySerial.set(serial, arr);
    }
    arr.push(sample);
    if (arr.length > MAX_POINTS) arr.splice(0, arr.length - MAX_POINTS);

    // 仅在帧率角标数值变化时同步按钮角标；不改写静态 title，避免鼠标悬停 tooltip 每秒闪烁
    if (ctx.ui && typeof ctx.ui.setButton === 'function') {
      const nextBadge = fps > 0 ? String(fps) : '';
      if (nextBadge !== lastBadge) {
        lastBadge = nextBadge;
        ctx.ui.setButton('hud', { badge: nextBadge }).catch(() => {});
      }
    }

    return { online: true, serial, sample, history: arr, prefs };
  });

  ctx.handle('perf.history', async (params) => {
    const p = params || {};
    const prefs = await loadPrefs();
    const serial = await resolveSerial(p.serial);
    const history = serial ? historyBySerial.get(serial) || [] : [];
    return { serial, history, prefs };
  });

  ctx.handle('perf.setPrefs', async (params) => {
    const cur = await loadPrefs();
    const patch = params || {};
    const next = {
      mode: VALID_MODE.has(patch.mode) ? patch.mode : cur.mode,
      interval_ms:
        patch.interval_ms !== undefined
          ? clampNum(patch.interval_ms, 500, 5000, cur.interval_ms)
          : cur.interval_ms,
      opacity:
        patch.opacity !== undefined
          ? clampNum(patch.opacity, 35, 100, cur.opacity)
          : cur.opacity,
    };
    cachedPrefs = next;
    await ctx.store.set(PREFS_KEY, Object.assign({ _base: JSON.stringify(basePrefs()) }, next));
    return { ok: true, prefs: next };
  });

  ctx.handle('perf.clear', async (params) => {
    const s = String((params && params.serial) || lastSerial || '').trim();
    if (s) historyBySerial.delete(s);
    else historyBySerial.clear();
    return { ok: true };
  });

  ctx.log('性能悬浮窗插件就绪，默认配置：' + JSON.stringify(await loadPrefs()));
});
