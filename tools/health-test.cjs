// 纯 HTTP 模拟核验 Web redroid_status 超时重试与同参去重，以及占用监控内存压力提示。
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const path = require('node:path');

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 960, height: 760 }, reducedMotion: 'reduce' });
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    page.setDefaultTimeout(8000);

    await page.addInitScript(() => {
      window.WebSocket = class {
        static OPEN = 1;
        static CONNECTING = 0;
        constructor() {
          this.readyState = 0;
          setTimeout(() => { this.readyState = 1; this.onopen?.(); }, 20);
        }
        close() { this.readyState = 3; this.onclose?.(); }
      };
    });

    const addr = '127.0.0.1:15555';
    let rdMode = 'error';
    const rdHits = {};
    const usageSamples = [
      { source: 'container', cpu_pct: 32, mem_gb: 6.8, mem_total_gb: 8.0, disk_gb: 3.2, disk_total_gb: 16.0, fps: 45, pressure: 'warning' },
      { source: 'container', cpu_pct: 68, mem_gb: 7.6, mem_total_gb: 8.0, disk_gb: 3.2, disk_total_gb: 16.0, fps: 28, pressure: 'critical' },
      { source: 'container', cpu_pct: 20, mem_gb: 7.2, mem_total_gb: 8.0, disk_gb: 3.2, disk_total_gb: 16.0, fps: 58, pressure: 'normal' },
    ];
    let usageIdx = 0;

    await page.route('**/*', route => {
      const file = new URL(route.request().url()).pathname;
      if (file === '/api/auth/status') return route.fulfill({ json: { needAuth: true, authenticated: true } });
      if (file === '/api/invoke/redroid_status') {
        const body = route.request().postDataJSON?.() || JSON.parse(route.request().postData() || '{}');
        const key = body.name || '';
        rdHits[key] = (rdHits[key] || 0) + 1;
        if (rdMode === 'hang') {
          setTimeout(() => route.abort().catch(() => {}), 7000).unref?.();
          return;
        }
        if (rdMode === 'error') {
          setTimeout(() => route.fulfill({ json: { ok: false, error: '探测失败' } }).catch(() => {}), 40).unref?.();
          return;
        }
        setTimeout(() => route.fulfill({
          json: { ok: true, data: { slot: 1, address: addr, listening: true } },
        }).catch(() => {}), 30).unref?.();
        return;
      }
      if (file === '/api/invoke/usage') {
        const sample = usageSamples[Math.min(usageIdx++, usageSamples.length - 1)];
        return route.fulfill({ json: { ok: true, data: sample } });
      }
      if (file.startsWith('/api/invoke/')) {
        const cmd = file.split('/').pop();
        const data = {
          env_info: { ok: true, standalone: true, redroidSlots: [1] },
          list_avds: [{ kind: 'remote', name: 'Android', addr, width: 720, height: 1280, api: 31 }],
          list_devices: [{ serial: addr, state: 'device', avd: 'Android', kind: 'remote' }],
          plugins_list: { items: [] },
          agent_statuses: [],
          agent_state: { turns: [], steps: [] },
        };
        return route.fulfill({ json: { ok: true, data: data[cmd] ?? null } });
      }
      if (['/', '/style.css', '/main.js', '/logo.png'].includes(file))
        return route.fulfill({ path: path.resolve('src', file === '/' ? 'index.html' : file.slice(1)) });
      return route.fulfill({ status: 404 });
    });

    await page.goto('http://localhost:18765');
    await page.waitForFunction(() => !!findInst('Android') && webEventWs?.readyState === 1);

    // 1. Web invoke redroid_status：相同参数并发只发一次，错误后释放，约 5 秒超时后可重试
    const batch1 = await page.evaluate(() => Promise.allSettled([
      invoke('redroid_status', { name: 'Android' }),
      invoke('redroid_status', { name: 'Android' }),
      invoke('redroid_status', { name: 'Android-2' }),
    ]));
    assert.deepEqual(batch1.map(r => r.status), ['rejected', 'rejected', 'rejected']);
    assert.equal(rdHits.Android, 1);
    assert.equal(rdHits['Android-2'], 1);

    rdMode = 'ok';
    const batch2 = await page.evaluate(() => Promise.all([
      invoke('redroid_status', { name: 'Android' }),
      invoke('redroid_status', { name: 'Android' }),
    ]));
    assert.equal(rdHits.Android, 2);
    assert.equal(batch2[0].address, addr);
    assert.deepEqual(batch2[0], batch2[1]);

    rdMode = 'hang';
    const timedOut = await page.evaluate(async () => {
      openRedroid(findInst('Android'));
      const t0 = performance.now();
      let failed = false;
      await Promise.race([
        invoke('redroid_status', { name: 'Android' }).catch(() => { failed = true; }),
        new Promise(r => setTimeout(r, 6800)),
      ]);
      await new Promise(r => setTimeout(r, 0));
      return { failed, elapsed: performance.now() - t0 };
    });
    assert.equal(rdHits.Android, 3);
    assert.equal(timedOut.failed, true, 'redroid_status 应在约 5 秒超时拒绝');
    assert.ok(timedOut.elapsed >= 4200 && timedOut.elapsed <= 6600, `超时耗时异常: ${timedOut.elapsed}ms`);

    rdMode = 'ok';
    await page.click('#rdRefresh');
    await page.waitForFunction(() => $('rdLink').disabled === false);
    assert.equal(rdHits.Android, 4);
    await page.click('#rdClose');

    // 2. 占用监控：pressure critical 显示 #monWarning，恢复 normal 隐藏，mMem 仍为含缓存总用量
    const waitMem = expected => page.waitForFunction(exp => {
      const el = document.getElementById('mMem').cloneNode(true);
      el.querySelectorAll('small').forEach(s => s.remove());
      return parseFloat(el.textContent.trim()) === exp;
    }, expected);

    await page.evaluate(s => { running.Android = s; openMonitor('Android'); }, addr);
    await waitMem(6.8);

    await waitMem(7.6);
    assert.equal(await page.isVisible('#monWarning'), true);
    assert.ok(((await page.textContent('#monWarning')) || '').trim().length > 0);

    await waitMem(7.2);
    assert.equal(await page.isVisible('#monWarning'), false);

    await page.evaluate(() => stopMon());
    assert.deepEqual(errors, []);
    console.log('Web redroid_status 超时重试去重与监控内存压力提示通过');
  } finally {
    await browser.close();
  }
})().catch(e => {
  console.error(e);
  process.exitCode = 1;
});
