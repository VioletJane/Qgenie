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
      window.runs=[];
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='agent_config_get')return {
          model_id:'demo::fast',models:[{id:'demo::fast',provider:'demo',name:'fast',model:'fast',effective_context:1000000}],
          custom_providers:[{id:'demo',models:[{id:'fast',detectedContext:1000000}]}]};
        if(cmd==='agent_run')runs.push(args);
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    await p.evaluate(async()=>{
      await loadAgentConfig();
      window.goal='/apk --verify 做一个番茄钟';
      window.statsCase={input:1347,output:8192,reasoning:8192,reasoning_known:true,requests:1,retries:0,apk_limit:65536,
        apk_project:{files:[],done:0,builds:0,plan:[]}};
      renderAgentSteps([],goal,'running');
    });
    assert.equal(await p.isVisible('#apkLive'),false);
    await p.evaluate(()=>{
      const stats={...statsCase,apk_project:{plan:['计时逻辑','界面设计','构建与验签'],done:1,files:['Timer.kt']}};
      renderAgentSteps([{title:'正在开发应用',index:1,status:'running',detail:{'Token 统计':stats}}],goal,'running',29687);
    });
    assert.equal(await p.isVisible('#apkLive'),false);
    assert.equal(await p.isVisible('#apkLive .apk-usage'),false);
    const partials=await p.evaluate(()=>['apk_pending','apk_review'].map(state=>{
      const plan=taskPlan({steps:[{title:'构建',status:'completed'}]},state,true);
      const label=subLineForEnd(state);
      return [label,plan.includes(label),!document.querySelector("#workshopForm")];
    }));
    assert.deepEqual(partials,[['已生成 · 修复待构建',true,true],['已生成 · 验收未完成',true,true]]);
    await p.evaluate(()=>setDevMode(true,false));
    assert.equal(await p.locator('.apk-usage').count(),0);
    await p.evaluate(()=>{
      renderAgentSteps([]);
      renderAgentHistory([{goal,finished:'apk_failed',steps:1,total_ms:29688,apk_stats:statsCase,
        reply:'本轮输出额度已全部用于模型思考，未收到源码。已停止重复请求，可换用其他模型。'}]);
    });
    assert.equal(await p.isVisible('#apkLive'),false);
    assert.equal(await p.locator('#agentHistory .apk-usage').count(),0);
    assert.equal(await p.locator('#agentHistory .agent-trace').evaluate(el=>el.open),false);
    const action=text=>p.locator('#agentHistory .result-actions').getByText(text,{exact:true}).click();
    await action('模型设置');
    await p.waitForSelector('#cpMaxOutput:visible');
    assert.match(await p.getAttribute('#cpMaxOutput','placeholder'),/65,536/);
    await p.evaluate(()=>closeSetWin());
    assert.equal(await p.locator('#workshopForm,#btnWorkshop').count(),0);
    assert.equal(await p.evaluate(()=>runs.length),0);
    assert.deepEqual(errors,[]);
    console.log('首轮状态、用量去重、模式隔离、历史折叠、设置定位、移除工坊表单通过');
  }finally{await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});