const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
 const browser=await chromium.launch({channel:'chrome',headless:true});
 try{
  const p=await browser.newPage({locale:'zh-CN',viewport:{width:1280,height:850}});
  p.setDefaultTimeout(5000);
  const errors=[];
  p.on('pageerror',e=>errors.push(e.message));
  await p.addInitScript(()=>{
    window.plans=0;window.starts=0;window.job=null;
    window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
      if(cmd==='plugins_list')return {items:[{id:'com.qgenie.workshop',name:'应用工坊',enabled:true,capabilities:[]}]};
      if(cmd==='developer_status')return {ready:!!starts,missing:starts?[]:['jdk'],path:'D:/demo/developer'};
      if(cmd==='developer_plan'){
        plans++;
        return {items:starts?[]:[{name:'JDK 17',size:40000}],licenses:starts?[]:['SDK terms'],ticket:'fixture'};
      }
      if(cmd==='component_status')return job;
      if(cmd==='android_install'){
        if(args.id!=='developer'||args.accepted!=='fixture')throw Error('unexpected intent');
        starts++;
        job={busy:true,phase:'离线编译',component:'APK 开发环境',target:'developer',done:0};
        setTimeout(()=>{job.busy=false;job.phase='已完成';},350);
        return;
      }
      return [];
    }};
  });
  await p.goto(pathToFileURL('src/index.html').href);
  await p.click('#btnRoleUser');
  await p.evaluate(async()=>{
    await loadPlugins();
    agentInp.value='/ap';
    renderSlashPalette();
    if(slashShown.length!==1 || slashShown[0].cmd!=='/apk')throw Error('missing /apk');
    applySlash(0,false);
    if(agentInp.value!=='/apk ')throw Error('completion');
    agentInp.value='';
    const box=document.createElement('div');
    box.innerHTML=renderAgentMarkdown('[定位 APK](workspace://apk-a1/app-debug.apk)');
    if(box.querySelector('.md-file')?.dataset.filePath!=='workspace://apk-a1/app-debug.apk')throw Error('artifact link');
    if(!isModelDiagnostic('构建诊断'))throw Error('diagnostic classification');
  });
  await p.evaluate(()=>openSetWin('device'));
  assert.equal(await p.evaluate(()=>plans+starts),0);
  assert.equal(await p.locator('#paneDevice #devKit').count(),0);
  await p.evaluate(()=>openSetWin(workshopPane));
  await p.click('#paneWorkshop #devKit');
  await p.waitForSelector('#repoConfirm:visible');
  assert.equal(await p.innerText('#repoTitle'),'APK 开发环境');
  assert(await p.isDisabled('#repoApply'));
  await p.check('#repoAccept');
  await p.click('#repoApply');
  await p.waitForSelector('#repoTask:visible');
  await p.waitForFunction(()=>document.querySelector('#repoInfo').textContent.includes('验签通过'));
  await p.click('#repoClose');
  assert.match(await p.innerText('#devKitStatus'),/已就绪/);
  await p.click('#devKit');
  await p.waitForSelector('#repoConfirm:visible');
  assert(!await p.isVisible('#repoAcceptRow'));
  assert(await p.isEnabled('#repoApply'));
  await p.click('#repoBack');
  assert.equal(await p.evaluate(()=>starts),1);
  assert.deepEqual(errors,[]);
  console.log('开发环境按需准备、许可、进度、就绪和重复检查通过');
 }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
