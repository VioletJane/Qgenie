const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1440,height:900},reducedMotion:'reduce'});
    p.setDefaultTimeout(4000);
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    await p.addInitScript(()=>{window.__TAURI_INTERNALS__={invoke:async()=>[]};});
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(450);
    const width=sel=>p.locator(sel).evaluate(e=>Math.round(e.getBoundingClientRect().width));
    assert.equal(await width('#appNav'),52);
    assert.equal(await width('#agentPanel'),461);
    for(const id of ['model','plugins','device','general']){
      await p.click('#appNav [data-page="'+id+'"]');
      assert.equal(await p.getAttribute('#setWin .set-item.on','data-p'),id);
      assert.equal(await p.getAttribute('#appNav [aria-current]','data-page'),id);
      if(id==='device')assert.ok(await p.evaluate(()=>{
        const r=$('androidEntry').getBoundingClientRect(),b=$('setBody').getBoundingClientRect();
        return r.top>=b.top&&r.bottom<=b.bottom;
      }));
      await p.evaluate(()=>closeSetWin());
    }
    await p.click('[data-page="model"]');
    await p.click('[data-prov="deepseek"]');
    await p.fill('#inpModel','test-draft');
    await p.click('[data-page="general"]');
    await p.click('[data-p="appearance"]');
    await p.click('[data-page="model"]');
    assert.equal(await p.inputValue('#inpModel'),'test-draft');
    await p.click('[data-page="general"]');
    assert.equal(await p.isVisible('#paneAppearance'),true);
    await p.click('[data-page="work"]');
    assert.equal(await p.isVisible('#setWin'),false);
    await p.click('#instancePanelToggle');
    assert.equal(await width('#instancePanel'),0);
    await p.click('#appNav [data-page="work"]');
    assert.equal(await width('#instancePanel'),230);
    const split=await p.locator('#splitR').boundingBox();
    await p.mouse.move(split.x+3,300);
    await p.mouse.down();
    await p.mouse.move(split.x-77,300,{steps:4});
    await p.mouse.up();
    assert.equal(await width('#agentPanel'),541);
    await p.click('#agentPanelToggle');
    assert.equal(await width('#splitR'),0);
    await p.click('#appNavToggle');
    await p.reload();
    await p.waitForFunction(()=>document.getElementById('appNav')?.hidden);
    assert.equal(await width('#agentPanel'),0);
    await p.click('#appNavToggle');
    await p.click('#agentPanelToggle');
    assert.equal(await width('#agentPanel'),541);
    const resize=width=>p.setViewportSize({width,height:800});
    await resize(1080);
    assert.ok(await width('main.stage')>=320);
    await resize(1440);
    assert.equal(await width('#agentPanel'),541);
    await p.dblclick('#splitR');
    assert.equal(await width('#agentPanel'),461);
    await resize(620);
    await p.waitForFunction(()=>$('agentPanel').hidden&&$('instancePanel').hidden);
    await p.click('#instancePanelToggle');
    await p.click('#agentPanelToggle');
    assert.equal(await width('#instancePanel'),0);
    await resize(1366);
    await p.waitForFunction(()=>!$('instancePanel').hidden);
    assert.equal(await width('#agentPanel'),437);
    // 无设备与离线时仅转交原有入口。用替身验证，不启动真实设备。
    await p.evaluate(()=>{
      window.invoked=[];
      openConfig=mode=>invoked.push(mode);
      start=name=>invoked.push(name);
      attach=name=>invoked.push('cast:'+name);
      avds=[]; selected=null; render();
    });
    await p.click('#stageAction');
    await p.evaluate(()=>{
      avds=[{name:'Local',width:1080,height:2400},{name:'Remote',kind:'remote',addr:'mock'}];
      togglePanel('instancePanel'); render();
    });
    await p.click('#stageAction');
    assert.ok(await p.isVisible('#inpSearch'));
    for(const [name,label] of [['Local','启动实例'],['Remote','连接设备']]){
      await p.evaluate(n=>{selected=n;render()},name);
      assert.equal(await p.textContent('#stageAction'),label);
      await p.click('#stageAction');
    }
    await p.evaluate(()=>{running[selected]='mock';scMode=false;updateStageHead()});
    await p.click('#stageAction');
    assert.deepEqual(await p.evaluate(()=>invoked),['new','Local','Remote','cast:Remote']);
    await p.evaluate(()=>{scMode=true;updateStageHead()});
    assert.ok(!await p.isVisible('#stageAction'));
    assert.deepEqual(errors,[]);
    console.log('全局导航、资源直达、三栏拖动与复位、折叠持久化、窄屏互斥通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
