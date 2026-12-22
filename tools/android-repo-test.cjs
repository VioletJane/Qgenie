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
    window.onlineReads=0;
    window.job=null;
    const one={id:'android-36/default/x86_64',tag:'default',api:'36',abi:'x86_64',name:'AOSP · API 36',size:100,path:'images/36'};
    const two={...one,id:'android-35/default/x86_64',api:'35',name:'AOSP · API 35'};
    const tools=[{id:'platform-tools',name:'ADB 工具',size:20},{id:'emulator',name:'模拟器引擎',size:50}];
    let images=[two];
    window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
      if(cmd==='env_info')return {ok:true};
      if(cmd==='probe_env')return {mem_gb:16,images:[],image_options:images,image_count:images.length,cpu_cores:8,avd_count:0};
      if(cmd==='android_local')return {items:images,usage:{[one.id]:[],[two.id]:['test']},adb:!!job,engine:!!job};
      if(cmd==='android_online'){onlineReads++;return {items:[one,two,...tools],errors:[]}}
      if(cmd==='android_plan')return {items:[...tools,one],licenses:['SDK test license'],ticket:'approval'};
      if(cmd==='android_install'){
        if(args.accepted!=='approval')throw 'missing consent';
        job={target:one.id,component:one.name,phase:'下载中',done:5,total:10,busy:true};
        setTimeout(()=>{images.push(one);job.busy=false;job.phase='已完成';job.message=''},350);
        return;
      }
      if(cmd==='component_status')return job;
      if(cmd==='android_remove'){images=images.filter(i=>i.id!==args.id);return}
      return [];
    }};
  });
  await p.goto(pathToFileURL('src/index.html').href);
  await p.click('#btnRoleUser');
  await p.waitForTimeout(300);
  await p.evaluate(()=>openSetWin('device'));
  await p.click('#androidManage');
  await p.waitForSelector('#repoInstalled .repo-item');
  assert.equal(await p.evaluate(()=>onlineReads),0);
  assert.equal(await p.locator('#repoInstalled button').count(),0);
  await p.click('#repoClose');
  await p.evaluate(()=>{closeSetWin();openConfig('new')});
  await p.click('#imgOnline');
  await p.locator('#repoRemote button').first().click();
  assert.match(await p.innerText('#repoDescription'),/ADB 工具.*模拟器引擎.*AOSP/s);
  assert(await p.isDisabled('#repoApply'));
  await p.check('#repoAccept');
  await p.click('#repoApply');
  await p.waitForSelector('#repoTask:visible');
  await p.waitForSelector('#repoInstalled button');
  await p.click('#repoClose');
  assert.equal(await p.inputValue('#imgSelect'),'android-36/default/x86_64');
  await p.click('#imgOnline');
  await p.click('#repoInstalled button');
  assert.match(await p.textContent('#repoDescription'),/永久删除/);
  await p.click('#repoApply');
  await p.waitForFunction(()=>document.querySelector('#repoInfo').textContent==='镜像已删除');
  assert.equal(await p.locator('#repoInstalled button').count(),0);
  assert.deepEqual(errors,[]);
  console.log('本地列表、在线加载、依赖确认、许可、进度、自动选中、删除和引用保护通过');
 }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
