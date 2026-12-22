const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
 const browser=await chromium.launch({channel:'chrome',headless:true});
 try{
  const p=await browser.newPage({locale:'zh-CN',viewport:{width:1200,height:850}});
  p.setDefaultTimeout(5000);
  const errors=[];
  p.on('pageerror',e=>errors.push(e.message));
  await p.addInitScript(()=>{
    window.saved=[];
    window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
      if(cmd==='agent_config_set'){saved.push(args);return;}
      if(cmd==='agent_probe_context')return new Promise(resolve=>window.reply=()=>resolve({detected_context:256000,detected_output:32768}));
      if(cmd==='agent_config_get')return {models:[],custom_providers:[]};
      return [];
    }};
  });
  await p.goto(pathToFileURL('src/index.html').href);
  await p.click('#btnRoleUser');
  await p.waitForTimeout(400);
  await p.evaluate(()=>{openSetWin('model');showProvForm('deepseek');});
  assert.equal(await p.isVisible('#inpCompactPercent'),false);
  await p.evaluate(()=>setDevMode(true,false));
  await p.selectOption('#inpCompactPercent','75');
  await p.fill('#inpModel','demo');
  await p.fill('#inpKey','fake');
  await p.selectOption('#inpReasoning','high');
  const pick=(prefix,text)=>p.locator('#'+prefix+'Tuning').getByRole('button',{name:text,exact:true}).click();
  await pick('inp','400K');
  await p.locator('#inpMaxOutput + div').getByText('128K',{exact:true}).click();
  if(process.env.QG_SHOTS)await p.locator('#inpTuning').screenshot({path:process.env.QG_SHOTS+'/model.png'});
  await p.fill('#inpMaxOutput','12X');
  await p.click('#btnSaveModel');
  assert.equal(await p.evaluate(()=>saved.filter(x=>x.key==="add_model").length),0);
  await p.fill('#inpMaxOutput','128k');
  await p.click('#btnSaveModel');
  const cfg=await p.evaluate(()=>saved.find(x=>x.key==='add_model').value);
  assert.equal(cfg.compactPercent,75);
  assert.deepEqual([cfg.maxOutput,cfg.ctxBudget,cfg.reasoningEffort],[131072,400000,'high']);
  await p.evaluate(()=>openCustomProvForm({id:'demo',baseUrl:'https://example.invalid',reasoningEffort:'medium',ctxBudget:200000,models:[{id:'A',maxOutput:128000},{id:'B'}]},'A'));
  assert.equal(await p.inputValue('#cpMaxOutput'),'128000');
  await p.click('#btnCpProbe');
  await p.waitForFunction(()=>!!window.reply);
  await p.click('.cp-cat-chip:nth-child(2) .cp-cat-pick');
  await p.evaluate(()=>reply());
  await p.waitForFunction(()=>!document.querySelector('#btnCpProbe').disabled);
  assert.equal(await p.getAttribute('#cpMaxOutput','placeholder'),'自动 · 预计 65,536');
  await p.selectOption('#cpCompactPercent','90');
  await p.selectOption('#cpReasoning','low');
  await pick('cp','256K');await pick('cp','32K');
  await p.click('.cp-cat-chip:first-child .cp-cat-pick');
  assert.equal(await p.inputValue('#cpReasoning'),'medium');
  assert.equal(await p.inputValue('#cpCtxBudget'),'200K');
  await p.click('#btnCpProbe');await p.evaluate(()=>reply());
  await p.waitForFunction(()=>!document.querySelector('#btnCpProbe').disabled);
  assert.match(await p.innerText('#cpTuning'),/32,768/);
  if(process.env.QG_SHOTS)await p.locator('#cpTuning').screenshot({path:process.env.QG_SHOTS+'/custom.png'});
  await p.click('#btnCpSave');
  const rows=await p.evaluate(()=>saved.find(x=>x.key==='save_custom_provider').value.models);
  assert.deepEqual(rows.map(m=>m.compactPercent),[0,90]);
  assert.deepEqual(rows.map(m=>[m.id,m.reasoningEffort,m.ctxBudget,m.maxOutput,m.detectedOutput]),[['A','medium',200000,128000,32768],['B','low',256000,32768,null]]);
  await p.evaluate(models=>{
    document.documentElement.dataset.theme='dark';
    openCustomProvForm({id:'demo',models},'B');
    document.querySelector('#cpTuning').style.width='305px';
  },rows);
  assert.equal(await p.inputValue('#cpCompactPercent'),'90');
  assert.equal(await p.inputValue('#cpMaxOutput'),'32K');
  assert.equal(await p.inputValue('#cpCtxBudget'),'256K');
  assert.equal(await p.inputValue('#cpReasoning'),'low');
  assert.equal(await p.locator('#cpTuning').evaluate(el=>el.scrollWidth<=el.clientWidth),true);
  if(process.env.QG_SHOTS)await p.locator('#cpTuning').screenshot({path:process.env.QG_SHOTS+'/compact.png'});
  assert.deepEqual(errors,[]);
  console.log('模型参数、旧设置继承、单独保存、探测与切换隔离通过');
 }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
