// 模拟宿主账本和插件，验证不同入口读写同一份预算，不发出模型请求。
const {chromium} = require('playwright-core');
const assert = require('node:assert/strict');
const {pathToFileURL} = require('node:url');
(async () => {
  const b = await chromium.launch({channel:'chrome', headless:true});
  try {
    const p = await b.newPage({locale:'zh-CN',viewport:{width:1250,height:800}});
    p.setDefaultTimeout(3500);
    const errors = [];
    p.on('pageerror',e=>errors.push(e.message));
    await p.addInitScript(()=>{
      if (window!==top) return;
      const fish='com.qgenie.big-fat-fish';
      const items = ['local.demo',fish,'local.plain'].map((id,i)=>({
        id, name:['阅读助手','大肥鱼','主题'][i],enabled:true,has_runtime:true,
        capabilities:i===2?[]:['agent.invoke'],approved_caps:i===2?[]:['agent.invoke']
      }));
      const normal={tokens_today:4000,runs_today:3,completes_today:2,daily_token_limit:10000,daily_run_limit:5,
        max_steps:8,max_seconds:60,step_limit:8,time_limit_secs:60};
      window.limits={'local.demo':normal,[fish]:{...normal,max_steps:24,max_seconds:150,step_limit:24,time_limit_secs:150,tokens_partial:true}};
      window.writes=[];
      window.bindings={[fish]:'missing'};
      window.notices=0;
      window.__TAURI_INTERNALS__={invoke:async(c,a)=>{
        if(c==='agent_config_get')return {models:[{id:'aa',name:'主模型 A'},{id:'bb',name:'独立 B'}],model_id:'aa',plugin_models:bindings};
        if(c==='agent_config_set'&&a.key==='plugin_model'){
          if(window.fail)throw Error('绑定失败');
          bindings[a.value.plugin]=a.value.model;
        }
        if(c==='plugins_list') return {items};
        if(c==='plugin_activity_list')return {summary:{[a.id]:{...limits[a.id]}},entries:[]};
        if(c==='plugin_agent_control'){
          if(window.fail) throw Error('模拟账本保存失败');
          writes.push(a);
          const s=limits[a.id];
          s.daily_token_limit=a.dailyTokenLimit??s.daily_token_limit;
          s.daily_run_limit=a.dailyRunLimit??s.daily_run_limit;
          s.step_limit=a.stepLimit??s.step_limit;
          s.time_limit_secs=a.timeLimitSecs??s.time_limit_secs;
          return {ok:true};
        }
        if(c==='plugin_rt_call' && a.id===fish && a.method==='agent.budget_changed')notices++;
        if(c==='plugin_log')return '';
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(450);
    await p.evaluate(async()=>{await loadPlugins();openSetWin('plugins');});
    const buttons=p.locator('#plugList button').filter({hasText:/^预算$/});
    assert.equal(await buttons.count(),2);
    await buttons.nth(1).click();
    await p.waitForSelector('#plugBudget[open]');
    assert.equal(await p.inputValue('#plugBudgetSteps'),'24');
    assert.equal(await p.inputValue('#plugBudgetTime'),'150');
    assert.match(await p.innerText('#plugBudgetUsed'),/至少 4,000/);
    assert.equal(await p.isChecked('#plugBrowseWeb'),false);
    assert.equal(await p.isChecked('#plugBrowseInput'),false);
    await p.check('#plugBrowseWeb');
    await p.fill('#plugBudgetSteps','12');
    await p.fill('#plugBudgetTime','80');
    await p.click('#plugBudgetSave');
    await p.waitForFunction(()=>notices===1);
    assert.deepEqual(await p.evaluate(()=>writes[0].browse),{web:true,input:false});
    await p.evaluate(()=>openDetail('local.demo'));
    const picker=p.locator('#detBody .plugin-model-row select');
    await picker.waitFor();
    await picker.selectOption('bb');
    await p.waitForFunction(()=>bindings['local.demo']==='bb');
    await p.evaluate(()=>window.fail=true);
    await picker.selectOption('');
    await p.waitForFunction(()=>document.querySelector('.plugin-model-row select').value==='bb');
    await p.evaluate(()=>window.fail=false);
    assert.equal(await p.evaluate(()=>bindings['com.qgenie.big-fat-fish']),'missing');
    const budget=p.locator('.det-agent-acts').getByText('预算',{exact:true});
    await budget.click();
    assert.equal(await p.inputValue('#plugBudgetSteps'),'8');
    assert.equal(await p.inputValue('#plugBudgetTime'),'60');
    assert.equal(await p.isChecked('#plugBrowseWeb'),false);
    await p.fill('#plugBudgetSteps','9');
    await p.click('#plugBudgetSave');
    assert.equal(await p.evaluate(()=>writes.length),1);
    await p.fill('#plugBudgetSteps','4');
    await p.fill('#plugBudgetTime','25');
    await p.fill('#plugBudgetRuns','0');
    await p.fill('#plugBudgetTokens','3000');
    await p.evaluate(()=>window.fail=true);
    await p.click('#plugBudgetSave');
    assert.match(await p.innerText('#plugBudgetError'),/保存失败/);
    await p.evaluate(()=>window.fail=false);
    await p.click('#plugBudgetSave');
    await p.waitForFunction(()=>document.querySelector('.det-agent-stat')?.innerText.includes('4 步'));
    const text=await p.innerText('.det-agent-stat');
    assert.match(text,/4,000 \/ 3,000 · 已达上限/);
    assert.match(text,/3 \/ 0 · 已停用/);
    assert.match(text,/4 步 \/ 25 秒/);
    assert.equal(await p.evaluate(()=>notices),1);
    assert.equal(await p.evaluate(()=>writes[1].id),'local.demo');
    await p.evaluate(()=>{closeDetail();setTheme('dark');});
    await p.evaluate(()=>openDetail('com.qgenie.big-fat-fish'));
    await picker.waitFor();
    assert.match(await picker.locator('option:checked').innerText(),/模型已移除/);
    await picker.selectOption('');
    await p.waitForFunction(()=>bindings['com.qgenie.big-fat-fish']==='');
    assert.equal(await p.evaluate(()=>bindings['local.demo']),'bb');
    await p.evaluate(()=>closeDetail());
    await buttons.first().click();
    await p.waitForSelector('#plugBudget[open]');
    assert.equal(await p.inputValue('#plugBudgetSteps'),'4');
    await p.keyboard.press('Escape');
    await p.waitForSelector('#plugBudget',{state:'hidden'});
    assert.equal(await p.evaluate(()=>writes.length),2);
    assert.deepEqual(errors,[]);
    console.log('通用预算入口、权限声明、跨入口回填、插件隔离、零次上限、保存失败与取消通过');
  }finally{await b.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
