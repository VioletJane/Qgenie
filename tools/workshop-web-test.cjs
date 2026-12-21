// 纯 HTTP 模拟 Linux WebUI 应用工坊显隐、列表与环境加载及成品卡操作裁剪，不触碰真实服务。
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const path = require('node:path');

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1180, height: 820 }, reducedMotion: 'reduce' });
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    page.setDefaultTimeout(5000);
    await page.addInitScript(() => {
      window.WebSocket = class {
        static OPEN = 1;
        static CONNECTING = 0;
        constructor() { this.readyState = 0; setTimeout(() => { this.readyState = 1; this.onopen?.(); }, 20); }
        close() { this.readyState = 3; this.onclose?.(); }
      };
    });

    const addr = '127.0.0.1:15555';
    let apkBuild = true, listCalls = 0, devStatusCalls = 0, pickCalls = 0;
    await page.route('**/*', route => {
      const file = new URL(route.request().url()).pathname;
      if (file === '/api/auth/status') return route.fulfill({ json: { needAuth: true, authenticated: true } });
      if (file.startsWith('/api/invoke/')) {
        const cmd = file.split('/').pop();
        if (cmd === 'workshop_list') listCalls++;
        if (cmd === 'developer_status') devStatusCalls++;
        if (cmd === 'pick_folder') pickCalls++;
        const data = {
          env_info: { ok: true, standalone: true, apkBuild, redroidSlots: [1] },
          list_avds: [{ kind: 'remote', name: 'Android', addr, width: 720, height: 1280, api: 31 }],
          list_devices: [{ serial: addr, state: 'device', avd: 'Android', kind: 'remote' }],
          plugins_list: { items: [{ id: 'com.qgenie.workshop', enabled: true, official: true, name: '应用工坊', version: '1.6.0', capabilities: [] }] },
          developer_status: { ready: true, missing: [], path: '/var/lib/qgenie/developer' },
          workshop_list: [{
            id: 'aa11', label: '番茄时钟', package: 'dev.qgenie.aaa11',
            modified: 1765959105000, bytes: 8367000, editable: true, log: true,
            version: { code: 1, name: '1.0', sha256: 'a'.repeat(64), build: 'aa11', permissions: [] },
          }],
          agent_statuses: [], agent_state: { turns: [], steps: [] },
        };
        return route.fulfill({ json: { ok: true, data: data[cmd] ?? null } });
      }
      if (['/', '/style.css', '/main.js', '/logo.png'].includes(file))
        return route.fulfill({ path: path.resolve('src', file === '/' ? 'index.html' : file.slice(1)) });
      return route.fulfill({ status: 404 });
    });

    await page.goto('http://localhost:18765');
    await page.waitForFunction(() => ENV_INFO?.apkBuild === true && !!PLUG_DATA?.items && webEventWs?.readyState === 1);
    await page.click('#btnRoleDev');
    await page.evaluate(async () => { openSetWin('plugins'); await loadPlugins(); });

    const navItem = page.locator('#plugSetNavList [data-p="plug:com.qgenie.workshop"]');
    assert.equal(await navItem.isVisible(), true);
    await navItem.click();
    assert.equal(await page.isVisible('#paneWorkshop'), true);

    const card = page.locator('#workshopList article').first();
    await card.waitFor();
    for (let i = 0; i < 50 && devStatusCalls < 1; i++) await page.waitForTimeout(20);
    assert.ok(listCalls >= 1 && devStatusCalls >= 1);
    assert.match(await page.innerText('#workshopCount'), /1 个应用/);

    await card.getByRole('button', { name: '更多操作', exact: true }).click();
    assert.equal(await card.getByRole('button', { name: '下载 APK', exact: true }).isVisible(), true);
    const delivery = card.locator('footer').getByText('工程与发布', { exact: true });
    assert.equal(await delivery.isVisible(), true);
    await delivery.click();
    assert.doesNotMatch(await card.innerText(), /打开已安装应用|构建日志|选择目录|定位 APK/);
    await card.locator('.work-delivery select').selectOption('reuse');
    assert.equal(await card.locator('.work-delivery input').isVisible(), true);
    assert.doesNotMatch(await card.innerText(), /打开已安装应用|构建日志|选择目录|定位 APK/);
    assert.equal(pickCalls, 0);

    apkBuild = false;
    await page.reload();
    await page.waitForFunction(() => ENV_INFO?.apkBuild === false && !!PLUG_DATA?.items);
    await page.evaluate(async () => { openSetWin('plugins'); await loadPlugins(); });
    assert.equal(await navItem.count(), 0);
    await page.evaluate(() => openWorkshop());
    assert.equal(await page.isVisible('#paneWorkshop'), false);

    assert.deepEqual(errors, []);
    console.log('Linux WebUI 应用工坊显隐、列表与环境加载及成品卡操作通过');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
