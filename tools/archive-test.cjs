// 项目根目录运行 node tools/archive-test.cjs。用独立的模拟数据验证真实聊天与回放界面。
const {chromium} = require('playwright-core');
const assert = require('node:assert/strict');
const {pathToFileURL} = require('node:url');

(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',viewport:{width:1260,height:820}});
    const errors = [];
    p.on('pageerror',e=>errors.push(e.stack));
    p.setDefaultTimeout(3500);
    await p.addInitScript(()=>{
      window.calls = [];
      window.activeTurn={goal:'进行中的会话',steps:1,total_ms:400,finished:'done'};
      window.__TAURI_INTERNALS__ = {invoke: async (cmd,args) => {
        if (cmd.startsWith('agent_')) calls.push([cmd,args]);
        if (cmd==='list_avds') return ['Pixel','Empty'].map(name=>({name,kind:'local',width:1080,height:1920}));
        if(cmd==='agent_clear'){window.switched=args.archive||'new';return 'd-1';}
        if(cmd==='agent_state'&&window.switched)return {key:'Pixel',task_id:9,revision:1,turns:[],running:false};
        if(cmd==='agent_state'&&args.avd==='Pixel')return {key:'Pixel',task_id:8,revision:1,turns:[window.activeTurn],running:false};
        if (cmd==='agent_archives') return args.avd==='Pixel' ? [
          {id:'a-1',archived_at:1797101200000,goals:['在设置中查看电池用量','检查省电模式是否开启','查看耗电最多的应用']},
          {id:'b-1',archived_at:1797014800000,goals:['打开相册']},
          {id:'c-1',archived_at:1796928400000,goals:['旧版本记录']},
        ] : [];
        if (cmd==='agent_archive_turns') {
          if (args.archive==='c-1') throw Error('文件不完整');
          if (args.archive==='b-1') {
            if (window.slow) await new Promise(r=>window.resume=r);
            return [{goal:'打开相册',reply:'已打开',steps:1,total_ms:500,finished:'done'}];
          }
          return [{goal:'在设置中查看电池用量',reply:'当前电量为 **85%**，正在充电。',steps:2,total_ms:4650,finished:'done'},
            {goal:'检查省电模式是否开启',artifacts:[{label:'<img> 检查记录',plugin:'demo',id:'r1',summary:'已保存'}],reply:'省电模式已关闭。',steps:1,total_ms:1700,finished:'done'},
            {goal:'查看耗电最多的应用',files:['用量.png'],steps:0,total_ms:0,finished:'interrupted'}];
        }
        if (cmd==='agent_turn_detail') return [
          {index:0,title:'读取屏幕',kind:'perceive',ms:35,status:'done',detail:{'Token 请求 01':'开发者诊断','Token 统计':{requests:1,input:123,output:5,model_ms:1234}}},
          {index:0,title:'点击电池',kind:'act',ms:50,status:'done',detail:{结果:'窗口已切换'}},
          {index:1,title:'完成检查',kind:'verify',ms:45,status:'done',detail:{}}
        ];
        if (cmd==='agent_step_nodes') {
          if (args.step) throw Error('无快照');
          if (window.delayNodes) await new Promise(r=>window.releaseNodes=r);
          return [{t:args.archive || '当前会话',b:[0,0,500,150]}];
        }
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.locator('#btnRoleUser').click();
    await p.waitForTimeout(450);
    await p.evaluate(()=>{
      window.setTheme('dark');
      selected='Pixel';
      renderAgentHistory([window.activeTurn]);
      window.original=$('agentHistory').innerHTML;
    });
    for (const [status, label] of Object.entries({nonzero:'非零退出', unconfirmed:'效果未确认', partial:'部分结果'})) {
      const view = await p.evaluate(status => {
        const steps = [{index:0,kind:'act',title:'操作',status:'done'}, {index:0,kind:'verify',title:'复核',status}];
        return [traceSummaryHtml(steps,{frozen:true}),traceBodyHtml(steps),REPLAY_STATUS[status],
          traceStatus([...steps,{status:'failed'}])];
      },status);
      assert(view[0].includes(label) && view[1].includes(label));
      assert.equal(view[2],label);
      assert.equal(view[3],'fail');
    }
    const click=s=>p.locator(s).first().click();
    const wait=s=>p.locator(s).first().waitFor();
    const shot=async name=>{
      if (process.env.ARCHIVE_SHOT) await p.locator('#archiveWin').screenshot({path:process.env.ARCHIVE_SHOT+name+'.png'});
    };
    await click('#btnAgentArchives');
    await wait('#archiveChat .turn');
    assert.equal(await p.locator('#archiveChat .turn').count(),3);
    assert.match(await p.innerText('#archiveChat'),/上次未跑完/);
    assert.match(await p.innerText('#archiveChat'),/用量.png/);
    assert.equal(await p.evaluate(()=>calls.filter(([c])=>c==='agent_turn_detail'||c==='agent_step_nodes').length),0);
    await shot('dark');
    await click('#archiveChat summary');
    await wait('#archiveChat .trace-step');
    assert(!await p.locator('#archiveChat [data-dev-only]').first().isVisible());
    await p.evaluate(()=>setDevMode(true,false));
    assert.doesNotMatch(await p.textContent('#archiveChat'),/任务合计|Token 请求|开发者诊断/);
    await click('#archiveChat .replay-open');
    await wait('#replayScreen .replay-node');
    assert.match(await p.innerText('#replayScreen'),/a-1/);
    await click('#replayNext');
    await wait('#replayScreen .replay-reuse-note');
    await p.keyboard.press('Escape');
    assert(await p.locator('#archiveWin').isVisible());
    assert(await p.locator('#archiveChat details').first().evaluate(el=>el.open));
    await p.fill('#archiveSearch',await p.locator('#archiveList time').first().innerText());
    assert.equal(await p.locator('#archiveList button').count(),1);
    await p.fill('#archiveSearch','省电模式');
    assert.match(await p.innerText('#archiveList'),/检查省电模式/);
    await p.fill('#archiveSearch','相册');
    await wait('#archiveChat .turn');
    assert.match(await p.innerText('#archiveChat'),/已打开/);
    await p.fill('#archiveSearch','不匹配');
    assert.match(await p.innerText('#archiveNotice'),/没有匹配/);
    await p.fill('#archiveSearch','');
    await wait('#archiveChat .turn');
    await click('#archiveList [data-id="c-1"]');
    await p.getByText(/文件不完整/).waitFor();
    await p.evaluate(()=>window.slow=true);
    await click('#archiveList [data-id="b-1"]');
    await click('#archiveList [data-id="a-1"]');
    await wait('#archiveChat .turn');
    await p.evaluate(()=>{window.resume();window.setTheme('light');});
    await p.waitForTimeout(240);
    assert.match(await p.innerText('#archiveChat'),/电池用量/);
    await shot('light');
    await p.setViewportSize({width:520,height:650});
    await shot('narrow');
    await click('#archiveChat .replay-open');
    await wait('#replayScreen .replay-node');
    const size=await p.locator('#replayScreen').boundingBox();
    assert(size.width>80 && size.height>100,'窄窗口也应显示控件树');
    await p.keyboard.press('Escape');
    assert(await p.locator('#archiveChat').evaluate(el=>el.scrollWidth<=el.clientWidth+1));
    await p.setViewportSize({width:1260,height:820});
    await p.evaluate(()=>window.delayNodes=true);
    await click('#archiveChat .replay-open');
    await p.waitForFunction(()=>typeof window.releaseNodes==='function');
    await p.keyboard.press('Escape');
    await p.keyboard.press('Escape');
    assert(await p.evaluate(()=>$('agentHistory').innerHTML===original));
    assert(await p.evaluate(()=>calls.filter(([c])=>['agent_turn_detail','agent_step_nodes'].includes(c)).every(([,a])=>a.archive==='a-1'&&a.avd==='Pixel')));
    await p.evaluate(()=>window.delayNodes=false);
    await click('#agentHistory .replay-open');
    await wait('#replayScreen .replay-node');
    await p.evaluate(()=>window.releaseNodes());
    assert.match(await p.innerText('#replayScreen'),/当前会话/);
    await p.keyboard.press('Escape');
    await p.evaluate(()=>selected='Empty');
    await click('#btnAgentArchives');
    await p.getByText(/还没有其他会话/).waitFor();
    await click('#archiveClose');
    assert(!await p.evaluate(()=>calls.some(([c])=>['agent_clear','agent_run','agent_approve'].includes(c))));
    await p.evaluate(()=>{selected='Pixel';agentTaskId=8;setAgentRunning(false);agentInp.value='未发送';});
    await click('#btnAgentArchives');
    await wait('#archiveChat .agent-artifact');
    assert.equal(await p.locator('#archiveChat .agent-artifact img').count(),0);
    await p.evaluate(()=>setAgentRunning(true));
    assert(await p.isDisabled('#archiveSwitch'));
    await p.evaluate(()=>setAgentRunning(false));
    await click('#archiveSwitch');
    await p.waitForFunction(()=>window.switched==='a-1'&&agentTaskId===9);
    assert.equal(await p.evaluate(()=>agentInp.value),'');
    await click('#btnAgentClear');
    await p.waitForFunction(()=>window.switched==='new');
    assert.deepEqual(errors,[]);
    console.log('归档筛选、延迟回包隔离、回放与快照沿用、开发者统计、空状态和当前会话保护通过');
  } catch (error) {
    const page=browser.contexts()[0]?.pages()[0];
    if (page && process.env.QG_TEST_REPORT)
      await page.screenshot({path:require('node:path').join(process.env.QG_TEST_REPORT,'archive.png'),timeout:3000}).catch(console.error);
    throw error;
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
