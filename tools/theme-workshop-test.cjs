const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1240,height:810}});
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    p.setDefaultTimeout(4000);
    await p.route('http://qgenieplug.localhost/**',route=>route.fulfill({path:'src-tauri/templates/examples/theme/theme.html',contentType:'text/html'}));
    await p.addInitScript(()=>{
      if(self!==top)return;
      window.row={id:'com.qgenie.themes',author:'Plinth',name:'主题工坊',description:'预设配色',enabled:true,official:true,
        reviewed:true,version:'1.1.0',panel_entry:'theme.html',capabilities:['host.theme'],approved_caps:['host.theme'],
        data_bytes:512,issues:[{kind:'call',title:'最近一次能力调用失败',summary:'device_failed'}]};
      localStorage.setItem('qgenie.themepack',JSON.stringify({plugin:'com.plinth.themes',name:'青苔微风',light:{'--agent':'#345678'},dark:{'--agent':'#abcdef'},modes:['light','dark']}));
      window.reads=0;
      window.__TAURI_INTERNALS__={invoke:async(cmd)=>{
        if(cmd==='capabilities_get')return {capabilities:[{id:'host.theme',title:'更改应用外观',tier:'host'}]};
        if(cmd==='plugins_list')return {items:[row]};
        if(cmd==='plugin_calls'){reads++;return {calls:[{at:Date.now(),method:'theme.apply',cap:'host.theme',ok:false,code:'device_failed'}]};}
        if(cmd==='plugin_config'||cmd==='plugin_activity_list')return null;
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    await p.evaluate(async()=>{await loadPlugins();openSetWin('plugins');});
    const row=p.locator('#plugList .plug-row');
    assert.equal(await row.locator('.s-sub').textContent(),'预设配色 · 作者 Qgenie');
    assert.equal(await row.locator('.plug-official-tag').textContent(),'官方');
    assert.equal(await row.locator('.plug-issue').count(),0);
    await p.evaluate(()=>openDetail(row.id));
    assert.equal(await p.evaluate(()=>reads),0);
    assert(!/形态|宿主注册|device_failed|清单|进程/.test(await p.innerText('#detBody')));
    await p.click('.det-history summary');
    await p.waitForSelector('.det-table .bad');
    assert.equal(await p.evaluate(()=>reads),1);
    if(process.env.THEME_SHOTS){
      await p.click('.det-history summary');
      await p.locator('#detWin').screenshot({path:process.env.THEME_SHOTS+'/details.png'});
    }
    await p.evaluate(()=>{closeDetail();closeSetWin();applyTheme('light');openPlugin(row.id);});
    const f=p.frameLocator('#plugFrame');
    const input=f.locator('[data-token="--agent"]');
    await f.locator('#apply:enabled').waitFor();
    assert.equal(await input.inputValue(),'#345678');
    assert.equal(await f.locator('.preset.on .p-name').textContent(),'青苔微风');
    assert.equal(await f.locator('html').getAttribute('data-theme'),'light');
    for(const preset of await f.locator('.preset').all()){
      await preset.click();
      await f.locator('#apply').click();
      await f.locator('#apply:enabled').waitFor();
      assert.equal(await f.locator('#msg').getAttribute('class'),'msg ok');
    }
    await f.locator('[data-val="soft"]').click();
    await f.locator('[data-val="snappy"]').click();
    await input.fill('#324f61');
    await f.locator('#apply').click();
    await f.locator('#apply:enabled').waitFor();
    const frame=p.frames().find(x=>x.url().endsWith('/theme.html'));
    await Promise.all([frame.waitForURL('about:blank'),p.evaluate(()=>closePlugin())]);
    await p.evaluate(()=>openPlugin(row.id));
    await f.locator('#apply:enabled').waitFor();
    assert.equal(await input.inputValue(),'#324f61');
    assert.equal(await f.locator('#radiusSeg .on').getAttribute('data-val'),'soft');
    assert.equal(await f.locator('#fxSeg .on').getAttribute('data-val'),'snappy');
    if(process.env.THEME_SHOTS)await p.locator('#plugWin').screenshot({path:process.env.THEME_SHOTS+'/theme.png'});
    await p.evaluate(()=>applyTheme('dark'));
    await f.locator('html[data-theme="dark"]').waitFor();
    await f.locator('#reset').click();
    await f.locator('#reset:enabled').waitFor();
    assert.equal(await p.evaluate(()=>themePack),null);
    assert.equal(await f.locator('#radiusSeg .on').getAttribute('data-val'),'normal');
    assert.deepEqual(errors,[]);
    console.log('官方标识、列表精简、调用记录按需加载、旧主题迁移、五套预设、明暗同步、微调回填与重置通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
