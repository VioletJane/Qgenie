const {chromium}=require('playwright-core');
const assert=require('node:assert/strict');
const path=require('node:path');

(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const page=await browser.newPage({viewport:{width:800,height:740},reducedMotion:'reduce'});
    page.setDefaultTimeout(5500);
    const errors=[],calls=[];
    page.on('pageerror',e=>errors.push(e.message));
    await page.addInitScript(()=>{window.WebSocket=class {constructor(){this.readyState=1;} close(){}};});
    let configured=false, installed=false, accept=false;
    await page.route('**/*',route=>{
      const req=route.request(),file=new URL(req.url()).pathname;
      if(file==='/api/auth/status')return route.fulfill({json:{needAuth:true,authenticated:true}});
      if(file.startsWith('/api/invoke/')){
        const cmd=file.split('/').pop(),args=req.postDataJSON();
        let data=({env_info:{standalone:true,ok:true,updateConfigured:configured,version:installed?'1.0.0-beta.1':'0.1.0',hostPlatform:'linux'},plugins_list:{items:[]},list_avds:[],list_devices:[],agent_statuses:[],agent_state:{steps:[],turns:[]}})[cmd];
        if(cmd.startsWith('software_')){
          assert.equal(req.headers()['x-qgenie-update'],'1');
          calls.push({cmd,...args});
          if(cmd==='software_update' && accept) {
            installed=true;
            return route.fulfill({json:{ok:true}});
          }
          if(cmd==='software_update')return route.fulfill({json:{ok:false,error:'签名校验失败'}});
          data={configured,supported:true,version:'1.0.0-beta.1',available:args.preview};
        }
        return route.fulfill({json:{ok:true,data:data??null}});
      }
      if(['/','/style.css','/main.js','/logo.png'].includes(file))return route.fulfill({path:path.resolve('src',file==='/'?'index.html':file.slice(1))});
      return route.fulfill({status:404});
    });
    async function show(){
      await page.goto('http://localhost:18765');
      await page.waitForFunction(()=>!!ENV_INFO);
      if(!configured) await page.click('#btnRoleDev');
      await page.evaluate(()=>openSetWin('about'));
    }
    const note=text=>page.waitForFunction(t=>document.getElementById('updateNote').textContent.includes(t),text);
    await show();
    await note('未配置');
    assert(!await page.isVisible('#updateCheck'));
    assert.equal(calls.length,0);
    configured=true;
    await show();
    await note('最新');
    await page.click('#updateCheck');
    await page.waitForFunction(()=>!document.getElementById('updateCheck').disabled);
    assert(calls.at(-1).force);
    await page.selectOption('#updateChannel','preview');
    await note('beta');
    if(process.env.QG_UPDATE_PREVIEW) await page.locator('#paneAbout').screenshot({path:process.env.QG_UPDATE_PREVIEW});
    await page.click('#updateCheck');
    assert.equal(calls.filter(x=>x.cmd==='software_update').length,0);
    page.once('dialog',d=>d.accept());
    await page.click('#updateCheck');
    await note('签名校验失败');
    assert.deepEqual(calls.at(-1),{cmd:'software_update',version:'1.0.0-beta.1',preview:true});
    accept=true;
    await page.click('#updateCheck');
    await note('beta');
    page.once('dialog',d=>d.accept());
    const reload=page.waitForEvent('load',{timeout:9000});
    await page.click('#updateCheck');
    await reload;
    assert(installed);
    assert.equal(calls.filter(x=>x.cmd==='software_update').length,2);
    await page.evaluate(()=>localStorage.removeItem('updateChannel'));
    await show();
    assert.equal(await page.inputValue('#updateChannel'),'preview');
    await page.evaluate(()=>localStorage.setItem('updateChannel','stable'));
    await show();
    assert.equal(await page.inputValue('#updateChannel'),'stable');
    assert.deepEqual(errors,[]);
    console.log('update: blank repository, manual refresh, channel, approval, failure and reconnect OK');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
