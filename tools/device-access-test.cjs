// 仅用模拟 IPC 检查感知授权和设备归属，不调用真实 ADB。
const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1220,height:790}});
    p.setDefaultTimeout(3500);
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    await p.addInitScript(()=>{
      window.actions=[];
      window.statusMock={socket:false,capabilities:{root:'unavailable',shell:true,installed:false,enabled:false}};
      window.__TAURI_INTERNALS__={invoke:async(cmd,a)=>{
        if(cmd==='probe_env') return {mem_gb:16,images:[],image_count:0};
        if(cmd==='ui_update'){
          actions.push([cmd,a.avd,a.serial,a.confirmed]);
          if(window.delayUpdate)return 'later';
          statusMock.capabilities.version_code=3;
          statusMock.capabilities.version_name='1.2';
          return 'updated';
        }
        if(cmd==='ui_status') return statusMock;
        if(cmd==='ui_disable'||cmd==='ui_enable'){
          actions.push([cmd,a.avd,a.serial,a.confirmed]);
          if(window.fail) throw Error('请手动开启无障碍服务');
          statusMock.socket=statusMock.capabilities.enabled=cmd==='ui_enable';
          statusMock.capabilities.installed=true;
        }
        if(cmd==='create_avd') actions.push(a.spec.install_helper);
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(350);
    await p.evaluate(async()=>{
      openConfig('new');
      $('inpName').value='mock-new';
      $('swCfgHelper').click();
      await doCreate(false);
      openConfig('new');
      $('inpName').value='mock-on';
      await doCreate(false);
      selected='remote-01';running[selected]='mock';
      await refreshSense();
    });
    const calls=()=>p.evaluate(()=>actions);
    assert.deepEqual(await calls(),[false,true]);
    assert.equal(await p.textContent('#senseTx'),'基础感知 · 可增强');
    await p.click('#sense');
    await p.waitForSelector('#senseApply:enabled');
    assert.match(await p.textContent('#senseExplain'),/helper.apk.*无障碍/);
    assert.match(await p.textContent('#senseCaps'),/Root 权限不可用/);
    await p.click('#senseCancel');
    await p.evaluate(()=>refreshSense());
    assert.equal((await calls()).length,2);
    assert.equal(await p.textContent('#senseTx'),'基础感知');
    await p.click('#sense');
    await p.click('#senseApply');
    await p.waitForFunction(()=>$('senseTx').textContent==='增强感知');
    assert.deepEqual((await calls())[2],['ui_enable','remote-01','mock',true]);
    await p.click('#sense');
    await p.click('#senseApply');
    await p.waitForFunction(()=>$('senseTx').textContent==='基础感知');
    assert.equal((await calls())[3][0],'ui_disable');
    await p.click('#sense');
    await p.waitForSelector('#senseApply:enabled');
    assert.equal(await p.textContent('#senseApply'),'启用增强感知');
    await p.evaluate(()=>{window.fail=true;});
    await p.click('#senseApply');
    await p.waitForFunction(()=>$('senseResult').textContent.includes('手动'));
    await p.click('#senseCancel');
    await p.click('#sense');
    await p.waitForSelector('#senseApply:enabled');
    await p.evaluate(()=>{running[selected]='new-device';$('senseApply').click();});
    assert.equal((await calls()).length,5);
    await p.evaluate(async()=>{
      window.fail=false;
      statusMock={socket:true,release:{code:3,name:'1.2'},capabilities:{installed:true,enabled:true,version_code:2,version_name:'1.1'}};
      checkLocalHelpers([{avd:selected,kind:'remote',serial:'new-device'},{avd:'phone',kind:'usb',serial:'usb'}]);
      await refreshSense();
    });
    assert.equal((await calls()).length,5);
    await p.click('#sense');
    assert.match(await p.textContent('#senseCaps'),/v1.1更新至 v1.2/);
    await p.click('#senseUpdate');
    await p.waitForFunction(()=>!sensePanel.open);
    assert.deepEqual((await calls())[5],['ui_update','remote-01','new-device',true]);
    await p.click('#sense');
    await p.waitForSelector('#senseApply:enabled');
    assert.equal(await p.locator('#senseUpdate').count(),0);
    await p.click('#senseCancel');
    await p.evaluate(async()=>{
      window.localList=[{avd:'local',kind:'emulator',serial:'emulator-5000'}];
      window.delayUpdate=true;
      checkLocalHelpers(localList);
      checkLocalHelpers(localList);
    });
    await p.waitForFunction(()=>!senseBusy.size);
    await p.evaluate(()=>{
      checkLocalHelpers(localList);
      window.delayUpdate=false;
      helperChecks.get('emulator-5000').next=0;
      checkLocalHelpers(localList);
    });
    await p.waitForFunction(()=>!senseBusy.size);
    await p.evaluate(()=>checkLocalHelpers(localList));
    assert.deepEqual((await calls()).slice(6),Array(2).fill(['ui_update','local','emulator-5000',false]));
    assert.deepEqual(errors,[]);
    console.log('首次安装开关、设备能力、取消、启停、手动授权提示与跨设备保护通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
