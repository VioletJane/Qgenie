// 真实舞台，模拟 IPC、投屏和宿主剪贴板。无需启动设备。
const { chromium } = require('playwright-core');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');

(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const page = await browser.newPage({locale:'zh-CN'});
    const errors = [];
    page.on('pageerror', e => errors.push(e.stack));
    await page.addInitScript(() => {
      window.calls = [];
      window.events = {};
      window.clip = [];
      Object.defineProperty(navigator,'clipboard',{value:{writeText:async t=>clip.push(t)}});
      window.WebSocket = class { constructor(url) { this.url = url; } close() {} };
      window.__TAURI__ = {
        event:{ listen:async (k,fn) => { events[k] = fn; return () => {}; } },
        core:{ invoke:async (cmd,args) => {
          calls.push({cmd,...args});
          if (cmd === 'start_stream') {
            if (window.delay) return new Promise(resolve => { window.resume = () => resolve(args.streamId); });
            if (window.fallback) throw Error(typeof fallback === 'string' ? fallback : '模拟截图模式');
            return args.streamId;
          }
          if (cmd === 'agent_state') return {key:args.avd,task_id:7,revision:1,running:false};
          if (cmd === 'stream_ws_info') return {port:12345,token:'mock'};
          if (cmd === 'stream_alive') return true;
          if (cmd === 'device_health') return window.mockHealth || {};
          if (cmd === 'preview_once') {
            const cv=document.createElement('canvas');cv.width=300;cv.height=620;
            return cv.toDataURL();
          }
          if (cmd === 'list_devices') return window.devicesMock || [];
          return [];
        }}
      };
    });
    await page.goto(pathToFileURL('src/index.html').href);
    await page.locator('#btnRoleUser').click();
    await page.waitForTimeout(450);
    await page.evaluate(async () => {
      const check = (v,label) => { if (!v) throw Error(label); };
      const tick = () => new Promise(r => setTimeout(r,0));
      const send = (k,payload) => events[k]({payload});
      const last = cmd => calls.filter(c => c.cmd === cmd).at(-1);
      const cv = $('screenCanvas'), k = $('kbdSink');
      const pointer = (type,x) => cv.dispatchEvent(new PointerEvent(type,{pointerId:9,clientX:x,clientY:42}));
      const input = text => { k.value = text; k.dispatchEvent(new Event('input')); };
      running = {A:'usb-one',B:'usb-two'};
      window.devicesMock = Object.entries(running).map(([avd,serial])=>({avd,serial,kind:'emulator',state:'device'}));
      window.delay = true;
      const slow = select('A');
      await tick();
      const old = last('start_stream');
      check(old?.avd === 'A', '连接带原实例标识');
      pointer('pointerdown',20);
      pointer('pointerup',20);
      check(!last('touch'), '投屏尚未就绪不能发送输入');
      window.delay = false;
      await select('B');
      const current = streamArgs(stageLink);
      window.resume();
      await slow;
      check(liveStage()?.serial === 'usb-two' && last('stop_stream').streamId === old.streamId, '旧投屏迟到只能清理自己');
      check(streamWs.url.includes('usb-two%40'+current.streamId), '音视频订阅隔离');
      pointer('pointerdown',40);
      pointer('pointermove',90);
      pointer('pointermove',100);
      input('hello');
      check(last('sc_text')?.streamId === current.streamId, '输入跟随连接');
      const stale = last('touch');
      const staleSocket = streamWs.onmessage;
      const mounting = startUhid(stageLink);
      await select('A');
      const a = streamArgs(stageLink);
      pointer('pointerup',100);
      input('旧输入');
      check(last('touch')?.action === 3 && last('touch').streamId === stale.streamId && !movePending && !pointerStart, '手势取消只发回原连接');
      check(!last('sc_clipboard') && !sinkLink, '旧输入不能落到新设备');
      staleSocket({data:new Uint8Array([8,0,0,0,20,0,0,0,10]).buffer});
      send('sc-lost',current);
      send('sc-clipboard',{...current,text:'后台'});
      send('sc-clipboard',{...a,text:'当前'});
      check(clip.join() === '当前' && liveStage(), '后台剪贴板和断流隔离');
      const acts = [];
      SURF.overlays.set('mock',{el:{contentWindow:{postMessage:m=>{if(m.type==='act') acts.push(m.data);}}}});
      const action = {serial:a.serial,instance:'A',task_id:7,shape:'flash',kind:'screenshot'};
      send('agent-act',{...action,serial:'usb-two'});
      send('agent-act',{...action,task_id:6});
      send('agent-act',{source:'plugin',serial:'usb-two',shape:'flash'});
      check(!acts.length && !$('agentLayer').childElementCount,'后台动作不能污染舞台或插件');
      send('agent-act',action);
      send('agent-act',{source:'plugin',serial:a.serial,shape:'flash'});
      check(acts.length === 2 && acts.every(e=>e.serial === a.serial),'前台动作按设备转发');
      SURF.overlays.delete('mock');
      await attach('A','opts');
      send('sc-lost',a);
      send('sc-clipboard',{...a,text:'旧连接'});
      check(liveStage() && stageLink.streamId !== a.streamId && clip.join() === '当前', '同设备重连拒绝旧事件');
      const active = stageLink;
      await stop('B');
      check(stageLink === active && liveStage(), '关闭后台实例不解绑当前舞台');
      window.fallback = true;
      await attach('A','opts');
      check(stageLink.retryTimer && !last('start_preview'), '桌面失败不连续截图');
      const preview = streamArgs(stageLink);
      window.fallback=false;
      await attach('A','retry');
      send('frame',{...preview,data:'data:image/png;base64,AA=='});
      check(!$('screenImg').classList.contains('on'),'旧截图不覆盖新视频');
      // 只接管本用例中的恢复计时器。握手成功、断流和 WebSocket 重连不能各自重置额度。
      const later=window.setTimeout, timers=new Map();
      window.setTimeout=(fn,ms,...args)=>{
        const id=later(fn,ms,...args);
        timers.set(id,{fn,ms});
        return id;
      };
      const fire=async(id,ms)=>{
        const timer=timers.get(id);
        check(timer?.ms===ms,'恢复时限 '+ms);
        clearTimeout(id);
        await timer.fn();
        await tick();
      };
      try {
        await attach('A','opts');
        await tick();
        const first=stageLink;
        markStreamReady(first);
        streamWs.onclose();
        markStreamReady(first);
        check(!first.firstFrame && first.readonly, '重试时旧帧不能重启输入');
        check(first.wsOnly && first.cycle.used===1,'仅重连传输通道');
        await fire(first.retryTimer,1000);
        check(stageLink===first && streamWs,'保留健康 Server');
        streamWs.onclose();
        onScLost('EOF');
        check(!first.wsOnly && first.cycle.used===2,'同次断流不重复计费');
        await fire(first.retryTimer,3000);
        check(stageLink!==first && stageLink.cycle.used===2,'握手成功不重置');
        await fire(stageLink.firstTimer,8000);
        await fire(stageLink.retryTimer,8000);
        onScLost('EOF');
        await tick();
        check(stageLink.mode==='failed' && !stageLink.retryTimer && stageLink.cycle.exhausted,'恢复耗尽');
        check($('screenCanvas').classList.contains('on') && stageLink.cycle.hasImage,'保留最后一帧');
        window.fallback='[fatal] permission denied';
        await attach('A','cast-toggle');
        check(!stageLink.retryTimer && stageLink.cycle.exhausted,'永久错误不重试');
        check(!$('castFault').hidden && $('stagebar').inert && !liveStage(),'中断禁止触摸');
        $('castExplain').click();
        check(!$('castReason').hidden && $('castReason').textContent.includes('permission denied'),'显示原因');
        await $('castRefresh').onclick();
        check(last('preview_once').serial===a.serial && $('castFault').classList.contains('still') && !liveStage(),'单次静态画面只读');
        window.fallback=false;
        check(!$('castBadge').hidden && !$('castRetry').getClientRects().length,'静态画面折叠');
        $('castBadge').click();
        $('castRetry').click();
        await tick();
        check(liveStage() && $('castFault').hidden && !last('start_preview'),'手动重连');
        check($('screenImg').classList.contains('on') && stageLink.readonly,'首帧前保留只读截图');
        markStreamReady(stageLink);
        check(!$('screenImg').classList.contains('on') && !$('stagebar').inert,'首帧后恢复投屏');
        window.fallback='[offline] device offline';
        await attach('A','opts');
        check(!stageLink && castCycle.offline, '明确离线等待上线事件');
        window.fallback=false;
        await attach('A','reclaim');
        stageLink.cycle.until=performance.now()+100;
        onScLost('到达总时限');
        await tick();
        check(stageLink.mode==='failed' && !stageLink.retryTimer,'恢复受共享时限限制');
        await attach('A','opts');
        stageLink.cycle.used=2;
        markStreamReady(stageLink);
        await fire(stageLink.stableTimer,30000);
        check(stageLink.cycle.used===0,'稳定后恢复额度');
        onScLost('取消测试');
        const staleTimer=stageLink.retryTimer;
        await detach();
        await fire(staleTimer,1000);
        check(!stageLink,'主动关闭不复活');
      } finally {window.setTimeout=later;}
      await mounting;
      check(!uhidOn,'迟到的键盘挂载不能激活新设备');
      window.fallback = false;
      await attach(selected,'manual');
      const held = stageLink, count = () => calls.filter(c => c.cmd === 'start_stream').length;
      const before = count();
      window.mockHealth = {state:'unresponsive',generation:0};
      await checkHealth(senseTarget());
      recoverStream(held,'模拟连接断开');
      check(held.healthPaused && held.readonly && !held.retryTimer,'无响应期间停止输入和重试');
      window.mockHealth = {state:'recovering',generation:1};
      await checkHealth(senseTarget());
      check(count()===before,'恢复中不抢跑');
      window.mockHealth = {state:'online',generation:1};
      await checkHealth(senseTarget());
      await tick();
      await checkHealth(senseTarget());
      check(count()===before+1,'系统恢复只重连一次');
      await detach();
    });
    assert.deepEqual(errors,[]);

    // 无 WebCodecs 的浏览器继续使用兼容预览，所有网络请求在本地拦截。
    const web = await browser.newPage({locale:'zh-CN'});
    const calls = [];
    await web.addInitScript(() => {
      window.VideoDecoder = undefined;
      window.WebSocket = class { close() {} };
    });
    await web.route('**/*', route => {
      const path = new URL(route.request().url()).pathname.slice(1);
      if (['index.html','main.js','style.css'].includes(path)) return route.fulfill({path:'src/'+path});
      calls.push(path);
      return route.fulfill({json:{ok:true,data:[],authenticated:true}});
    });
    await web.goto('http://localhost/index.html');
    await web.evaluate(async () => {
      selected='legacy';
      running.legacy='emulator-5500';
      await attach(selected,'manual');
      if (!stageLink?.previewReady) throw Error('兼容预览未启动');
      await detach();
    });
    assert.equal(calls.filter(x=>x==='api/invoke/start_preview').length,1);
    assert(!calls.includes('api/invoke/start_stream'));
    console.log('投屏乱序、手势中断、键盘、剪贴板、动作分发、后台关闭、同设备重连与失败恢复通过');
  } finally { await browser.close(); }
})().catch(e=>{console.error(e);process.exitCode=1;});
