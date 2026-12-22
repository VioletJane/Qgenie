// 用真实插件详情页和模拟 IPC 验证时间线、按需读原文和退出清理。
const {chromium}=require('playwright-core');
const assert=require('node:assert/strict');
const {pathToFileURL}=require('node:url');
(async()=>{
  const b=await chromium.launch({channel:'chrome',headless:true});
  try {
    const p=await b.newPage({locale:'zh-CN',viewport:{width:1240,height:820}});
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    p.setDefaultTimeout(3000);
    await p.addInitScript(()=>{
      const id='local.demo';
      window.debugOps=[];
      window.hasRows=false;
      let enabled=false;
      window.__TAURI_INTERNALS__={invoke:async(c,a)=>{
        if(c==='plugins_list')return {items:[{id,name:'调试示例',enabled:true,capabilities:['agent.invoke'],approved_caps:['agent.invoke'],dir:'local'}]};
        if(c==='plugin_activity_list')return {entries:hasRows?[{
          id:4,kind:'run',activity_label:'观察屏幕',steps:2,status:'done',duration_ms:1234,ts_ms:Date.now(),tokens_in:125,tokens_out:30,
          timeline:[{action:'tap',result:'已发送',first:0,count:1,visible:14,clickable:4,image:true},
            {action:'done',result:'主动结束',first:1,count:1,visible:10,clickable:3}],
          attempts:[{kind:'探索',ms:300,usage:{input:80,output:12},finish:'Stop',cap:512},
            {kind:'探索',ms:200,usage:{input:45,output:18},finish:'Stop',cap:512}]
        },{id:3,kind:'complete',status:'done',steps:1}]:[]};
        if(c==='agent_config_set' && a.key==='dev_mode' && !a.value)enabled=false;
        if(c==='plugin_activity_debug'){
          debugOps.push(a);
          if(a.enabled!=null)enabled=a.enabled;
          if(!a.entry)return {enabled,ids:enabled?[4]:[]};
          if(window.late)await new Promise(r=>window.resumeTrace=r);
          return {enabled:true,model:'测试模型',requests:[{step:1,cap:512,input:[{role:'system',text:'示例提示 <i>只作为文本</i>'}],output:'{"action":"tap","node":3}',result:'点击「发现」'}]};
        }
        if(c==='plugin_log')return '';
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(380);
    const open=()=>p.evaluate(()=>openDetail('local.demo'));
    const button=label=>p.getByRole('button',{name:label,exact:true}).first();
    await open();
    assert.equal(await p.locator('.det-agent-bar').count(),1);
    assert.deepEqual(await p.evaluate(()=>debugOps),[]);
    await p.evaluate(()=>{closeDetail();setDevMode(true,false);});
    await open();
    await button('开启本地调试').click();
    await button('停止调试并清除').waitFor();
    await p.evaluate(()=>window.hasRows=true);
    await p.locator('.det-agent-acts').getByText('刷新',{exact:true}).click();
    await p.click('.plug-timeline>summary');
    await p.locator('.plug-timeline .trace-step-head').first().click();
    assert.match(await p.innerText('.plug-timeline'),/入 80/);
    assert.equal(await p.evaluate(()=>debugOps.filter(x=>x.entry).length),0);
    await p.click('.plug-raw>summary');
    await p.click('.plug-raw details>summary');
    assert.match(await p.innerText('.plug-raw'),/点击「发现」/);
    assert.equal(await p.locator('.plug-raw i').count(),0);
    if(process.env.TRACE_IMG)await p.locator('#detWin').screenshot({path:process.env.TRACE_IMG});
    await button('停止调试并清除').click();
    await button('开启本地调试').waitFor();
    assert(!await p.locator('.plug-raw').count());
    await button('开启本地调试').click();
    await p.evaluate(()=>window.late=true);
    await p.click('.plug-raw>summary');
    await p.waitForFunction(()=>!!window.resumeTrace);
    await p.evaluate(()=>{setDevMode(false,false);resumeTrace();});
    await open();
    assert(!await p.locator('.plug-raw').count());
    assert(!/示例提示|模型请求|本地调试/.test(await p.textContent('#detBody')));
    await p.click('.plug-timeline>summary');
    await p.locator('.plug-timeline .trace-step-head').first().click();
    assert(!/入 80/.test(await p.textContent('.plug-timeline')));
    assert.deepEqual(errors,[]);
    console.log('空账本、开发者开关、时间线、按需原文、纯文本渲染、延迟回包隔离和普通模式通过');
  } finally {await b.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
