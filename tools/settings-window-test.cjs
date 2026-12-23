// 完整管理页与标题栏，模拟桌面 IPC，避免关闭应用或停止设备。
const { chromium } = require('playwright-core');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');
(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',viewport:{width:1280,height:800}});
    const errors = [];
    p.on('pageerror', e => errors.push(e.message));
    p.setDefaultTimeout(3500);
    await p.addInitScript(() => {
      const events = {};
      let max = false;
      window.actions = [];
      window.__TAURI__ = {
        event:{listen:async (name,fn) => {events[name]=fn;return ()=>{};}},
        core:{invoke:async (cmd,args) => {
          if (cmd==='env_info') {
            if(!window.attempts){window.attempts=1;throw Error('offline');}
            return {ok:false};
          }
          if (cmd==='quit_app') {
            actions.push([cmd,args.stopInstances]);
            if (!args.stopInstances.length) throw Error('模拟拒绝');
            return;
          }
          if (['touch','stop_avd'].includes(cmd)) actions.push(cmd);
          if (cmd !== 'win_action') return [];
          if (args.action !== 'is_maximized') actions.push(args.action);
          if (args.action === 'toggle_maximize') max = !max;
          if (args.action === 'close') events['close-requested']({payload:['模拟实例']});
          return max;
        }}
      };
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    const reset = await p.evaluate(() => {
      $('scReset').click();
      return [$('scFps').value, Number($('scBr').value), $('scTouch').classList.contains('on'), $('scNoAnim').classList.contains('on')];
    });
    assert.deepEqual(reset,['60',4,true,true]);
    await p.waitForTimeout(350);
    await p.waitForFunction(()=>$('stageAction').textContent==='重新检测');
    await p.evaluate(()=>$('stageAction').click());
    await p.waitForFunction(()=>$('stageAction').textContent==='组件与路径');
    await p.evaluate(()=>$('stageAction').click());
    await p.waitForFunction(()=>curSet==='device');
    await p.click('#setClose');
    await p.click('#btnSideSettings');
    const settings = p.locator('#setWin.show');
    await settings.waitFor();
    await p.fill('#setQ','代理');
    await p.click('#tbMin');
    await p.click('#tbMax');
    assert.equal(await p.getAttribute('#tbMax','title'),'还原');
    await p.click('#tbMax');
    await p.click('#tbClose');
    assert.equal(await p.textContent('#quitBody'),'「模拟实例」还在运行，是否在退出 Qgenie 时停止实例？');
    if (process.env.QG_EXIT_SHOT) await p.locator('.quit-box').screenshot({path:process.env.QG_EXIT_SHOT});
    await p.click('#quitCancel');
    const drag = async (x,y) => {
      await p.mouse.move(x,y);
      await p.mouse.down();
      await p.mouse.move(x+40,y+8,{steps:8});
      await p.mouse.up();
    };
    await drag(440,12);
    assert.equal(await p.locator('#setMask').count(),0);
    assert.equal(await p.inputValue('#setQ'),'代理');
    assert(await settings.isVisible());
    assert.deepEqual(await p.evaluate(()=>actions),['minimize','toggle_maximize','toggle_maximize','close','start_drag']);
    await p.click('#setMatches button');
    await p.waitForSelector('#paneNetwork.on');
    assert.equal(await p.inputValue('#setQ'),'');
    await p.click('#setClose');
    await settings.waitFor({state:'detached'});
    await p.setViewportSize({width:980,height:640});
    await p.evaluate(()=>openSetWin('general'));
    await p.click('#tbMax');
    assert(await settings.isVisible());
    await p.evaluate(()=>document.documentElement.dataset.web='1');
    assert.equal((await p.locator('#setWin').boundingBox()).y,0);
    const stats = await p.evaluate(() => {
      selected = 'remote-01';
      running[selected] = '192.0.2.1:5555';
      stageLink = {name:selected,avd:currentKey(),serial:currentSerial(),streamId:42};
      scMode = true;
      openScreenSettings();
      const read = () => [document.querySelector('#scLive').textContent,
        document.querySelector('#scFpsNow').textContent, !!document.querySelector('#scSpark path')];
      const results = [read()];
      stageLink.fpsHistory = [30,0];
      syncScreenStats();
      results.push(read());
      stageLink = {...stageLink,streamId:43,fpsHistory:undefined};
      syncScreenStats();
      results.push(read());
      scMode = false;
      stageLink.previewReady = true;
      syncScreenStats();
      results.push(read());
      stageLink = null;
      syncScreenStats();
      results.push(read());
      closeScreenSettings();
      return results;
    });
    assert.deepEqual(stats, [
      ['投屏中','—',false], ['投屏中','0.0 fps',true], ['投屏中','—',false],
      ['截图模式','—',false], ['未连接','—',false],
    ]);
    assert.equal(await p.locator('#scWin .mw-body > .mw-note:first-child').count(),0);
    await p.evaluate(()=>showQuit(['模拟实例']));
    await p.keyboard.press('Escape');
    assert.equal(await p.isVisible('#quitMask'),false);
    await p.evaluate(()=>showQuit(['模拟实例','本地二']));
    await p.click('#quitKeep');
    await p.waitForFunction(()=>$('quitBody').textContent.includes('退出失败'));
    await p.click('#quitAll');
    assert.deepEqual(await p.evaluate(()=>actions.slice(-2)),[['quit_app',[]],['quit_app',['模拟实例','本地二']]]);
    assert.deepEqual(errors,[]);
    console.log('设置页窗口按钮、退出确认、标题栏拖动、返回工作台、窄窗口和 WebUI 全页通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
