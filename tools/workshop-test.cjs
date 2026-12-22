const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
 const browser=await chromium.launch({channel:'chrome',headless:true});
 try{
  const p=await browser.newPage({locale:'zh-CN',viewport:{width:1200,height:840}});
  p.setDefaultTimeout(4500);
  const errors=[];
  p.on('pageerror',err=>errors.push(err.message));
  await p.addInitScript(()=>{
   window.actions=[];window.enabled=true;window.reads=0;window.demoSerial='emulator-5554';
   window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
    if(cmd==='list_devices')return [{avd:'demo',serial:window.demoSerial,state:'device'}];
    if(cmd==='plugins_list')return {items:[{id:'com.qgenie.workshop',enabled,official:true,name:'应用工坊',version:'1.6.0',capabilities:[]}]};
    if(cmd==='workshop_list'){
      reads++;
      const app={label:'番茄时钟',package:'dev.qgenie.aaa11',modified:1765959105000,bytes:8367000,editable:true,
       icon:{path:'M10 1h4v2h-4zM17 5l2-2 2 2-2 2zM12 4a9 9 0 1 1 0 18a9 9 0 1 1 0-18M12 6a7 7 0 1 0 0 14a7 7 0 1 0 0-14M11 8h2v5l3 2-1 2-4-3z',fg:'#fff',bg:'#D85446'}};
      return [{...app,id:'aa11',assets:{'assets/data/words.csv':{bytes:1024,sha256:'a'.repeat(64)}}},{...app,id:'aa12',modified:1765600105000},
       {...app,id:'bb21',label:'随手记账',package:'dev.qgenie.abb21',icon:{path:'M3 5L17 2v3H3zM2 6h20v4h-8v7h8v3H2zM16 12h6v3h-6z',fg:'#fff',bg:'#268977'}},
       {id:'draft-abc-1',modified:1765959105000,label:'时钟草稿',draft:{request:'修改 <img> 颜色',files:['Timer.kt']}}];
    }
    if(cmd==='workshop_memory')return {version:{summary:'修复暂停后计时问题'},devices:['安装及启动通过，功能未测']};
    if(cmd==='pick_folder')return 'D:/example';
    if(['workshop_install','workshop_check','workshop_export','workshop_discard','open_path','agent_workspace','agent_run'].includes(cmd)){actions.push({cmd,...args});return 'ok'}
    return [];
   }};
  });
  await p.goto(pathToFileURL('src/index.html').href);
  await p.click('#btnRoleUser');await p.waitForTimeout(450);
  await p.evaluate(async()=>{selected='demo';running.demo='emulator-5554';devices=[{avd:'demo',serial:running.demo,state:'device'}];await loadPlugins();openSetWin('plugins');paintWorkspace({plugin:WORKSHOP_ID,id:'aa12'});});
  assert.equal(await p.locator('#btnWorkshop,#workshopForm,dialog#workshop').count(),0);
  assert.equal(await p.locator('#workspaceTag').isVisible(),false);
  assert.equal(await p.evaluate(()=>reads),0);
  const pin=p.locator('#navPins [data-plugin="com.qgenie.workshop"]');
  assert.equal(await pin.count(),0);
  await p.click('#plugList .plug-row',{button:'right'});
  await p.click('#pluginCtx button');
  await pin.click();
  assert.equal(await pin.getAttribute('aria-current'),'page');
  assert.equal(await p.textContent('#pinCurrent'),'取消固定');
  await p.click('#pinCurrent');
  assert.equal(await pin.count(),0);
  await p.click('#pinCurrent');
  await p.click('#setClose');
  await p.evaluate(()=>loadPlugins());
  await pin.click();
  const list=p.locator('#workshopList'),card=list.locator('article').first(),btn=text=>card.getByRole('button',{name:text,exact:true});
  await card.waitFor();
  assert.equal(await list.locator('article').count(),2);
  assert.match(await p.innerText('#workshopCount'),/2 个应用 · 3 个版本 · 1 份草稿/);
  assert.doesNotMatch(await list.innerText(),/关联|新建|继续修改/);
  for(const theme of ['light','dark']){
    await p.evaluate(t=>document.documentElement.dataset.theme=t,theme);
    await p.waitForTimeout(300);
    if(process.env.QG_SHOTS)await p.locator('#setWin').screenshot({path:process.env.QG_SHOTS+'/library-'+theme+'.png'});
  }
  await btn('更多操作').click();await btn('资源清单').click();
  await card.locator('.work-assets summary').click();
  assert.match(await card.innerText(),/words\.csv/);
  assert.match(await card.innerText(),/SHA-256 a{64}/);
  if(process.env.QG_SHOTS)await card.screenshot({path:process.env.QG_SHOTS+'/resources.png'});
  await card.locator('select').selectOption('1');
  assert.equal(await card.locator('.work-assets').count(),0);
  assert.equal(await btn('资源清单').count(),0);
  await btn('安装').click();assert.equal(await p.evaluate(()=>actions.length),0);
  await p.evaluate(()=>running.demo=window.demoSerial='changed');await btn('确认安装').click();
  assert.equal(await p.evaluate(()=>actions.length),0);
  await p.evaluate(()=>running.demo=window.demoSerial='emulator-5554');await btn('安装').click();await btn('确认安装').click();
  await btn('更多操作').click();await btn('版本记录').click();
  await card.getByText(/修复暂停/).waitFor();await btn('导出').click();
  await btn('工程与发布').click();
  const pass=card.locator('.work-delivery input');assert.equal(await pass.isVisible(),false);
  await card.locator('.work-delivery select').selectOption('reuse');assert.equal(await pass.isVisible(),true);
  await btn('设备验收').click();await card.locator('[type=checkbox]').first().check();
  await card.locator('.work-review summary').click();
  await card.getByLabel('深色').check();await card.getByLabel('升级并检查数据标记').check();
  await btn('确认安装并验收').click();
  assert.deepEqual(await p.evaluate(()=>actions.at(-1).profiles),['dark']);
  assert.equal(await p.evaluate(()=>actions.at(-1).upgrade),true);
  assert.equal(await p.evaluate(()=>actions.at(-1).preview),false);
  await btn('移除').click();await btn('取消').click();
  assert.deepEqual(await p.evaluate(()=>actions.map(x=>[x.cmd,x.id])),[['workshop_install','aa12'],['workshop_export','aa12'],['workshop_check','aa12']]);
  await p.fill('#workSearch','记账');assert.equal(await list.locator('article').count(),1);
  await p.fill('#workSearch','');await p.click('[data-tab="drafts"]');await btn('查看草稿').click();
  assert.match(await card.innerText(),/修改 <img>/);assert.equal(await card.locator('img').count(),0);
  await p.evaluate(()=>{closeSetWin();renderAgentHistory([{goal:'做时钟',reply:'完成',finished:'done',artifacts:[{id:'aa12',label:'时钟',plugin:WORKSHOP_ID}]}])});
  await p.click('#agentHistory .agent-artifact button');await p.waitForSelector('#workshopList .target');
  assert.equal(await card.locator('select').inputValue(),'1');
  await p.evaluate(async()=>{enabled=false;await loadPlugins()});
  assert.equal(await p.locator('#paneWorkshop').isVisible(),false);
  assert.equal(await p.locator('#plugSetNavList [data-p="plug:com.qgenie.workshop"]').count(),0);
  assert.equal(await pin.count(),0);
  assert.equal(await p.isVisible('#panePlugins'),true);
  await p.click('#setClose');
  await p.evaluate(()=>renderAgentHistory([{goal:'整理资料',finished:'done',artifacts:[
    {plugin:'example.notes',id:'1',kind:'report',label:'报告<img>',status:'draft',verification:'pending',action:'none'}
  ]}]));
  const result=p.locator('#agentHistory .agent-artifact');
  assert.match(await result.innerText(),/草稿/);
  assert.match(await result.innerText(),/待验证/);
  assert.equal(await result.locator('img,button').count(),0);
  assert.deepEqual(errors,[]);
  console.log('设置导航、作品归组、版本定位、设备隔离、导出、验收、草稿和停用通过');
 }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
