const {chromium} = require('playwright-core');
const assert = require('node:assert/strict');
const {pathToFileURL} = require('node:url');

// 用真实页面和可控顺序的 IPC 回包覆盖跨实例竞态，不连接设备和模型。
(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const page = await browser.newPage({locale:'zh-CN'});
    const errors = [];
    page.on('pageerror', e => errors.push(e.stack));
    await page.addInitScript(() => {
      window.requests = [];
      window.__TAURI_INTERNALS__ = {invoke: async (cmd, args) => {
        if (['agent_state','agent_run','agent_approve','agent_clear','agent_cancel',
          'instance_notes_get','instance_notes_set','pick_file'].includes(cmd)) {
          return new Promise((resolve,reject) => requests.push({cmd,args,resolve,reject}));
        }
        if (cmd === 'list_devices') return window.fakeDevices || [];
        return [];
      }};
    });
    await page.goto(pathToFileURL('src/index.html').href);
    await page.locator('#btnRoleUser').click();
    await page.waitForTimeout(450);
    const result = await page.evaluate(async () => {
      const check = (ok, label) => { if (!ok) throw Error(label); };
      const take = cmd => {
        const i = requests.findIndex(r => r.cmd === cmd);
        check(i >= 0, '缺少请求 ' + cmd);
        return requests.splice(i, 1)[0];
      };
      const tick = () => new Promise(r => setTimeout(r,0));
      const state = (key, task_id, revision=1, running=false) => ({
        key, task_id, revision, running, steps:[], turns:[], goal:key + task_id,
        approval:running ? {nonce:'n'+task_id, impact:key + task_id} : null,
      });
      const choose = async name => { await select(name); return take('agent_state'); };
      const first = await choose('A');
      agentInp.value = 'A草稿';
      addAttachments(['A.png']);
      $('btnPlus').click();
      const picker = take('pick_file');
      const loadA = loadInstanceNotes(false);
      const aNotes = take('instance_notes_get');
      const second = await choose('B');
      check(!agentInp.value && !activeDraft.files.length, 'B 不应看到 A 草稿');
      agentInp.value = 'B草稿';
      addAttachments(['B.png']);
      const loadB = loadInstanceNotes(false);
      take('instance_notes_get').resolve('B提示词');
      await loadB;
      picker.resolve('延迟.png');
      aNotes.resolve('A提示词');
      await loadA;
      check($('notesText').value === 'B提示词' && activeDraft.files.join() === 'B.png', '选择文件及提示词回包归属');
      $('notesText').value = 'B编辑';
      $('notesText').dispatchEvent(new Event('input'));
      const save = saveInstanceNotes(false);
      const write = take('instance_notes_set');
      check(write.args.avd === 'B' && write.args.text === 'B编辑', '提示词保存归属');
      const third = await choose('A');
      third.resolve(state('A',3,3,true));
      await tick();
      first.resolve(state('A',1,99));
      second.resolve(state('B',2,99));
      write.resolve('B保存');
      await save;
      await tick();
      check(agentTaskId === 3 && agentPollTimer && $('apDesc').textContent === 'A3', '切回运行中的 A 后拒绝两份过期状态');
      check(agentInp.value === 'A草稿' && activeDraft.files.join() === 'A.png,延迟.png', '恢复 A 草稿及附件');
      check(!$('notesText').value, 'B 保存回包不能覆盖 A');
      const approval = answerApproval(true);
      const card = take('agent_approve');
      check(card.args.nonce === 'n3' && card.args.taskId === 3 && card.args.avd === 'A', '审批绑定任务');
      const stop = stopAgentTask();
      const cancel = take('agent_cancel');
      check(cancel.args.taskId === 3 && cancel.args.avd === 'A', '打断绑定任务');
      (await choose('B')).resolve(state('B',4,1,true));
      await tick();
      cancel.reject(Error('旧请求'));
      card.resolve();
      await Promise.all([stop,approval]);
      check(!stopPending && approvalNonce === 'n4' && $('agentApprove').style.display !== 'none', '过期审批和打断不能修改 B');
      const poll = pollAgentState();
      take('agent_state').resolve(state('B',4,2));
      await poll;
      check(!agentPollTimer, '任务结束停止轮询');
      const clear = runSlash('/clear');
      const removal = take('agent_clear');
      check(removal.args.avd === 'B' && removal.args.taskId === 4, '清空绑定任务');
      (await choose('A')).resolve(state('A',3,4));
      removal.resolve();
      await clear;
      await tick();
      check(agentTaskId === 3 && userBubbleText === 'A3', '迟到的清空不能清掉 A');
      running.A = 'fake-serial';
      agentModelId = 'mock';
      const send = sendAgentCmd();
      const run = take('agent_run');
      check(run.args.files.length === 2 && run.args.goal === 'A草稿', '发送使用原草稿快照');
      agentInp.value = '下一条';
      addAttachments(['新附件']);
      delete running.A;
      (await choose('B')).resolve(state('B',5));
      run.resolve(6);
      await send;
      await tick();
      check(agentInp.value === 'B草稿' && activeDraft.files.join() === 'B.png' && !agentPollTimer, '发送返回时不干扰 B');
      (await choose('A')).resolve(state('A',6));
      await tick();
      check(agentInp.value === '下一条' && activeDraft.files.join() === '新附件', '等待发送期间的新草稿保留');
      running.A = 'fake-serial';
      const failed = sendAgentCmd();
      take('agent_run').reject(Error('模拟失败'));
      await failed;
      take('agent_state').resolve(state('A',6));
      await tick();
      check(agentInp.value === '下一条' && activeDraft.files.join() === '新附件', '启动失败恢复草稿');
      delete running.A;
      const mobile = (avd,id) => ({kind:'usb', model:'Pixel', avd, state:'device', serial:id, session_key:'phone-'+id});
      window.fakeDevices = [mobile('Pixel','one'), mobile('Pixel (two)','two')];
      await refresh(true);
      // 跳过投屏，只模拟选中第二台后第一台断开导致的重命名。
      selected = 'Pixel (two)';
      selectedPhysicalKey = findInst(selected).sessionKey;
      onAgentKeyChange(currentKey());
      take('agent_state').resolve(state('phone-two',7));
      window.fakeDevices = [mobile('Pixel','two')];
      await refresh(true);
      check(currentSerial() === 'two' && currentKey() === 'phone-two' && selected === 'Pixel', '同型号重排后保持原设备');
      window.fakeDevices = [mobile('Pixel','one')];
      await refresh(true);
      check(!currentKey() && !agentTaskId && !currentSerial(), '同名替换不会自动切给另一台设备');
      return '真机重排、失败恢复、切换、迟到回包、轮询恢复、草稿附件、提示词、审批、打断、清空及发送隔离通过';
    });
    assert.deepEqual(errors, []);
    console.log(result);
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
