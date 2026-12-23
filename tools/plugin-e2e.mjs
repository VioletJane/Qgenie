#!/usr/bin/env node
/**
 * 插件框架端到端回归（P6-1）。
 *
 * 为什么不用 cargo test 做这件事：这条链路要真的起一个 WebView、真的 spawn node、
 * 真的读写 plugins.json。单测里把这三样都 mock 掉，测的就只剩 mock 的假设。
 *
 * 做法：把 QGENIE_HOME 指到一个临时目录，起一个独立的 Qgenie 实例，
 * 本地通过 CDP 调用真实 Tauri 命令。CI 使用 --test-page 从 Git 索引构建独立测试页，
 * 要求 CARGO_TARGET_DIR 指向隔离目录。两种方式共用插件升级与生命周期断言。
 *
 * 用法：
 *   node tools/plugin-e2e.mjs                 # 默认 5 轮
 *   node tools/plugin-e2e.mjs --runs 10
 *   node tools/plugin-e2e.mjs --exe Qgenie-debug.exe --port 9345
 *
 * 退出码 0 = 全部通过；非 0 = 哪一轮哪一步失败（stderr 有具体步骤）。
 */
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import { createHash, generateKeyPairSync, sign, randomBytes } from 'node:crypto';
import assert from 'node:assert/strict';
import path from 'node:path';
import {createServer} from 'node:http';
import process from 'node:process';

const argv = process.argv.slice(2);
const arg = (name, fallback) => {
  const i = argv.indexOf('--' + name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};
const RUNS = Number(arg('runs', '5'));
const PORT = Number(arg('port', '0'));
const embedded = argv.includes('--test-page');
const EXE = path.resolve(arg('exe', 'Qgenie-debug.exe'));

if (!embedded && !fs.existsSync(EXE)) {
  console.error('找不到可执行文件：' + EXE + '\n先 cd src-tauri && cargo build，再复制到根目录');
  process.exit(2);
}

const report = process.env.QG_TEST_REPORT;
// Keep the app profile separate from both the user profile and uploaded diagnostics.
const TMP = fs.mkdtempSync(path.join(fs.realpathSync.native(process.env.RUNNER_TEMP || os.tmpdir()), 'qgenie-e2e-'));
for (const dir of ['data/config','data/webview','instances','images'])
  fs.mkdirSync(path.join(TMP,dir),{recursive:true});
const logFile = path.join(TMP, 'qgenie.log');
const out = fs.openSync(logFile, 'w');
console.log('临时 QGENIE_HOME：' + TMP);
console.log((embedded ? '隔离测试页' : EXE + ' · CDP ' + (PORT || 'auto')) + ' · ' + RUNS + ' 轮');

const draftId = embedded ? 'draft-'+randomBytes(8).toString('hex')+'-1' : 'draft-ab12-1';
const work = path.join(TMP, 'data', 'agent', 'work');
fs.mkdirSync(work, { recursive: true });
fs.writeFileSync(path.join(work, 'apk-' + draftId + '.json'), JSON.stringify({
  progress: { plan: ['示例'], request: '测试工作区' }, sources: {}
}));

const sessions=path.join(TMP,'data','agent','sessions');
const history=path.join(sessions,'test-a');
fs.mkdirSync(history,{recursive:true});
fs.writeFileSync(path.join(history,'current.jsonl'),[
  {t:'turn_start',v:1,at:1,turn:'T',serial:'demo',goal:'已有对话'},
  {t:'step',v:1,at:2,turn:'T',n:0,index:0,kind:'act',status:'done',title:'示例',ms:1,detail:{'工作成果':[{plugin:'demo',id:'example',label:'演示',summary:'完成'}]}},
  {t:'turn_end',v:1,at:3,turn:'T',finished:'done',reply:'已完成',total_ms:1,steps:1}
].map(v=>JSON.stringify(v)).join('\n')+'\n');

const bench=argv.includes('--bench');
const driver = embedded ? await testPage() : null;
const started=performance.now();
const child = spawn(driver?.exe || EXE, [], {
  windowsHide:true,
  cwd: path.dirname(driver?.exe || EXE),
  env: {
    ...process.env,
    QGENIE_HOME: TMP,
    WEBVIEW2_USER_DATA_FOLDER: path.join(TMP,'data','webview'),
    QGENIE_SESSIONS_DIR: sessions,
    // 插件运行时就是当前这个 node：不依赖用户在 PATH 里装没装
    QGENIE_NODE: process.execPath,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: embedded ? '--disable-gpu' : '--remote-debugging-port=' + PORT,
  },
  stdio: ['ignore', out, out],
});
let appExit = null;
let desktop;
child.on('exit', (code) => { appExit = code; });

function stopApp() {
  if (appExit === null) try {
    execFileSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore', windowsHide:true });
  } catch (e) { /* 已经退了 */ }
  try { fs.closeSync(out); } catch (e) {}
}

function cleanup(code) {
  stopApp();
  if (code) {
    try {
      const tail = fs.readFileSync(logFile,'utf8').slice(-8192)
        .replace(/(bearer\s+|(?:token|password|secret)["']?\s*[:=]\s*["']?)[^\s"',}]+/gi,'$1[hidden]');
      console.error('Desktop process log:', tail || '(empty)');
      if (report) {
        fs.mkdirSync(report,{recursive:true});
        fs.writeFileSync(path.join(report,'startup.log'), 'exit='+appExit+'\n'+tail);
      }
    } catch (e) { console.error('Cannot save startup log:',e.message); }
  }
  try { fs.rmSync(TMP, { recursive: true, force: true }); } catch (e) {}
  process.exit(code);
}

async function waitForPage(timeoutMs = 25000) {
  const deadline = Date.now() + timeoutMs;
  let status = 'CDP unavailable';
  const active = path.join(TMP,'data','webview','EBWebView','DevToolsActivePort');
  while (Date.now() < deadline) {
    if (appExit !== null) {
      throw new Error('实例提前退出（exit ' + appExit + '）。'
        + '常见原因：另一个 Qgenie 正在运行，WebView2 数据目录被占用。日志：' + logFile);
    }
    try {
      const port = PORT || Number(fs.readFileSync(active,'utf8').split('\n')[0]);
      if (!Number.isInteger(port) || port<1 || port>65535) throw Error('invalid CDP port');
      const list = await (await fetch(`http://127.0.0.1:${port}/json/list`,{signal:AbortSignal.timeout(1500)})).json();
      status = 'CDP connected, targets: '+list.map(t=>t.type).join(',');
      // Avoid attaching to the transient splash WebView.
      const page = list.find(t => t.type === 'page' && t.webSocketDebuggerUrl &&
        /^https?:\/\/tauri\.localhost\/(?:index\.html)?(?:[?#].*)?$/.test(t.url));
      if (page) return page;
    } catch (e) { status = e.cause?.code || e.code || e.message; }
    await new Promise((r) => setTimeout(r, bench?25:250));
  }
  throw new Error('WebView 启动超时：' + status + ', profile=' + fs.existsSync(path.dirname(active)) + ', portFile=' + fs.existsSync(active));
}

class Cdp {
  constructor(ws) { this.ws = ws; this.id = 0; this.pending = new Map(); }
  static async connect(url) {
    const ws = new WebSocket(url);
    await new Promise((res, rej) => {
      ws.addEventListener('open', res, { once: true });
      ws.addEventListener('error', rej, { once: true });
    });
    const c = new Cdp(ws);
    ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(ev.data);
      const p = c.pending.get(msg.id);
      if (p) { c.pending.delete(msg.id); p(msg); }
    });
    return c;
  }
  send(method, params) {
    const id = ++this.id;
    this.ws.send(JSON.stringify({ id, method, params: params || {} }));
    return new Promise((res) => this.pending.set(id, res));
  }
  async eval(expression) {
    const msg = await this.send('Runtime.evaluate', {
      expression, returnByValue: true, awaitPromise: true, userGesture: true,
    });
    if (msg.result && msg.result.exceptionDetails) {
      const ex = msg.result.exceptionDetails.exception || msg.result.exceptionDetails;
      throw new Error(ex.description || ex.value || JSON.stringify(ex));
    }
    return msg.result && msg.result.result ? msg.result.result.value : undefined;
  }
}

// 独立密钥 + 真实目录、进程与持久化配置，验证跨版本的整个交付路径。
async function upgrade(client) {
  const id='com.example.signed', src=path.join(TMP,'source');
  const inv=(name,args={id})=>embedded ? client.call({name,args}) : client.eval('window.__TAURI_INTERNALS__.invoke('+JSON.stringify(name)+','+JSON.stringify(args)+')');
  const install=async()=>{const {token}=await inv('plugin_install',{src});return inv('plugin_install',{src,confirm:token});};
  const {privateKey}=generateKeyPairSync('ed25519');
  const dir=path.join(TMP,'plugins',id);
  await inv('plugin_create_template',{id:'com.example.original',name:'测试',kind:'tasks'});
  fs.cpSync(path.join(TMP,'plugins','com.example.original'),src,{recursive:true});
  await inv('plugin_uninstall',{id:'com.example.original',keepData:false});
  const manifest=JSON.parse(fs.readFileSync(path.join(src,'manifest.json')));
  const entry=fs.readFileSync(path.join(src,'index.mjs'));
  function pack(version,key=privateKey,repository=42,body=entry) {
    fs.writeFileSync(path.join(src,'manifest.json'),JSON.stringify({...manifest,id,version}));
    fs.writeFileSync(path.join(src,'index.mjs'),body);
    const h=createHash('sha256');
    for(const f of fs.readdirSync(src,{recursive:true}).map(f=>f.replaceAll('\\','/')).sort()){
      if(f==='qgenie.sig'||!fs.statSync(path.join(src,f)).isFile())continue;
      h.update(f).update(Buffer.from([0])).update(createHash('sha256').update(fs.readFileSync(path.join(src,f))).digest());
    }
    const msg='qgenie-plugin-v1\n'+repository+'\n'+h.digest('hex');
    const pub=key.export({format:'jwk'}).x;
    fs.writeFileSync(path.join(src,'qgenie.sig'),JSON.stringify({repository,key:Buffer.from(pub,'base64url').toString('base64'),signature:sign(null,Buffer.from(msg),key).toString('base64')}));
  }
  const row=async()=>(await inv('plugins_list')).items.find(v=>v.id===id);
  pack('1');
  const stale=await inv('plugin_install',{src});
  pack('1.1');
  await assert.rejects(inv('plugin_install',{src,confirm:stale.token}));
  await install();
  await inv('plugin_set_enabled',{id,enabled:true});
  await inv('plugin_rt_call',{id,method:'ui.add',params:{text:'keep'}});
  pack('2',generateKeyPairSync('ed25519').privateKey);
  await assert.rejects(install());
  pack('2',privateKey,43);
  await assert.rejects(install());
  pack('2');
  fs.appendFileSync(path.join(src,'ui.html'),'tampered');
  await assert.rejects(install());
  pack('2',privateKey,42,'process.exit(1)');
  await assert.rejects(install());
  assert.equal((await row()).version,'1.1');
  assert((await inv('plugin_rt_call',{id,method:'ui.list'})).some(item=>item.text==='keep'));
  pack('2');
  await install();
  assert((await row()).enabled);
  pack('1');
  await assert.rejects(install());
  manifest.capabilities=['device.read'];
  pack('3');
  await install();
  assert(!(await row()).enabled);
  await assert.rejects(inv('plugin_set_enabled',{id,enabled:true}));
  assert((await inv('plugin_approval_preview')).upgrade);
  await inv('plugin_approve',{id,caps:['device.read'],scopes:{'device.read':['demo']}});
  await inv('plugin_set_enabled',{id,enabled:true});
  manifest.capabilities.push('fs.write');
  pack('4');
  await install();
  const pre=await inv('plugin_approval_preview');
  assert.deepEqual(pre.need,['fs.write']);
  assert.deepEqual(pre.all[0].scope,['demo']);
  fs.appendFileSync(path.join(dir,'ui.html'),'local');
  pack('5');
  await assert.rejects(install());
  await inv('plugin_uninstall',{id,keepData:false});
  console.log('PASS 签名、来源绑定、启动回滚、数据保留、权限增量与本地修改保护');
}

// Test-only frontend for runners where WebView2 has no debugging port.
async function testPage() {
  const target = process.env.CARGO_TARGET_DIR;
  if (!target || !path.isAbsolute(target) || bench) throw Error('Use a dedicated absolute CARGO_TARGET_DIR for --test-page');
  const checkout = path.join(TMP,'checkout');
  execFileSync('git',['checkout-index','--all','--prefix='+checkout.replaceAll('\\','/')+'/'],{windowsHide:true});
  const dir = path.join(checkout,'src');
  const route = '/'+randomBytes(24).toString('hex');
  let respond, pending;
  const ready = new Promise((resolve,reject)=>{pending={resolve,reject};});
  const server = createServer(async(req,res)=>{
    if(req.method!=='POST' || req.url!==route || !pending ||
        !/^https?:\/\/tauri\.localhost$/.test(req.headers.origin||'')) { console.error('Rejected unexpected test response'); return res.writeHead(403).end(); }
    res.setHeader('Access-Control-Allow-Origin',req.headers.origin);
    try {
      let raw='';
      req.setEncoding('utf8');
      for await (const chunk of req) {
        raw+=chunk;
        if(raw.length>(4<<20)) throw Error('Unexpected test response size');
      }
      const msg=JSON.parse(raw);
      const reply=pending;
      pending=null;
      respond=res;
      if (msg.error!==undefined) reply.reject(Error(msg.error));
      else reply.resolve(msg.value);
    } catch (e) { console.error(e.message); res.writeHead(400).end(); }
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const url='http://127.0.0.1:'+server.address().port+route;
  const cycles=Array.from({length:RUNS},(_,i)=>'()=>'+cycleScript(i)).join(',\n');
  const script=`window.addEventListener('load',async()=>{
    const invoke=(name,args)=>window.__TAURI_INTERNALS__.invoke(name,args);
    if(!document.getElementById('cmdInput') ||
       !(await invoke('workshop_list')).some(d=>d.id===${JSON.stringify(draftId)}))return;
    const cycles=[${cycles}];
    let result={value:true};
    for (;;) {
      const reply=await fetch(${JSON.stringify(url)},{method:'POST',body:JSON.stringify(result)});
      if(!reply.ok)return;
      const {name,args,cycle}=await reply.json();
      try {
        if(cycle!==undefined) result={value:await cycles[cycle]()};
        else if(/^(plugins_list|plugin_(create_template|install|uninstall|set_enabled|rt_call|approval_preview|approve))$/.test(name))
          result={value:await invoke(name,args)};
        else throw Error('Unexpected test command');
      } catch(e) {result={error:String(e)};}
    }
  });`;
  fs.writeFileSync(path.join(dir,'test.js'),script);
  fs.appendFileSync(path.join(dir,'index.html'),'<script src="test.js"></script>');
  execFileSync('cargo',['build','--locked','--manifest-path','src-tauri/Cargo.toml','--bin','qgenie'],{
    cwd:checkout,windowsHide:true,stdio:'inherit'
  });
  const exe=path.join(target,'debug','qgenie.exe');
  console.log('Test page built:',exe);
  setTimeout(()=>{console.error('Desktop test page timed out');cleanup(1);},120000).unref();
  return {exe,ready,call:command=>new Promise((resolve,reject)=>{
    pending={resolve,reject};
    respond.end(JSON.stringify(command));
  })};
}

// 一轮完整生命周期。所有断言在页面里做，失败时把步骤名带回来。
function cycleScript(i) {
  const id = 'com.example.e2e' + i;
  const script = `(async () => {
    const invoke = (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke)
      ? window.__TAURI__.core.invoke.bind(window.__TAURI__.core)
      : (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args || {}, {});
    const id = ${JSON.stringify(id)};
    const step = [];
    const mark = (s) => step.push(s);
    const inv = async (cmd, args) => {
      let timeout;
      try {
        return await Promise.race([invoke(cmd,args),new Promise((_,reject)=>{
          timeout=setTimeout(()=>reject(Error('等待超时 '+cmd+'，已过 '+step.join(' → '))),15000);
        })]);
      } finally { clearTimeout(timeout); }
    };
    const must = (cond, why) => { if (!cond) throw new Error(why + '（已过：' + step.join(' → ') + '）'); };
    try {
      mark('workshop');
      const workshop='com.qgenie.workshop';
      const findWorkshop=async()=> (await inv('plugins_list')).items.find(p=>p.id===workshop);
      const seeded=await findWorkshop();
      must(seeded?.enabled && seeded.official && !seeded.error,'应用工坊未正确预装');
      await inv('plugin_set_enabled',{id:workshop,enabled:false});
      must(!(await findWorkshop()).enabled,'工坊未停用');
      await inv('plugin_set_enabled',{id:workshop,enabled:true});
      must((await findWorkshop()).enabled,'工坊未启用');
      mark('workspace');
      const drafts = await inv('workshop_list');
      const project = ${JSON.stringify(draftId)};
      must(drafts.length===1 && drafts[0].id===project,'隔离工坊应只有测试草稿');
      const avd='test-a', state=()=>inv('agent_state',{avd});
      let taskId=(await state()).task_id;
      await inv('agent_workspace',{avd,taskId,project});
      must((await state()).workspace?.id===project,'关联没有生效');
      must(!(await inv('agent_state',{avd:'test-b'})).workspace,'关联跨实例泄漏');
      mark('session');
      const archive=await inv('agent_clear',{avd,taskId});
      const fresh=await state();
      must(archive&&!fresh.workspace&&!fresh.turns.length,'新会话必须为空');
      const preview=await inv('agent_archive_turns',{avd,archive});
      must(preview[0].artifacts[0].id==='example','历史成果缺失');
      await inv('agent_clear',{avd,taskId:fresh.task_id,archive});
      const restored=await state();
      must(restored.workspace?.id===project&&restored.turns[0].goal==='已有对话','会话或工作区未恢复');
      taskId=restored.task_id;
      await inv('agent_workspace',{avd,taskId,project:null});
      must(!(await state()).workspace,'解除关联失败');
      mark('create');
      await inv('plugin_create_template', { id, name: 'E2E ' + ${i}, kind: 'tasks' });
      let list = await inv('plugins_list');
      let p = list.items.find((x) => x.id === id);
      must(p && !p.error, '模板生成后清单不合法：' + (p && p.error));

      mark('enable');
      await inv('plugin_set_enabled', { id, enabled: true });
      list = await inv('plugins_list');
      p = list.items.find((x) => x.id === id);
      must(p && p.enabled, '启用后列表里仍是关闭状态');

      mark('call');
      const added = await inv('plugin_rt_call', { id, method: 'ui.add', params: { text: 'e2e-' + ${i} } });
      must(added && added.ok, 'ui.add 没返回 ok：' + JSON.stringify(added));
      const items = await inv('plugin_rt_call', { id, method: 'ui.list', params: {} });
      must(Array.isArray(items) && items.some((x) => x.text === 'e2e-' + ${i}), 'store 里读不回刚才写的任务');

      mark('disable');
      await inv('plugin_set_enabled', { id, enabled: false });
      const running = await inv('plugin_rt_running');
      const ledger = await inv('plugin_rt_ledger');
      must(!running.includes(id), '禁用后进程还在跑');
      must(!(ledger[id] || []).length, '禁用后账本没清空：' + JSON.stringify(ledger[id]));

      mark('uninstall');
      await inv('plugin_uninstall', { id, keepData: false });
      list = await inv('plugins_list');
      must(!list.items.some((x) => x.id === id), '卸载后列表里还有它');
      return { ok: true, steps: step };
    } catch (e) {
      return { ok: false, error: String((e && e.message) || e), steps: step };
    }
  })()`;
  return script;
}

async function cycle(client, i) {
  const r = embedded ? await client.call({cycle:i}) : await client.eval(cycleScript(i));
  if (!r || !r.ok) throw new Error(r ? r.error : '页面没有返回结果');
  return r.steps;
}

(async () => {
  try {
    const cdp = driver || await Cdp.connect((await waitForPage()).webSocketDebuggerUrl);
    if (report && !driver) desktop = cdp;
    // 确认页面里的宿主 API 已就绪，避免第一轮撞上初始化。
    // 官方全局 API 不一定开（main.js 就有内部 IPC 回退），两条都认。
    let ipc = driver ? await driver.ready : false;
    for (let i = 0; i < 80 && !ipc; i++) {
      ipc = await cdp.eval("document.readyState === 'complete' && !!document.getElementById('cmdInput') && (!!(window.__TAURI__ && window.__TAURI__.core) || !!(window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke))");
      if (!ipc) await new Promise((r) => setTimeout(r, 100));
    }
    if (!ipc) throw new Error('页面里没有可用的 IPC 通道');
    if(bench){
      const ready=Math.round(performance.now()-started);
      await new Promise(r=>setTimeout(r,2500));
      const sample=execFileSync('pwsh.exe',['-NoProfile','-Command',[
        '$ids=@('+child.pid+')',
        '$all=Get-CimInstance Win32_Process',
        // Windows retains the old parent PID even after that PID has been recycled.
        '$born=@{};foreach($proc in $all){$born[$proc.ProcessId]=$proc.CreationDate}',
        'for($i=0;$i -lt 4;$i++){$ids+=@($all|Where-Object {$_.ParentProcessId -in $ids -and $_.ProcessId -notin $ids -and $_.CreationDate -ge $born[$_.ParentProcessId]}|Select-Object -ExpandProperty ProcessId)}',
        '$p=Get-Process -Id $ids -ErrorAction SilentlyContinue',
        '$cpu=($p|Measure-Object CPU -Sum).Sum',
        '$mem=($p|Measure-Object WorkingSet64 -Sum).Sum',
        'Start-Sleep -Seconds 3',
        '$delta=((Get-Process -Id $p.Id -ErrorAction SilentlyContinue|Measure-Object CPU -Sum).Sum-$cpu)',
        'ConvertTo-Json -Compress @{names=@($p.ProcessName);count=$p.Count;rssMB=[Math]::Round($mem/1MB,1);cpuMs=[Math]::Round(1000*$delta)}'
      ].join(';')],{windowsHide:true,encoding:'utf8'});
      console.log('BENCH '+JSON.stringify({ready,...JSON.parse(sample)}));
      cleanup(0);
    }
    console.log('IPC 通道已就绪');
    // Local ctl credentials must never grant the desktop's entire RPC surface.
    const endpointPath=path.join(TMP,'data','config','ctl.json');
    for(let wait=0;wait<40 && !fs.existsSync(endpointPath);wait++) await new Promise(r=>setTimeout(r,50));
    if(!fs.existsSync(endpointPath)) throw Error('Qgenie 热通道端点未就绪');
    const endpoint=JSON.parse(fs.readFileSync(endpointPath,'utf8'));
    const base='http://127.0.0.1:'+endpoint.port;
    const auth={Authorization:'Bearer '+endpoint.token};
    const pong=await fetch(base+'/api/ctl/ping',{headers:auth});
    if(!pong.ok || !(await pong.json()).ok)throw Error('本地热通道连接失败');
    for(const prefix of ['ctl','invoke']){
      const response=await fetch(base+'/api/'+prefix+'/app_ready',{method:'POST',headers:auth,body:'{}'});
      if((await response.json()).ok!==false)throw Error('外部请求进入了桌面 RPC');
    }
    await upgrade(cdp);
    for (let i = 0; i < RUNS; i++) {
      const t0 = Date.now();
      const watchdog = setTimeout(()=>{console.error("WebView 未返回测试结果",logFile);cleanup(1);},45000);
      const steps = await cycle(cdp, i);
      clearTimeout(watchdog);
      console.log(`  ✔ 第 ${i + 1}/${RUNS} 轮通过（${steps.join(' → ')}，${Date.now() - t0}ms）`);
    }
    console.log('PASS：' + RUNS + ' 轮全部通过，没有残留');
    cleanup(0);
  } catch (e) {
    console.error('FAIL：' + (e && e.message ? e.message : e));
    if (desktop) {
      try {
        const shot = await Promise.race([desktop.send('Page.captureScreenshot'), new Promise(resolve=>setTimeout(resolve,2000))]);
        if (shot?.result?.data) {
          fs.mkdirSync(report,{recursive:true});
          fs.writeFileSync(path.join(report,'desktop.png'),shot.result.data,'base64');
        }
      } catch (err) { console.error('Screenshot unavailable:',err.message); }
    }
    cleanup(1);
  }
})();
