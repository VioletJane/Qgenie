const {chromium}=require('playwright-core');
const assert=require('node:assert/strict');
const {pathToFileURL}=require('node:url');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const page=await browser.newPage({locale:'zh-CN',viewport:{width:1240,height:840}});
    page.setDefaultTimeout(4000);
    const errors=[];
    page.on('pageerror',e=>errors.push(e.message));
    await page.addInitScript(()=>{
      window.reads=0;
      window.state=null;
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='component_status'){reads++;return state;}
        if(cmd==='component_start'){
          if(!args.package.sha256)throw '缺少校验值';
          window.item=args.package;
          state={busy:true,phase:'下载中',done:125,total:500};
          return;
        }
        if(cmd==='component_stop'){state={busy:false,phase:args.cancel?'已取消':'已暂停'};return;}
        if(cmd==='open_path'){window.opened=args.path;return;}
        return [];
      }};
    });
    await page.goto(pathToFileURL('src/index.html').href);
    await page.click('#btnRoleUser');
    await page.evaluate(()=>openSetWin('device'));
    await page.click('#componentDownload summary');
    await page.click('#componentStart');
    assert.match(await page.textContent('#componentMessage'),/缺少校验/);
    await page.fill('#componentUrl','https://example.com/test.zip');
    await page.fill('#componentHash','a'.repeat(64));
    await page.check('#componentZip');
    await page.click('#componentStart');
    await page.waitForSelector('#componentProgress:visible');
    assert.equal(await page.evaluate(()=>item.unzip),true);
    assert.equal(await page.evaluate(()=>document.querySelector('#componentProgress').position),0.25);
    await page.click('#componentPause');
    assert.equal(await page.textContent('#componentStart'),'继续下载');
    await page.click('#componentStart');
    await page.click('#componentCancel');
    assert.equal(await page.textContent('#componentSummary'),'已取消');
    await page.click('#componentStart');
    await page.evaluate(()=>closeSetWin());
    const reads=await page.evaluate(()=>window.reads);
    await page.waitForTimeout(650);
    assert.equal(await page.evaluate(()=>window.reads),reads);
    await page.evaluate(()=>{state={busy:false,phase:'已完成',output:'D:/cache/downloads/example/files'};openSetWin('device')});
    await page.click('#componentOpen');
    assert.equal(await page.evaluate(()=>window.opened),'D:/cache/downloads/example/files');
    assert.deepEqual(errors,[]);
    console.log('组件下载表单、进度、暂停、恢复、取消、关窗停止轮询及打开位置通过');
  } finally {await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
