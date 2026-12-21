// HTTP-only browser path, with no Tauri bridge or live device.
const {chromium} = require('playwright-core');
const assert = require('node:assert/strict');
const path = require('node:path');

(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  try {
    const page = await browser.newPage({viewport:{width:640,height:740}});
    const errors = [];
    page.on('pageerror', e=>errors.push(e.message));
    page.setDefaultTimeout(5000);
    await page.addInitScript(()=>{
      window.WebSocket = class {
        static OPEN=1;
        static CONNECTING=0;
        constructor() {
          this.readyState=0;
          setTimeout(()=>{ this.readyState=1; this.onopen?.(); },20);
        }
        close(){ this.readyState=3; this.onclose?.(); }
      };
    });
    let expired = false, minimized = 0;
    const addr='127.0.0.1:15555';
    await page.route('**/*',route=>{
      const file = new URL(route.request().url()).pathname;
      if (file==='/api/auth/status') return route.fulfill({json:{needAuth:true,authenticated:!expired}});
      if (file.startsWith('/api/invoke/')) {
        const cmd=file.split('/').pop();
        if(cmd==="window_is_minimized") minimized++;
        const data={
          env_info:{ok:true,standalone:true,redroidSlots:[1]},
          list_avds:[{kind:'remote',name:'Android',addr,width:720,height:1280,api:31}],
          list_devices:[],redroid_status:{slot:1,address:addr,listening:true},
          plugins_list:{items:[]},agent_statuses:[],agent_state:{turns:[],steps:[]},
        };
        return route.fulfill({json:{ok:true,data:data[cmd]??null}});
      }
      if (['/','/style.css','/main.js','/logo.png'].includes(file))
        return route.fulfill({path:path.resolve('src',file==='/'?'index.html':file.slice(1))});
      return route.fulfill({status:404});
    });
    await page.goto('http://localhost:18765');
    await page.waitForFunction(()=>!!findInst('Android') && webEventWs?.readyState===1);
    assert.equal(await page.evaluate(()=>HWDEC),'no-preference');
    assert.equal(await page.evaluate(()=>!!managedSlot({addr:'127.0.0.1:15556'})),false);
    await page.evaluate(()=>openRedroid(findInst('Android')));
    await page.waitForFunction(()=>$('rdLink').disabled===false);
    assert.equal(await page.innerText('#rdLink'),'连接实例');
    assert.equal(await page.evaluate(()=>$('rdPanel').scrollWidth<=$('rdPanel').clientWidth),true);
    await page.click('#rdClose');
    await page.evaluate(()=>webEventWs.close());
    await page.click('#webOffline');
    await page.waitForFunction(()=>webEventWs?.readyState===1 && $('webOffline').hidden);
    await page.evaluate(()=>{
      Object.defineProperty(document,'hidden',{configurable:true,value:true});
      stageLink={name:'Android',serial:'127.0.0.1:15555',avd:'Android',mode:'stream',streamId:30,cycle:{used:0},firstFrame:true};
      scMode=true;selected='Android';running.Android=stageLink.serial;stageLink.avd=currentKey();
      streamWs=new WebSocket();
      document.dispatchEvent(new Event('visibilitychange'));
    });
    assert.ok(await page.evaluate(()=>stageLink.webPaused && !streamWs && !!webEventWs));
    await page.evaluate(()=>{
      Object.defineProperty(document,'hidden',{configurable:true,value:false});
      document.dispatchEvent(new Event('visibilitychange'));
    });
    assert.ok(await page.evaluate(()=>!stageLink.webPaused && !!streamWs));
    await page.evaluate(()=>{
      canvasOn(true);
      $('placeholder').classList.add('hide');
      uhidOn=false;
      window.tapCanvas=()=>{
        for (const type of ['pointerdown','pointerup'])
          $('screenCanvas').dispatchEvent(new PointerEvent(type,{pointerId:1,clientX:200,clientY:200,button:0,pointerType:'mouse'}));
      };
      tapCanvas();
    });
    const focus=()=>page.evaluate(()=>document.activeElement.id);
    assert.equal(await focus(),'screenCanvas');
    const sent=cmd=>page.waitForRequest(r=>r.url().endsWith('/invoke/'+cmd)).then(r=>r.postDataJSON());
    const arrow=sent('sc_key');
    await page.keyboard.press('ArrowDown');
    await arrow;
    assert.equal(await focus(),'screenCanvas');
    const paste=sent('sc_clipboard');
    await page.evaluate(()=>{
      const dt=new DataTransfer();
      dt.setData('text/plain','粘贴');
      document.activeElement.dispatchEvent(new ClipboardEvent('paste',{clipboardData:dt,cancelable:true}));
    });
    assert.equal((await paste).text,'粘贴');
    const first=sent('sc_text');
    await page.keyboard.press('a');
    assert.equal(await focus(),'kbdSink');
    assert.equal((await first).text,'a');
    const cdp=await page.context().newCDPSession(page);
    const chinese=sent('sc_clipboard');
    await cdp.send('Input.imeSetComposition',{text:'ni',selectionStart:2,selectionEnd:2});
    await cdp.send('Input.insertText',{text:'你'});
    assert.equal((await chinese).text,'你');
    await page.evaluate(()=>tapCanvas());
    assert.equal(await focus(),'screenCanvas');
    await page.evaluate(()=>{ stageLink={...stageLink,streamId:31}; });
    await page.keyboard.press('b');
    assert.equal(await focus(),'screenCanvas');
    await page.evaluate(()=>{clearStreamTimers(stageLink);stopScPoll();scMode=false;stageLink=null;delete running.Android});
    await page.waitForTimeout(1600);
    assert.equal(minimized,0);
    expired=true;
    await page.evaluate(()=>webEventWs.close());
    await page.click('#webOffline');
    await page.waitForSelector('#webAuthMask',{state:'visible'});
    assert.deepEqual(errors,[]);
    console.log('WebUI decoder, slot scope, reconnect and expired session OK');
  } finally { await browser.close(); }
})().catch(e=>{console.error(e);process.exitCode=1});
