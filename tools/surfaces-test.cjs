const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1280,height:820},reducedMotion:'reduce'});
    p.setDefaultTimeout(3500);
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    await p.addInitScript(()=>{
      window.__TAURI_INTERNALS__={invoke:async cmd=>cmd==='probe_env'?
        {mem_gb:16,images:[],image_options:[],image_count:0,cpu_cores:8,avd_count:0}:[]};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    const fits=selector=>p.waitForFunction(sel=>{
      const e=document.querySelector(sel),r=e.getBoundingClientRect();
      return r.width>0 && r.left>=7 && r.top>=7 && r.right<=innerWidth-7 && r.bottom<=innerHeight-7;
    },selector);
    await p.click('#btnNew');
    const head=await p.locator('#cfgHead').boundingBox();
    await p.mouse.move(head.x+90,head.y+15);
    await p.mouse.down();
    await p.mouse.move(1279,819);
    await p.mouse.up();
    await fits('#cfgWin');
    await p.setViewportSize({width:490,height:475});
    await fits('#cfgWin');
    await p.click('[data-kind="remote"]');
    await fits('#cfgWin');
    await p.click('[data-kind="local"]');
    await fits('#cfgWin');
    assert.ok(await p.locator('#cfgWin .mw-body').evaluate(el=>el.scrollWidth<=el.clientWidth));
    await p.keyboard.press('Escape');
    assert.ok(!await p.isVisible('#cfgWin'));
    await p.evaluate(()=>{
      document.documentElement.style.setProperty('--r-card','6px');
      document.documentElement.style.setProperty('--panel','#293345');
      selected='Demo';avds=[{name:selected,width:1080,height:2400}];
      openScreenCtx(innerWidth,innerHeight);
    });
    await fits('#screenCtx');
    assert.equal(await p.locator('#screenCtx').evaluate(e=>getComputedStyle(e).borderRadius),'6px');
    assert.equal(await p.locator('#screenCtx').evaluate(e=>getComputedStyle(e).animationName),'none');
    await p.keyboard.press('ArrowDown');
    assert.equal(await p.evaluate(()=>document.activeElement.dataset.act),'settings');
    await p.keyboard.press('End');
    assert.equal(await p.evaluate(()=>document.activeElement.dataset.act),'detach');
    await p.keyboard.press('Escape');
    assert.ok(!await p.isVisible('#screenCtx'));
    await p.click('#agentPanelToggle');
    await p.click('#btnModel');
    await fits('#popModel');
    await p.keyboard.press('Escape');
    assert.ok(await p.evaluate(()=>document.activeElement===$('btnModel')));
    assert.deepEqual(errors,[]);
    console.log('浮窗拖动与缩放、表单切换、窄屏、主题、减弱动画及键盘菜单通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
