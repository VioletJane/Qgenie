// 真实宿主、抽屉和插件 handler，仅替换设备与存储，无需连接手机。
const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const fs=require('node:fs'), assert=require('node:assert/strict');
const dir='src-tauri/templates/examples/adb-terminal/';
const manifest=JSON.parse(fs.readFileSync(dir+'manifest.json','utf8'));
const row={id:'com.qgenie.adb-terminal',name:'迷你 ADB 终端',enabled:true,has_runtime:true,
  dock_entry:manifest.surfaces.dock.entry,dock_anchor:manifest.surfaces.dock.anchor,...manifest.contributes};
(async()=>{
  const handlers={}, calls=[], store=new Map();
  let release;
  const ctx={
    handle:(name,fn)=>handlers[name]=fn,
    store:{get:async k=>store.get(k),set:async(k,v)=>store.set(k,v)},
    device:{shell:async(serial,cmd,root)=>{
      calls.push([serial,cmd,root]);
      if(cmd==='denied') throw Error('设备未授权');
      if(cmd==='slow') await new Promise(r=>{release=r});
      return {exit_code:cmd==='fail'?1:0,output:cmd==='large'?'x'.repeat(80000):serial+' <em>'+cmd+'</em>'};
    }}
  };
  const src=fs.readFileSync(dir+'index.mjs','utf8').replace(/^import .*$/m,'').replace('export default definePlugin','return definePlugin');
  await Function('definePlugin',src)(fn=>fn(ctx));
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1360,height:850}});
    p.setDefaultTimeout(5000);
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    await p.route('http://qgenieplug.localhost/**',route=>route.fulfill({path:dir+'dock.html'}));
    await p.exposeFunction('rpc',async({method,params})=>structuredClone(await handlers[method](params)));
    await p.addInitScript(()=>{
      if(top!==window)return;
      window.agentCalls=0;
      Object.defineProperty(navigator,'clipboard',{value:{writeText:async t=>window.copied=t}});
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='plugin_rt_call')return rpc(args);
        if(cmd==='agent_run')agentCalls++;
        if(cmd==='list_devices')return [{avd:'A',serial:'one',state:'device'},{avd:'B',serial:'two',state:'device'}];
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    await p.evaluate(row=>{
      selected='A';running.A='one';running.B='two';
      PLUG_DATA={items:[row]};
      renderPluginButtons([row]);
      window.switchTo=name=>{selected=name;pushStageToSurfaces();};
    },row);
    const toggle=p.locator('[data-btn-id="terminal"]');
    await toggle.click();
    const f=p.frameLocator('#surfDock iframe'), cmd=f.locator('#cmd'), out=f.locator('#out');
    const output=async text=>out.filter({hasText:text}).waitFor();
    const run=async text=>{await cmd.fill(text);await cmd.press('Enter');};
    await output('wm size');
    assert.equal(calls.length,0);
    const dock=p.locator('#surfDock'), head=dock.locator('.surf-dock-head');
    const drag=async(selector,dx,dy)=>{
      const r=await dock.locator(selector).boundingBox();
      const x=r.x+r.width/2, y=r.y+r.height/2;
      await p.mouse.move(x,y);await p.mouse.down();
      await p.mouse.move(x+dx,y+dy,{steps:6});await p.mouse.up();
    };
    const original=await dock.boundingBox();
    await drag('.dock-grip.nw',120,-50);
    const resized=await dock.boundingBox();
    assert(Math.abs(original.width-resized.width-120)<2 && Math.abs(resized.height-original.height-50)<2);
    await drag('.surf-dock-head',-70,-90);
    const moved=await dock.boundingBox();
    assert(Math.abs(resized.x-moved.x-70)<2 && Math.abs(resized.y-moved.y-90)<2);
    await toggle.click();await toggle.click();await output('wm size');
    assert.deepEqual(await dock.boundingBox(),moved);
    await drag('.dock-grip.se',20,20);
    assert((await dock.boundingBox()).width>moved.width);
    await head.dblclick();
    assert.deepEqual(await dock.boundingBox(),original);
    await run('wm size');
    await output('one <em>wm size</em>');
    assert.equal(await out.locator('em').count(),0);
    await f.locator('#star').click();
    await f.locator('#star[aria-pressed=true]').waitFor();
    await p.click('.dock-actions button:first-child');
    assert.equal(await p.evaluate(()=>window.copied),'one <em>wm size</em>');
    await p.evaluate(()=>agentInp.value='现有草稿');
    await p.click('.dock-actions button:last-child');
    assert.match(await p.inputValue('#cmdInput'),/^现有草稿[\s\S]*one <em>wm size/);
    assert.equal(await p.evaluate(()=>agentCalls),0);
    await run('slow');
    await f.locator('#status').filter({hasText:'执行中'}).waitFor();
    await p.evaluate(()=>switchTo('B'));
    await f.locator('#device').filter({hasText:'two'}).waitFor();
    await output('wm size');
    assert.equal(await cmd.inputValue(),'');
    assert.equal(await p.locator('.dock-actions').isVisible(),false);
    await run('fail');
    await output('two <em>fail');
    assert.match(await f.locator('#status').textContent(),/退出 1/);
    release();
    await p.waitForTimeout(80);
    assert.match(await out.textContent(),/^two/);
    await p.evaluate(()=>switchTo('A'));
    await output('one <em>slow');
    await cmd.press('ArrowUp');await cmd.press('ArrowUp');
    assert.equal(await cmd.inputValue(),'wm size');
    await run('denied');await output('设备未授权');
    await run('large');await output('已截断');
    await run('adb shell wm size');
    await f.locator('#msg').filter({hasText:'前缀'}).waitFor();
    await toggle.click();await toggle.click();
    await output('已截断');
    await f.locator('#clear').click();
    await output('wm size');
    await f.locator('#favorites').selectOption('wm size');
    assert.equal(await cmd.inputValue(),'wm size');
    assert.equal(calls.length,5);
    assert(calls.every(c=>!c[2]));
    assert.deepEqual([...store.keys()],['favorites']);
    await p.evaluate(()=>switchTo('offline'));
    await f.locator('#cmd:disabled').waitFor();
    assert.deepEqual(errors,[]);
    console.log('终端抽屉、单次执行、设备隔离、草稿、复制、拒绝、长输出、历史与收藏通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
