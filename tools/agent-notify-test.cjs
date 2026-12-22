// 用真实宿主页面和可控事件模拟多个实例，不依赖设备或模型。
const {chromium} = require('playwright-core');
const {pathToFileURL} = require('node:url');
const assert = require('node:assert/strict');
(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',viewport:{width:1300,height:840}});
    p.setDefaultTimeout(5000);
    const errors = [];
    p.on('pageerror',e=>errors.push(e.stack));
    await p.addInitScript(()=>{
      window.events = {};
      window.calls = [];
      window.rows = [
        {key:'B',task_id:2,revision:1,phase:'running'},
        {key:'C',task_id:3,revision:1,phase:'done'},
      ];
      window.__TAURI__ = {
        event:{listen:async (name,f)=>{events[name]=f;return ()=>{};}},
        core:{invoke:async (cmd,args)=>{
          calls.push([cmd,args]);
          if (cmd==='list_avds') return ['A','B','C'].map(name=>({name,width:1080,height:2400,dpi:420}));
          if (cmd==='agent_statuses') {
            if (window.slow) return new Promise(r=>window.resume=r);
            return structuredClone(rows);
          }
          if (cmd==='agent_state') {
            const item = rows.find(row=>row.key===args.avd);
            const running = ['approval','handoff','running'].includes(item?.phase);
            return {key:args.avd,task_id:item?.task_id||0,revision:item?.revision||0,
              running,steps:[],turns:[],goal:running?'任务正文':'' ,
              approval:['approval','handoff'].includes(item?.phase)?{nonce:'最新凭据',code:item.phase==='approval'?'run: python\nprint("<b>test</b>")':'',impact:'详细内容',risk:item.phase==='handoff'?'handoff':'device_mutate'}:null};
          }
          return [];
        }}
      };
      window.emitStatus = row=>{
        rows = rows.filter(r=>r.key!==row.key).concat(row);
        events['agent-status']({payload:row});
      };
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    const mark = k=>p.locator('#instList .task-mark[data-key="'+k+'"]');
    const open = p.locator('#stageToastOpen');
    const send = (key,task_id,revision,phase)=>p.evaluate(row=>emitStatus(row),{key,task_id,revision,phase});
    await mark('B').waitFor();
    assert.equal(await mark('B').textContent(),'执行中');
    assert(!await mark('C').isVisible() && !await open.isVisible(),'启动不重播历史完成提醒');
    await send('B',2,3,'approval');
    await open.waitFor();
    assert.equal(await mark('B').textContent(),'待审批');
    assert.equal(await p.locator('#stageToastText').textContent(),'B · 需要审批');
    assert.equal(await p.evaluate(()=>currentKey()),'A');
    assert(!await p.evaluate(()=>calls.some(([cmd,a])=>cmd==='agent_state'&&a.avd!=='A')),'后台不拉完整会话');
    await p.evaluate(()=>{
      renderInstPop();
      window.timerBefore = stageToastTimer;
      events['agent-status']({payload:{key:'B',task_id:2,revision:2,phase:'running'}});
    });
    await send('B',2,3,'approval');
    assert(await p.evaluate(()=>timerBefore===stageToastTimer),'旧事件和重复事件不刷新计时');
    assert.equal(await p.locator('#instPopList .task-mark[data-key="B"]').textContent(),'待审批');
    await open.click();
    await p.locator('#agentApprove').waitFor();
    assert.equal(await p.evaluate(()=>currentKey()),'B');
    assert.equal(await p.evaluate(()=>approvalNonce),'最新凭据');
    assert.equal(await p.locator('#apAllow').textContent(),'允许');
    assert.equal(await p.locator('#apCommand').textContent(),'run: python\nprint("<b>test</b>")');
    assert.equal(await p.locator('#apCommand b').count(),0);
    assert(!await p.evaluate(()=>calls.some(([c])=>c==='agent_approve')),'查看不能代替用户审批');
    await send('B',2,4,'done');
    assert(!await open.isVisible() && !await mark('B').isVisible(),'前台完成保持安静');
    await send('C',4,1,'running');
    await send('C',4,2,'failed');
    assert.equal(await mark('C').textContent(),'失败');
    await send('A',5,1,'handoff');
    assert.equal(await p.locator('#stageToastText').textContent(),'A · 需要你操作');
    await send('A',5,2,'running');
    assert.equal(await p.evaluate(()=>currentKey()),'B');
    assert(!await open.isVisible(),'过期接管不可点击');
    await p.evaluate(()=>{
      window.slow=true;
      window.job=syncAgentStatuses();
    });
    await send('A',5,3,'done');
    await p.evaluate(async ()=>{
      resume([{key:'A',task_id:5,revision:2,phase:'running'}]);
      await job;
      window.slow=false;
      events['agent-status']({payload:{key:'A',task_id:1,revision:99,phase:'approval'}});
    });
    assert.equal(await mark('A').textContent(),'已完成');
    await open.focus();
    await p.keyboard.press('Enter');
    assert.equal(await p.evaluate(()=>currentKey()),'A');
    assert(!await mark('A').isVisible(),'查看后消除未读状态');
    await p.evaluate(async ()=>{
      rows=[{key:'B',task_id:8,revision:1,phase:'approval'}];
      await syncAgentStatuses();
    });
    assert.equal(await mark('B').textContent(),'待审批');
    assert.equal(await p.locator('#stageToastText').textContent(),'B · 需要审批');
    await send('B',9,1,'idle');
    assert(!await open.isVisible() && !await mark('B').isVisible(),'清空移除提醒');
    await send('C',10,1,'handoff');
    await open.click();
    await p.locator('#agentApprove').waitFor();
    assert.equal(await p.locator('#apAllow').textContent(),'已处理，继续');
    assert.equal(await p.locator('#apCommand').textContent(),'');
    assert.equal(await p.locator('#apDeny').textContent(),'结束任务');
    assert(!await p.evaluate(()=>calls.some(([c])=>c==='agent_approve')));
    await p.evaluate(()=>showStageToast('普通提示'));
    assert.equal(await p.locator('#stageToast').evaluate(e=>getComputedStyle(e).pointerEvents),'none');
    assert.deepEqual(errors,[]);
    console.log('后台状态、通知去重、审批与接管、前台静默、键盘跳转、乱序恢复及清空通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
