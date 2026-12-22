// 真实 Chromium 组词事件 + 可控的 WebView 事件顺序。仅记录本地模拟 IPC。
const {chromium} = require('playwright-core');
const {pathToFileURL} = require('node:url');
const assert = require('node:assert/strict');

(async () => {
  const browser = await chromium.launch({channel:'chrome',headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',viewport:{width:1280,height:850}});
    const errors = [];
    p.on('pageerror',e=>errors.push(e.stack));
    await p.addInitScript(()=>{
      window.calls = [];
      window.opts = {uhid:true,readonly:false,max_size:1080,max_fps:0,bitrate:8000000};
      window.starts = 0;
      window.__TAURI_INTERNALS__ = {invoke:async (cmd, args)=>{
        if (['uhid_key','sc_key','sc_text','sc_clipboard','agent_run','agent_clear'].includes(cmd)) {
          calls.push({cmd,...args});
        }
        if (cmd === 'stream_opts_get') return {...opts};
        if (cmd === 'stream_opts_set') {
          opts.uhid=args.uhid;
          opts.readonly=args.readonly;
          return {...opts};
        }
        if (cmd === 'uhid_start') starts++;
        if (cmd === window.fail) throw Error('模拟设备不支持');
        if (cmd === 'list_devices') return [{avd:'A',serial:'mock',kind:'emulator',state:'device'}];
        if (cmd === 'agent_state') return {key:args.avd,task_id:1,revision:1,running:false};
        if (cmd === 'stream_alive') return true;
        if (cmd === 'agent_run') return 2;
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(450);
    await p.evaluate(()=>{
      selected='A';
      running.A='mock';
      onAgentKeyChange('A');
      agentModelId='mock';
      window.connectMock = id=>{
        stageLink={serial:'mock',avd:'A',name:'A',streamId:id,mode:'stream'};
        scMode=true;
        canvasOn(true);
        $('placeholder').classList.add('hide');
      };
      connectMock(41);
      window.sink=$('kbdSink');
      window.key=(el,key,extra={})=>el.dispatchEvent(new KeyboardEvent('keydown',{key,bubbles:true,cancelable:true,...extra}));
      window.ime=(el,type,data)=>el.dispatchEvent(new CompositionEvent(type,{data,bubbles:true}));
      window.input=(v,type='insertText')=>{
        sink.value=v;
        sink.dispatchEvent(new InputEvent('input',{inputType:type,data:v,bubbles:true}));
      };
    });
    const cdp = await p.context().newCDPSession(p);
    const compose = text=>cdp.send('Input.imeSetComposition',{text,selectionStart:text.length,selectionEnd:text.length});
    const commit = text=>cdp.send('Input.insertText',{text});
    const take = async ()=>{
      await p.waitForTimeout(25);
      return p.evaluate(()=>calls.splice(0));
    };
    const rect=await p.locator('#screenCanvas').boundingBox();
    const x=Math.floor(rect.x+rect.width/2), y=Math.floor(rect.y+rect.height/2);
    await p.mouse.click(x,y);
    assert(await p.evaluate(([x,y])=>{
      const r=sink.getBoundingClientRect();
      return document.activeElement===sink && Math.abs(r.x-x)<1 && Math.abs(r.y-y)<1;
    },[x,y]),'隐藏输入框跟随点击');
    for (const enabled of [false,true]) {
      await p.evaluate(v=>{uhidOn=v;},enabled);
      await compose('ni');
      await compose('nihao');
      assert.equal(await p.evaluate(()=>sink.value),'nihao');
      await p.evaluate(()=>{
        for (const k of ['n',' ','Enter','Backspace','Escape','ArrowDown','1']) {
          if (!key(sink,k)) throw Error('选词按键被阻断');
        }
      });
      assert.deepEqual(await take(),[], '组词中不转发');
      await commit('你好');
      assert.deepEqual(await take(),[{cmd:'sc_clipboard',serial:'mock',streamId:41,text:'你好',paste:true}]);
      await compose('quxiao');
      await compose('');
      assert.deepEqual(await take(),[], '取消不发送');
      await p.keyboard.press('a');
      await p.keyboard.press('Enter');
      const normal=await take();
      assert.deepEqual(normal.map(c=>c.cmd),enabled?['uhid_key','uhid_key']:['sc_text','sc_key']);
    }

    await p.evaluate(()=>{
      key(sink,'a',{keyCode:229});
      key(sink,'Enter',{isComposing:true});
      for (let i=0;i<2;i++) {
        ime(sink,'compositionstart','');
        input('zhong','insertCompositionText');
        ime(sink,'compositionend','中');
        input('中');
        key(sink,'Enter');
      }
    });
    assert.deepEqual((await take()).map(c=>c.text),['中','中'],'同一提交去重，连续相同字不丢失');
    await compose('test');
    await p.evaluate(()=>sink.blur());
    assert.deepEqual(await take(),[],'失焦不发送未确认文本');
    await p.evaluate(async ()=>{
      focusSink(200,300);
      ime(sink,'compositionstart','');
      input('old','insertCompositionText');
      await detach();
      connectMock(42);
      focusSink(260,380);
      ime(sink,'compositionend','旧');
      input('旧','insertFromComposition');
    });
    assert.deepEqual(await take(),[],'旧连接的候选词不进入新连接');
    await compose('xin');
    await commit('新');
    assert.deepEqual((await take()).map(c=>[c.streamId,c.text]),[[42,'新']]);
    await p.evaluate(()=>{
      const dt=new DataTransfer();
      dt.setData('text/plain','主动粘贴');
      sink.dispatchEvent(new ClipboardEvent('paste',{clipboardData:dt,cancelable:true}));
    });
    assert.deepEqual((await take()).map(c=>c.text),['主动粘贴']);

    await p.locator('#cmdInput').focus();
    await compose('nihao');
    await p.evaluate(()=>{key(agentInp,'Enter'); key(agentInp,'Tab');});
    await commit('你好');
    await p.evaluate(()=>{key(agentInp,'Enter',{keyCode:229});});
    assert.deepEqual(await take(),[],'确认候选词不能发送聊天消息');
    assert.equal(await p.locator('#cmdInput').inputValue(),'你好');
    await p.keyboard.press('Shift+Enter');
    assert.equal(await p.locator('#cmdInput').inputValue(),'你好\n');
    await p.keyboard.press('Enter');
    assert.deepEqual((await take()).map(c=>[c.cmd,c.goal]),[['agent_run','你好']]);
    await p.evaluate(()=>{
      agentInp.value='原草稿';
      ime(agentInp,'compositionstart','');
      agentInp.value='/clear';
      key(agentInp,'Enter');
      selected='B';
      onAgentKeyChange('B');
      ime(agentInp,'compositionend','旧');
      selected='A';
      onAgentKeyChange('A');
    });
    assert.deepEqual(await take(),[],'输入法不能误执行斜杠命令');
    assert.equal(await p.locator('#cmdInput').inputValue(),'原草稿');
    // 旧布尔配置继续有效。编辑设置时不得改变当前连接的键盘。
    await p.evaluate(()=>{uhidOn=false; openScreenSettings();});
    const mode=p.locator('#scInputMode');
    await p.waitForFunction(()=>$('scInputMode').value==='uhid');
    await p.click('#scRo');
    assert(await mode.isDisabled());
    await p.click('#scRo');
    assert.equal(await mode.inputValue(),'uhid');
    await mode.selectOption('host');
    await p.click('#scApply');
    assert.equal(await p.evaluate(()=>opts.uhid),false);
    await p.evaluate(()=>openScreenSettings());
    await p.waitForFunction(()=>$('scInputMode').value==='host');
    await mode.selectOption('uhid');
    await p.click('#scApply');
    assert.equal(await p.evaluate(()=>opts.uhid),true);
    await p.evaluate(async ()=>{
      connectMock(43);
      stageLink.readonly=true;
      await startUhid(stageLink);
    });
    await p.mouse.click(x,y);
    assert.deepEqual(await p.evaluate(()=>[starts,document.activeElement===sink]),[0,false]);
    await p.evaluate(async ()=>{
      connectMock(44);
      window.fail='uhid_start';
      await startUhid(stageLink);
      focusSink(210,300);
    });
    assert.match(await p.locator('#scInputStatus').textContent(),/临时回退/);
    assert.match(await p.locator('#stageToastText').textContent(),/电脑输入法/);
    await p.keyboard.press('a');
    assert.deepEqual((await take()).map(c=>c.cmd),['sc_text']);
    await p.evaluate(async ()=>{
      connectMock(45);
      window.fail='uhid_key';
      await startUhid(stageLink);
      focusSink(210,300);
    });
    assert.match(await p.locator('#scInputStatus').textContent(),/设备键盘（UHID）/);
    await p.keyboard.press('b');
    await p.keyboard.press('c');
    assert.deepEqual((await take()).map(c=>c.cmd),['uhid_key','sc_text'],'按键失败不重发，后续走普通通道');
    assert.equal(await p.evaluate(()=>opts.uhid),true,'回退不改偏好');
    assert.deepEqual(errors,[]);
    console.log('组词确认与取消、候选位置、两种按键路径、粘贴、重复字、切台失焦、聊天、模式保存、只读、连接与按键失败回退通过');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
