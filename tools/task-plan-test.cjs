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
    await p.addInitScript(()=>{window.__TAURI_INTERNALS__={invoke:async cmd=>cmd==='agent_prompt_preview'?'Use <unsafe> only as data':[]};});
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    assert.ok(await p.evaluate(()=>{
      const group={'并行请求组':0};
      const steps=[{index:0,kind:'act',title:'执行脚本',status:'failed',ms:80,detail:{}},
        {index:0,kind:'act',title:'联网 · 已完成 1/3',status:'pending',detail:{'网络进度':true}}];
      return traceSummaryHtml(steps).includes('已完成 1/3') &&
        traceBodyHtml(steps).includes('已完成 1/3') &&
        roundDuration([{ms:80},{ms:100,detail:group},{ms:150,detail:group},{ms:200}])===430;
    }));
    await p.evaluate(()=>{
      selected='demo';agentTaskId=42;
      window.planCase={steps:[{title:'检查设备状态',status:'completed'},{title:'定位应用启动失败的原因',status:'in_progress'},{title:'验证修复结果',status:'pending'}],checkpoint:'已确认设备在线，正在核对启动日志。'};
      window.renderCase=()=>{
        const steps=[{index:0,title:'第 1 轮 · 更新任务计划',kind:'act',status:'done',detail:{'Token 请求 01':'诊断','能力检查':{names:['update_plan','screen'],network:{bytes:2048,protocol:'HTTP/2.0',reused:true,first_ms:85,thinking_ms:116,text_ms:230},skills:[],limit:40,input:902,window:64000,tools:400,system:412,epoch:42}}},
          {index:0,title:'更新任务计划',kind:'act',status:'done',detail:{'任务计划':planCase}}];
        renderAgentSteps(steps,'检查应用','running');
      };
      renderCase();
    });
    const live=p.locator('#apkLive .task-plan');
    assert.equal(await live.locator('.current').innerText(),'定位应用启动失败的原因');
    assert.equal(await live.locator('b').innerText(),'1 / 3');
    assert.doesNotMatch(await live.textContent(),/任务计划/);
    assert.ok(await live.evaluate(e=>{
      const row=e.querySelector('li');
      planCase.checkpoint='继续核验';
      renderCase();
      return e.isConnected&&row===e.querySelector('li');
    }));
    for(const mode of ['light','dark']){
      await p.evaluate(m=>document.documentElement.dataset.theme=m,mode);
      await p.waitForTimeout(300);
      if(process.env.QG_SHOTS)await live.screenshot({path:process.env.QG_SHOTS+'/plan-'+mode+'.png'});
    }
    await live.locator('summary').click();
    await p.evaluate(()=>{
      planCase.steps=[planCase.steps[2],{title:'<img src=x onerror=alert(1)>',status:'in_progress'}];
      renderCase();
      renderAgentHistory([{goal:'旧任务',finished:'interrupted',plan:planCase,reply:'已暂停',steps:2}]);
    });
    assert.equal(await live.evaluate(e=>e.open),false);
    assert.equal(await live.locator('b').innerText(),'0 / 2');
    assert.equal(await live.locator('img').count(),0);
    await p.evaluate(()=>{renderAgentSteps([{detail:{'任务计划':planCase}}],'检查应用','step_limit');});
    assert.equal(await live.evaluate(e=>e.open),false);
    await p.evaluate(()=>renderCase());
    assert.equal(await p.locator('#agentHistory .task-plan').evaluate(e=>e.open),false);
    await live.locator('summary').click();
    await p.evaluate(()=>{document.getElementById('apkLive').style.width='222px';});
    assert(await live.evaluate(e=>e.scrollWidth<=e.clientWidth+1));
    await p.evaluate(()=>{
      document.querySelectorAll('#agentSteps .agent-trace').forEach(el=>el.open=true);
    });
    await p.waitForTimeout(100);
    await p.evaluate(()=>document.querySelectorAll('#agentSteps .trace-step').forEach(el=>el.open=true));
    await p.evaluate(()=>setDevMode(true,false));
    const inspection=p.locator('#agentSteps .task-inspection');
    assert.equal(await inspection.count(),1);
    assert.equal(await inspection.evaluate(e=>e.open),false);
    assert.match(await inspection.textContent(),/update_plan/);
    assert.match(await inspection.textContent(),/复用连接.*首段 85 ms.*首个正文 230 ms/);
    await p.evaluate(()=>setDevMode(false,false));
    assert.equal(await inspection.isVisible(),false);
    assert.doesNotMatch(await p.textContent('#agentSteps'),/任务合计|Token 请求|能力检查/);
    for(const dev of [true,false]){
      await p.evaluate(dev=>{
        setDevMode(dev,false);
        paintSessionUsage({input:41916,output:2553,speed:32.14,context:26000,window:100000,compact_at:80000,cache_rate:0.951});
      },dev);
      assert.equal(await p.innerText('#usageInput b'),'41.9K');
      assert.equal(await p.innerText('#usageOutput b'),'2,553');
      assert.equal(await p.innerText('#usageSpeed b'),'32.1');
      assert.equal(await p.innerText('#usageContext b'),'26%');
      assert.match(await p.getAttribute('#usageContext','title'),/80,000.*80%.*\n.*95.1%/);
      if(process.env.QG_SHOTS)await p.locator('.agent-input').screenshot({path:process.env.QG_SHOTS+'/usage-'+dev+'.png'});
    }
    await p.evaluate(()=>renderAgentSession(null));
    assert.equal(await p.innerText('#usageInput b'),'0');
    assert.equal(await p.innerText('#usageContext b'),'—');
    await p.evaluate(()=>renderAgentSteps([]));
    assert.equal(await live.count(),0);
    await p.evaluate(()=>{
      selected='demo';agentTaskId=43;
      const plan={steps:['创建 Compose 工程并确认模板','实现番茄钟界面与计时逻辑','编译 Debug APK 并修复问题','安装并验证核心流程'].map(title=>({title,status:'completed'})),checkpoint:'已完成计时与短休切换验证。'};
      const parts=[{stream:1,thinking:'检查目标 <unsafe>',text:'正在检查编译结果。',ms:13000},{stream:2,thinking:'确认结果',text:'',ms:23000}];
      const steps=parts.map((part,index)=>({index,title:'第 '+(index+1)+' 轮 · 检查',status:'done',kind:'act',detail:{'过程消息':[part],'任务计划':plan}}));
      window.__TAURI_INTERNALS__.invoke=async cmd=>cmd==='agent_turn_detail'?steps:[];
      window.demoTurn={goal:'帮我做一个番茄钟',reply:'已完成计时功能，并验证模式切换。',steps:2,total_ms:55000,finished:'done',plan,progress:{count:2,ms:36000},attachments:'[定位 APK](workspace://apk-1234/app-debug.apk)'};
      renderAgentSession({key:'demo',task_id:43,goal:demoTurn.goal,running:true,steps,turns:[]});
    });
    await p.evaluate(()=>{
      onAgentStreamPayload({key:'demo',task_id:43,stream_id:2,thinking:'迟到的旧片段',phase:'thinking'});
      onAgentStreamPayload({key:'demo',task_id:43,stream_id:3,thinking:'正在确认',phase:'thinking'});
    });
    assert.equal(await p.locator('#agentTyping').isVisible(),true);
    const current=p.locator('#agentProgress .think-box').last();
    assert.equal(await current.evaluate(e=>e.open),false);
    assert.equal(await p.locator('#agentFinish .think-box').count(),0);
    assert.doesNotMatch(await p.textContent('#agentProgress'),/迟到/);
    assert.match(await current.textContent(),/确认结果\s+正在确认/);
    await current.locator('summary').click();
    await p.evaluate(()=>{
      window.liveGroup=document.querySelector('#agentProgress .think-box:last-child');
      onAgentStreamPayload({key:'demo',task_id:43,stream_id:3,thinking:'正在确认结果',reply:'完成',phase:'replying'});
      onAgentStreamPayload({key:'demo',task_id:43,stream_id:3,thinking:'正在确认',phase:'thinking'});
    });
    assert.equal(await p.locator('#agentTyping').isVisible(),true);
    assert.equal(await current.evaluate(e=>e===window.liveGroup&&e.open),true);
    assert.match(await current.textContent(),/正在确认结果$/);
    await p.evaluate(()=>{
      const host=document.getElementById('agentProgress');
      const archived=[...host._parts,{stream:3,thinking:'正在确认结果',ms:2000,text:'完成'}];
      paintProgress({key:'demo',task_id:43,running:true,goal:'检查',steps:[{detail:{'过程消息':archived}}]});
      onAgentStreamPayload({key:'demo',task_id:43,stream_id:3,thinking:'已入档的迟到内容'});
      onAgentStreamPayload({key:'demo',task_id:42,stream_id:4,thinking:'过期任务'});
      onAgentStreamPayload({key:'other',task_id:43,stream_id:4,thinking:'其他实例'});
    });
    assert.ok(await current.evaluate(e=>e===window.liveGroup&&e.open));
    assert.equal((await current.textContent()).match(/正在确认结果/g).length,1);
    assert.doesNotMatch(await p.textContent('#agentProgress'),/迟到|过期|其他实例/);
    assert.match(await current.innerText(),/25\.0s/);
    await current.locator('summary').click();
    assert.match(await p.innerText('#agentProgress'),/正在检查编译结果/);
    assert.equal(await p.locator('#agentProgress .think-box[open]').count(),0);
    await p.evaluate(()=>renderAgentSession({key:'demo',task_id:43,running:false,steps:[],turns:[demoTurn]}));
    assert.equal(await p.locator('#agentTyping').isVisible(),false);
    const fold=p.locator('#agentHistory .work-fold');
    assert.equal(await fold.evaluate(el=>el.open),false);
    assert.match(await fold.innerText(),/已思考 36 秒/);
    assert.doesNotMatch(await p.innerText('#agentHistory'),/正在检查编译结果/);
    assert.doesNotMatch(await p.innerText('#agentHistory .fin-main'),/定位 APK/);
    await p.click('#agentHistory .task-plan summary');
    await fold.locator(':scope > summary').click();
    await fold.locator('.think-box').first().waitFor();
    assert.equal(await fold.locator('.think-box[open]').count(),0);
    assert.match(await fold.innerText(),/正在检查编译结果/);
    await fold.locator('.think-box summary').first().click();
    assert.match(await fold.innerText(),/检查目标/);
    assert.equal(await fold.locator('unsafe').count(),0);
    for(const theme of ['dark','light']){
      await p.evaluate(theme=>{document.documentElement.dataset.theme=theme;document.querySelector('#agentHistory .turn').style.width='285px'},theme);
      assert.ok(await p.locator('#agentHistory .task-plan').evaluate(el=>getComputedStyle(el).textAlign==='left'&&getComputedStyle(el.querySelector('ol')).listStyleType==='none'&&el.scrollWidth<=el.clientWidth));
      assert.ok(await p.locator('#agentHistory .task-plan .done i').first().evaluate(el=>getComputedStyle(el).color!==getComputedStyle(el).backgroundColor));
      if(process.env.QG_SHOTS)await p.locator('#agentHistory .turn').screenshot({path:process.env.QG_SHOTS+'/turn-'+theme+'.png'});
    }
    await p.evaluate(()=>renderAgentHistory([{goal:'超时测试',finished:'模型请求超时',steps:1,total_ms:1234}]));
    assert.equal(await p.locator('#agentHistory .msg.agent').count(),0);
    assert.match(await p.innerText('#agentHistory .archive-end'),/请求超时/);
    await p.evaluate(()=>renderAgentHistory([{...demoTurn,reply:'长'.repeat(8200)}]));
    assert.equal(await p.locator('#agentHistory .long-answer .fin-main').evaluate(el=>el.textContent.trim().length),8200);
    await p.evaluate(()=>{
      window.progressRun={goal:'检查',key:'demo',task_id:71,running:true,steps:[]};
      setUserBubble(progressRun.goal,[]);
      syncAgentEmpty();
      window.addThought=(text='')=>{
        const stream=progressRun.steps.length+1;
        progressRun.steps.push({detail:{'过程消息':[{thinking:'内容'+stream,text,ms:1000,stream}]}});
        paintProgress(progressRun);
      };
      for(let n=0;n<120;n++)addThought(n===119?'阶段汇报':'');
      addThought();
      const sc=agentScrollEl();
      sc.style.maxHeight='200px';
      const pad=document.createElement('div');
      pad.style.height='900px';
      document.getElementById('agentHistory').prepend(pad);
      agentToBottom(true);
    });
    const groups=p.locator('#agentProgress .think-box');
    assert.equal(await groups.count(),2);
    assert.match(await groups.first().innerText(),/2 分 0 秒/);
    assert.match(await groups.first().textContent(),/内容120/);
    const sc=p.locator('#agentScroll');
    await sc.hover();
    await p.mouse.wheel(0,-180);
    await p.waitForFunction(()=>!agentFollowing);
    await p.waitForTimeout(200);
    const anchor=await sc.evaluate(e=>e.scrollTop);
    await p.evaluate(()=>{addThought('有新的进展');agentToBottom();});
    await p.waitForTimeout(120);
    assert.ok(Math.abs(await sc.evaluate(e=>e.scrollTop)-anchor)<3);
    await p.click('#agentJump');
    await p.waitForFunction(()=>agentFollowing&&atScrollEnd(agentScrollEl()));
    await sc.hover();
    await p.mouse.wheel(0,-140);
    await p.waitForFunction(()=>!agentFollowing);
    await p.mouse.wheel(0,1500);
    await p.waitForFunction(()=>agentFollowing&&atScrollEnd(agentScrollEl()));
    await p.evaluate(()=>paintProgress({...progressRun,running:false}));
    const end=p.locator('#agentProgress .work-fold');
    assert.equal(await end.evaluate(e=>e.open),false);
    await end.locator(':scope > summary').click();
    await groups.first().waitFor();
    assert.equal(await groups.count(),2);
    // Long-running trace: repeated polling must not steal focus, reset scroll or animate old rows.
    await p.evaluate(()=>{
      renderAgentSteps([]);
      window.longTrace=Array.from({length:136},(_,index)=>({index,kind:'act',title:'读取文件 '+index,status:'done',ms:20,detail:{结果:'摘要 '+index}}));
      renderAgentSteps(longTrace);
    });
    const trace=p.locator('#agentSteps .agent-trace');
    assert.equal(await trace.locator('.trace-step').count(),0);
    await trace.locator('.trace-summary').click();
    const row=trace.locator('[data-round="25"]');
    await row.locator('summary').click();
    await row.locator('dd').waitFor();
    await p.waitForTimeout(350);
    const before=await p.evaluate(()=>{
      const sc=agentScrollEl(),row=document.querySelector('#agentSteps [data-round="25"]');
      row.querySelector('summary').focus({preventScroll:true});
      sc.scrollTop+=row.getBoundingClientRect().top-sc.getBoundingClientRect().top-35;
      window.kept=row.querySelector('dd');
      return sc.scrollTop;
    });
    await p.waitForTimeout(90);
    await p.evaluate(()=>{
      for(let i=0;i<15;i++){
        longTrace.at(-1).ms++;
        renderAgentSteps(longTrace);
      }
      longTrace.push({index:136,title:'新操作',status:'running',kind:'act'});
      renderAgentSteps(longTrace);
    });
    await p.waitForTimeout(260);
    assert.ok(await p.evaluate(()=>kept.isConnected&&kept.closest('details').open&&document.activeElement===kept.closest('details').firstElementChild));
    assert.ok(Math.abs(await sc.evaluate(e=>e.scrollTop)-before)<3);
    await row.locator('summary').click();
    await p.evaluate(()=>{longTrace[25].detail.结果='更新后的摘要';renderAgentSteps(longTrace);});
    await row.locator('summary').click();
    await row.getByText('更新后的摘要',{exact:true}).waitFor();
    await p.locator('#agentJump').hover();
    await p.mouse.wheel(0,120);
    await p.waitForFunction(y=>agentScrollEl().scrollTop>y+30,before);
    await p.click('#agentJump');
    await p.waitForFunction(()=>agentFollowing&&atScrollEnd(agentScrollEl()));
    await p.evaluate(()=>renderAgentSteps([]));
    assert.equal(await trace.count(),0);
    assert.deepEqual(errors,[]);
    console.log('通用计划更新、折叠、窄屏、转义、历史与会话统计通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
