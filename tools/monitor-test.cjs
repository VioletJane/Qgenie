// 仅用模拟 IPC 核验占用监控空值占位、零值有效、实例切换防串包与停止后禁刷新，不触碰真实设备。
const { chromium } = require('playwright-core');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const p = await browser.newPage({locale:'zh-CN', viewport: { width: 1200, height: 840 }, reducedMotion: 'reduce' });
    p.setDefaultTimeout(5000);
    const errors = [];
    p.on('pageerror', err => errors.push(err.message));

    await p.addInitScript(() => {
      const mockDevs = [
        { serial: 'emulator-5554', state: 'device', avd: 'inst-a', kind: 'remote' },
        { serial: 'emulator-5556', state: 'device', avd: 'inst-b', kind: 'remote' },
      ];
      const mockAvds = [
        { name: 'inst-a', kind: 'remote', addr: 'emulator-5554', api: '34', tag: 'remote', abi: 'arm64-v8a' },
        { name: 'inst-b', kind: 'remote', addr: 'emulator-5556', api: '34', tag: 'remote', abi: 'arm64-v8a' },
      ];
      window.__monCalls = [];
      window.__monQueue = [];
      window.__resolveUsage = (serial, payload, oldest = false) => {
        const pred = r => !serial || r.args?.serial === serial;
        const idx = oldest ? window.__monQueue.findIndex(pred) : window.__monQueue.findLastIndex(pred);
        if (idx < 0) throw new Error('未找到待决 usage 请求: ' + serial);
        const [req] = window.__monQueue.splice(idx, 1);
        req.resolve(payload);
      };
      window.__TAURI_INTERNALS__ = {
        invoke: (cmd, args) => {
          if (cmd === 'list_devices') return Promise.resolve(mockDevs);
          if (cmd === 'list_avds') return Promise.resolve(mockAvds);
          if (cmd === 'usage') {
            window.__monCalls.push(args || {});
            if (!args?.serial) {
              return Promise.resolve({
                cpu_pct: null, mem_gb: null, disk_gb: null, disk_total_gb: null, fps: null,
              });
            }
            return new Promise((resolve, reject) => {
              window.__monQueue.push({ args, resolve, reject });
            });
          }
          return Promise.resolve([]);
        },
      };
    });

    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(300);

    await p.evaluate(() => {
      running['inst-a'] = 'emulator-5554';
      running['inst-b'] = 'emulator-5556';
    });

    const readMon = () => p.evaluate(() => {
      const val = id => {
        const el = document.getElementById(id).cloneNode(true);
        el.querySelectorAll('small').forEach(s => s.remove());
        return el.textContent.trim();
      };
      return {
        show: document.getElementById('monWin').classList.contains('show'),
        sub: document.getElementById('monSub').textContent.trim(),
        mCpu: val('mCpu'),
        mMem: val('mMem'),
        mDisk: val('mDisk'),
        mFps: val('mFps'),
        bCpu: document.getElementById('bCpu').style.width,
        bMem: document.getElementById('bMem').style.width,
        bDisk: document.getElementById('bDisk').style.width,
        bFps: document.getElementById('bFps').style.width,
        chart: document.getElementById('chartPath').getAttribute('d') || '',
        calls: window.__monCalls.length,
        pending: window.__monQueue.length,
      };
    });

    const waitPending = serial => p.waitForFunction(
      s => s ? window.__monQueue.some(r => r.args?.serial === s) : window.__monQueue.length > 0,
      serial || null
    );
    const resolveUsage = async (serial, payload, oldest = false) => {
      await waitPending(serial);
      await p.evaluate(([s, data, old]) => window.__resolveUsage(s, data, old), [serial, payload, oldest]);
      await p.evaluate(() => new Promise(r => setTimeout(r, 0)));
    };
    const assertNums = (st, [cpu, mem, disk, fps]) => {
      assert.equal(parseFloat(st.mCpu), cpu);
      assert.equal(parseFloat(st.mMem), mem);
      assert.equal(parseFloat(st.mDisk), disk);
      assert.equal(parseFloat(st.mFps), fps);
      assert(!st.chart.includes('NaN'));
    };
    const assertZero = (v, label) => {
      assert.notEqual(v, '—', label + ' 为 0 时不应显示 —');
      assert.equal(parseFloat(v), 0, label + ' 应显示有效 0');
    };

    // 1. 正常正值渲染
    await p.evaluate(() => {
      if (!findInst('inst-a')) avds.push({name:'inst-a',kind:'remote'});
      openCtx(document.body, 'inst-a');
    });
    await p.locator('#ctxMenu [data-act="monitor"]').click();
    await resolveUsage('emulator-5554', {
      cpu_pct: 42, mem_gb: 2.5, disk_gb: 3.2, disk_total_gb: 8.0, fps: 58,
    });
    let st = await readMon();
    assert.equal(st.show, true);
    assert.match(st.sub, /inst-a/);
    assertNums(st, [42, 2.5, 3.2, 58]);

    // 2. 同一会话下一轮全量 null：不可用时 mCpu/mMem/mDisk/mFps 必须显示 —
    await resolveUsage('emulator-5554', {
      cpu_pct: null, mem_gb: null, disk_gb: null, disk_total_gb: null, fps: null,
    });
    st = await readMon();
    assert.deepEqual([st.mCpu, st.mMem, st.mDisk, st.mFps], ['—', '—', '—', '—']);
    assert.deepEqual([st.bCpu, st.bMem, st.bDisk, st.bFps], ['0%', '0%', '0%', '0%']);
    assert(!st.chart.includes('NaN'));

    // 3. 正常 0 有效（紧接在 — 之后验证，防止将 0 误判为空值）
    await p.evaluate(() => openMonitor('inst-b'));
    await resolveUsage('emulator-5556', {
      cpu_pct: 0, mem_gb: 0, disk_gb: 0, disk_total_gb: 8.0, fps: 0,
    });
    st = await readMon();
    assertZero(st.mCpu, 'mCpu');
    assertZero(st.mMem, 'mMem');
    assertZero(st.mDisk, 'mDisk');
    assertZero(st.mFps, 'mFps');

    // 4. 部分字段与 disk_total_gb 为 null：互不拖累且磁盘条不产生异常百分比
    await p.evaluate(() => openMonitor('inst-a'));
    await resolveUsage('emulator-5554', {
      cpu_pct: null, mem_gb: 1.5, disk_gb: null, disk_total_gb: null, fps: 45,
    });
    st = await readMon();
    assert.equal(st.mCpu, '—');
    assert.equal(parseFloat(st.mMem), 1.5);
    assert.equal(st.mDisk, '—');
    assert.equal(parseFloat(st.mFps), 45);

    await p.evaluate(() => openMonitor('inst-b'));
    await resolveUsage('emulator-5556', {
      cpu_pct: 20, mem_gb: 1.2, disk_gb: 2.4, disk_total_gb: null, fps: 30,
    });
    st = await readMon();
    assert.equal(parseFloat(st.mCpu), 20);
    assert.equal(parseFloat(st.mMem), 1.2);
    assert(st.mDisk === '—' || parseFloat(st.mDisk) === 2.4);
    assert.equal(st.bDisk, '0%');
    assert.equal(parseFloat(st.mFps), 30);

    // 未启动实例（running[name] 缺失）也应回退显示 —
    await p.evaluate(() => openMonitor('inst-offline'));
    await p.waitForFunction(() => {
      const v = id => {
        const el = document.getElementById(id).cloneNode(true);
        el.querySelectorAll('small').forEach(s => s.remove());
        return el.textContent.trim();
      };
      return ['mCpu', 'mMem', 'mDisk', 'mFps'].every(id => v(id) === '—');
    });

    // 5. 切换监控实例：忽略旧实例在途回包（新先旧后、旧先新后两种时序均需忽略）
    await p.evaluate(() => openMonitor('inst-a'));
    await waitPending('emulator-5554');
    await p.evaluate(() => openMonitor('inst-b'));
    await resolveUsage('emulator-5556', {
      cpu_pct: 18, mem_gb: 1.4, disk_gb: 2.1, disk_total_gb: 8.0, fps: 30,
    });
    st = await readMon();
    assert.match(st.sub, /inst-b/);
    assertNums(st, [18, 1.4, 2.1, 30]);
    await resolveUsage('emulator-5554', {
      cpu_pct: 93, mem_gb: 6.8, disk_gb: 7.4, disk_total_gb: 8.0, fps: 60,
    }, true);
    await p.waitForTimeout(50);
    st = await readMon();
    assertNums(st, [18, 1.4, 2.1, 30]);

    await p.evaluate(() => openMonitor('inst-a'));
    await waitPending('emulator-5554');
    await p.evaluate(() => openMonitor('inst-b'));
    await waitPending('emulator-5556');
    await resolveUsage('emulator-5554', {
      cpu_pct: 85, mem_gb: 5.9, disk_gb: 6.5, disk_total_gb: 8.0, fps: 59,
    }, true);
    await p.waitForTimeout(50);
    st = await readMon();
    assert.notEqual(parseFloat(st.mCpu), 85);
    await resolveUsage('emulator-5556', {
      cpu_pct: 24, mem_gb: 1.9, disk_gb: 2.8, disk_total_gb: 8.0, fps: 48,
    });
    st = await readMon();
    assertNums(st, [24, 1.9, 2.8, 48]);

    // 6. 停止监控后：在途回包不能刷新界面，且不再发起新轮询
    await waitPending('emulator-5556');
    await p.evaluate(() => stopMon());
    const snapAtStop = await readMon();
    await resolveUsage('emulator-5556', {
      cpu_pct: 99, mem_gb: 7.7, disk_gb: 7.9, disk_total_gb: 8.0, fps: 60,
    });
    await p.waitForTimeout(1150);
    st = await readMon();
    assert.deepEqual(
      [st.mCpu, st.mMem, st.mDisk, st.mFps, st.bCpu, st.bMem, st.bDisk, st.bFps],
      [snapAtStop.mCpu, snapAtStop.mMem, snapAtStop.mDisk, snapAtStop.mFps, snapAtStop.bCpu, snapAtStop.bMem, snapAtStop.bDisk, snapAtStop.bFps]
    );
    assert.notEqual(parseFloat(st.mCpu), 99);
    assert.equal(st.calls, snapAtStop.calls);
    assert.equal(st.pending, 0);

    assert.deepEqual(errors, []);
    console.log('占用监控空值占位、零值有效、实例切换防串包与停止禁刷新通过');
  } finally {
    await browser.close();
  }
})().catch(e => {
  console.error(e);
  process.exitCode = 1;
});
