const {chromium} = require('playwright-core');
const {pathToFileURL} = require('node:url');
const assert = require('node:assert/strict');
const items = ['big-fat-fish','perf-hud','adb-terminal','apk-watch'].map(id => ({
  ...require('../src-tauri/templates/examples/'+id+'/manifest.json'), id, enabled:true,
  buttons:require('../src-tauri/templates/examples/'+id+'/manifest.json').contributes.buttons
}));
(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN'});
    const errors = [];
    p.on('pageerror',e=>errors.push(e.message));
    p.setDefaultTimeout(3000);
    await p.addInitScript(()=>{window.__TAURI_INTERNALS__={invoke:async()=>[]};});
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    await p.evaluate(items=>{
      PLUG_DATA={items};
      selected='remote-01'; running[selected]='mock'; scMode=true;
      updateStageHead();
      renderPluginButtons(items);
    },items);
    assert.equal(await p.textContent('#shState'),'');
    const fish = p.locator('#plugSlotStageHead [data-plug-id="big-fat-fish"]');
    await p.click('#shCustomize');
    await p.getByRole('checkbox',{name:'大肥鱼'}).uncheck();
    await p.locator('#headList .dev-cust-row').nth(1).getByTitle('前移').click();
    await p.keyboard.press('Escape');
    await p.evaluate(()=>{prefsCache=null;renderPluginButtons(PLUG_DATA.items);syncPluginButtonStates();});
    assert.equal(await fish.isVisible(),false);
    assert.equal(await p.locator('#plugSlotStageHead [data-plug-id="perf-hud"]').evaluate(b=>b.style.order),'0');
    await p.evaluate(()=>setDevMode(true,false));
    await p.click('#shCustomize');
    await p.check('#headDebug');
    assert(await p.isVisible('#shDbg'));
    await p.click('#headReset');
    assert(await fish.isVisible());
    assert(!await p.isVisible('#shDbg'));
    await p.mouse.click(4,400);
    assert(!await p.isVisible('#headCust'));
    await p.click('#btnDevBarCust');
    await p.locator('#devBarCustList').getByRole('checkbox',{name:'UI 检视'}).uncheck();
    assert(!await p.isVisible('#btnDevInspect'));
    assert(await fish.isVisible());
    assert.deepEqual(errors,[]);
    console.log('投屏上栏显隐、调序、持久化、调试入口、恢复默认与开发栏隔离通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
