// 项目根目录运行 node tools/avd-snapshots-test.cjs。完全模拟 IPC，不启动模拟器。
const {chromium} = require('playwright-core');
const assert = require('node:assert/strict');
const {pathToFileURL} = require('node:url');
(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',viewport:{width:1100,height:740}});
    const errors = [];
    p.on('pageerror',e=>errors.push(e.message));
    p.setDefaultTimeout(3000);
    await p.addInitScript(()=>{
      window.ops = [];
      let rows = [{id:'test',label:'初始设置',modified:1797122000000,ready:true},
        {id:'bad',label:'未完成',modified:0,ready:false}];
      window.__TAURI_INTERNALS__ = {invoke:async(cmd,a)=>{
        if(cmd==='list_avds')return [{name:'Pixel',kind:'local',width:1080,height:1920}];
        if(cmd!=='avd_snapshots')return [];
        ops.push(a);
        if(a.action==='save'){
          if (a.target==='test') throw Error('同名快照已存在');
          await new Promise(r=>window.finishSave=r);
          rows.unshift({label:a.target,id:'encoded',ready:true,modified:1797123000000});
        }
        if(a.action==='delete')rows=rows.filter(x=>x.id!==a.target);
        return rows;
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(500);
    await p.evaluate(()=>{
      selected=null;
      avds=[{name:'Pixel'},{name:'Remote',kind:'remote'},{name:'USB',kind:'physical'}];
      window.menu=name=>openCtx($('btnAgentArchives'),name);
      window.attachCalls=[];
      attach=async name=>attachCalls.push(name);
    });
    const item='#ctxMenu [data-act="snapshots"]';
    for (const name of ['USB','Remote','Pixel']){
      await p.evaluate(name=>menu(name),name);
      assert.equal(await p.isVisible(item),name==='Pixel');
    }
    await p.click(item);
    await p.waitForSelector('.shot-row');
    assert(await p.isDisabled('#avdShotsSave'));
    assert.match(await p.innerText('#avdShotsStatus'),/启动/);
    await p.evaluate(()=>{running.Pixel='emulator-5554';selected='Pixel';});
    await p.click('#avdShotsRefresh');
    assert(await p.locator('.shot-row').last().locator('button').first().isDisabled());
    await p.fill('#avdShotsName','test');
    await p.click('#avdShotsSave');
    assert.match(await p.innerText('#avdShotsStatus'),/同名/);
    await p.fill('#avdShotsName','安装前');
    await p.click('#avdShotsSave');
    await p.keyboard.press('Escape');
    assert(await p.isVisible('#avdShots') && await p.isDisabled('#avdShotsSave'));
    await p.evaluate(()=>finishSave());
    const first=p.locator('.shot-row').first();
    assert.match(await first.innerText(),/安装前/);
    await first.getByText('恢复').click();
    assert.match(await p.innerText('#avdShotsWarning'),/丢失/);
    if(process.env.SHOTS_IMG)await p.locator('#avdShots').screenshot({path:process.env.SHOTS_IMG});
    await p.keyboard.press('Escape');
    assert(!await p.isVisible('#avdShotsConfirm'));
    await first.getByText('恢复').click();
    await p.click('#avdShotsApply');
    assert.deepEqual(await p.evaluate(()=>attachCalls),['Pixel']);
    await first.getByText('删除').click();
    await p.click('#avdShotsCancel');
    await first.getByText('删除').click();
    await p.evaluate(()=>running.Pixel='emulator-5556');
    await p.click('#avdShotsApply');
    assert.match(await p.innerText('#avdShotsStatus'),/连接已变化/);
    await p.evaluate(()=>{running.Pixel='emulator-5554';setTheme('dark');});
    await first.getByText('删除').click();
    await p.click('#avdShotsApply');
    assert.equal(await p.locator('.shot-row').count(),2);
    assert.deepEqual(await p.evaluate(()=>ops.map(o=>[o.action,o.target])),
      [['list',''],['list',''],['save','test'],['save','安装前'],['load','encoded'],['delete','encoded']]);
    await p.keyboard.press('Escape');
    assert(!await p.isVisible('#avdShots'));
    assert.deepEqual(errors,[]);
    console.log('本地入口、离线查看、保存互斥、恢复重连、确认与取消、删除通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
