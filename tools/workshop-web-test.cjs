// 纯 HTTP 模拟 Linux WebUI 应用工坊显隐、列表与环境加载及成品卡操作断言，不触碰真实服务或设备。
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
    let apkBuild = true, testWorkshop = false, listCalls = 0, devStatusCalls = 0;
    const invoked = [], prepared = [];
    await page.route('**/*', route => {
      const file = new URL(route.request().url()).pathname;
      if (file === '/api/auth/status') return route.fulfill({ json: { needAuth: true, authenticated: true } });
      if (file.startsWith('/api/invoke/')) {
        const cmd = file.split('/').pop();
        invoked.push(cmd);
        if(cmd==='workshop_prepare'){
          const {id,mode}=route.request().postDataJSON();
          prepared.push([id,mode]);
          return route.fulfill({json:{ok:true,data:{ticket:'mock'}}});
        }
        if(cmd==='workshop_file')return route.fulfill({body:'test',headers:{'Content-Disposition':'attachment; filename="test.apk"'}});
        if(cmd==='plugin_rt_call'&&route.request().postDataJSON().method==='qa.markdown')
          return route.fulfill({json:{ok:true,data:'# QA'}});
        if (cmd === 'workshop_list') listCalls++;
        if (cmd === 'developer_status') devStatusCalls++;
        const data = {
          env_info: { ok: true, standalone: true, apkBuild, redroidSlots: [1] },
          list_avds: [{ kind: 'remote', name: 'Android', addr, width: 720, height: 1280, api: 31 }],
          list_devices: [{ serial: addr, state: 'device', avd: 'Android', kind: 'remote' }],
          plugins_list: {
            items: [
              { id: 'com.qgenie.workshop', enabled: true, reviewed: true, official: true, name: '应用工坊', version: '1.6.0', capabilities: [], pending_caps: [], issues: [] },
              { id: 'com.qgenie.test-workshop', enabled: testWorkshop, reviewed: true, official: true, name: '测试工坊', version: '0.7.0', capabilities: [], pending_caps: [], issues: [] },
            ],
          },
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
    const btn = name => card.getByRole('button', { name, exact: true });
    await card.waitFor();
    for (let i = 0; i < 50 && devStatusCalls < 1; i++) await page.waitForTimeout(20);
    assert.ok(listCalls >= 1 && devStatusCalls >= 1);
    assert.match(await page.innerText('#workshopCount'), /1 个应用/);

    await btn('更多操作').click();
    for (const name of ['下载 APK', '工程与发布', '安装到实例', '打开已安装应用', '设备验收']) {
      assert.equal(await btn(name).isVisible(), true, name);
    }
    assert.equal(await btn('交给测试工坊').isVisible(), false);
    await btn('工程与发布').click();
    assert.doesNotMatch(await card.innerText(), /构建日志|选择目录|定位 APK|源码工程/);
    await card.locator('.work-delivery select').selectOption('reuse');
    assert.equal(await card.locator('.work-delivery input').isVisible(), true);
    assert.doesNotMatch(await card.innerText(), /构建日志|选择目录|定位 APK|源码工程/);

    testWorkshop = true;
    await page.evaluate(async () => { await loadPlugins(); await refreshWorkshop(); });
    await card.waitFor();
    await btn('更多操作').click();
    assert.equal(await btn('交给测试工坊').isVisible(), true);

    const sideEffects = invoked.filter(c =>
      ['workshop_install', 'workshop_open', 'workshop_check', 'workshop_export', 'workshop_deliver', 'workshop_discard', 'agent_run', 'agent_workspace', 'pick_folder', 'open_path'].includes(c)
    );
    assert.deepEqual(sideEffects, []);

    await page.evaluate(()=>{
      const box=document.createElement('div');
      box.innerHTML=renderAgentMarkdown('[旧版](file:///srv/data/agent/work/apk-aa11/app-debug.apk) [源码](workspace://apk-aa11) [不可用](file:///etc/passwd)');
      if(box.querySelectorAll('.md-file').length!==2||box.innerHTML.includes('/srv/')||box.innerHTML.includes('/etc/'))throw Error('unexpected host path');
      appendArtifacts(box,[{plugin:'com.qgenie.test-workshop',id:'T-123456789abc',label:'报告',kind:'report',action:'settings',status:'ready'}],false);
      box.id='delivery-test';
      document.getElementById('agentFlow').append(box);
    });
    for(const text of ['下载 APK','下载源码','下载报告']){
      const pending=page.waitForEvent('download');
      await page.locator('#delivery-test').getByText(text,{exact:true}).evaluate(el=>el.click());
      const file=await pending;
      assert.equal(file.suggestedFilename(),text==='下载报告'?'QA-T-123456789abc.md':'test.apk');
    }
    await page.evaluate(()=>{
      const box=document.getElementById('delivery-test');
      box.replaceChildren();
      appendArtifacts(box,[{plugin:'com.qgenie.workshop',id:'aa11',label:'应用',kind:'app',action:'open',status:'ready'}],false);
    });
    const apk=page.waitForEvent('download');
    await page.locator('#delivery-test').getByText('下载 APK',{exact:true}).evaluate(el=>el.click());
    await apk;
    assert.deepEqual(prepared,[['aa11','debug'],['aa11','source'],['aa11','debug']]);
    assert.ok(!invoked.includes('open_path'));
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
