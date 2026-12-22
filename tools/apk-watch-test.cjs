// 使用真实插件 handler 与宿主页面。文件、设备及时间可控，不安装 APK。
const assert=require('node:assert/strict');
const fs=require('node:fs');
const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const base='src-tauri/templates/examples/apk-watch/';
const m=JSON.parse(fs.readFileSync(base+'manifest.json','utf8'));
const root='C:/build';
const options={avd:'A',serial:'one',dir:root,file:'',launch:true};
const file=(name,n)=>({name,path:root+'/'+name,size:100,mtime_ms:n,is_file:true});
const handlers={},jobs=new Set(),calls=[];
let files=[file('app.apk',1)],online=true,changed,release,delay=false,denied=false,prefs;
const ctx={
  handle:(name,fn)=>handlers[name]=fn,on:(event,fn)=>{assert.equal(event,'fs');changed=()=>fn({path:root});},
  store:{get:async()=>null,set:async(k,v)=>{prefs=v;}},ui:{setButton:async()=>{}},
  device:{
    list:async()=>[{...options,state:'device',avd:online?'A':'other'}],
    app:{
      install:async(...args)=>{
        calls.push(['install',...args]);
        if(denied)throw Error('未批准安装');
        if(delay)await new Promise(r=>{release=r;});
        return {ok:true,package:'com.example.app'};
      },
      launch:async(...args)=>{calls.push(['launch',...args]);}
    }
  },
  fs:{
    list:async()=>({entries:structuredClone(files)}),
    stat:async path=>path===root?{path,is_dir:true}:files.find(f=>f.path===path)||{},
    watch:async path=>({watching:path}),unwatch:async path=>assert.equal(path,root)
  }
};
const tick=()=>new Promise(r=>setImmediate(r));
async function advance(){
  for(const fn of [...jobs]){jobs.delete(fn);fn();}
  await tick();
}
async function settle(){await advance();await advance();}
(async()=>{
  const src=fs.readFileSync(base+'index.mjs','utf8').replace(/^import .*$/m,'').replace('export default definePlugin','return definePlugin');
  await Function('definePlugin','setTimeout','clearTimeout',src)(fn=>fn(ctx),fn=>{jobs.add(fn);return fn;},fn=>jobs.delete(fn));
  const start=handlers['watch.start'], stop=handlers['watch.stop'], state=handlers['watch.state'];
  await start(options);await settle();assert.equal(calls.length,0);
  files=[file('app.apk',2)];changed();changed();await advance();
  files[0].size=200;await advance();assert.equal(calls.length,0);
  await settle();assert.deepEqual(calls,[['install','one',root+'/app.apk',true],['launch','one','com.example.app']]);
  changed();await settle();assert.equal(calls.length,2);
  files=[file('app.apk',4),file('other.apk',4)];changed();await settle();
  assert.match(state().events[0].text,/多个 APK/);
  online=false;files[0].mtime_ms++;changed();await settle();
  assert.match(state().events[0].text,/离线/);assert.equal(calls.length,2);
  online=true;denied=true;files[0].mtime_ms++;changed();await settle();
  assert.match(state().events[0].text,/未批准/);assert.equal(calls.length,3);
  denied=false;delay=true;files[0].mtime_ms++;changed();await settle();
  assert(state().installing);await stop();release();await tick();assert.equal(calls.length,4);
  assert(!state().active && !state().installing);
  delay=false;await start({...options,file:'app.apk',launch:false});
  files[1].mtime_ms++;changed();await settle();assert.equal(calls.length,4);
  files[0].mtime_ms++;changed();await settle();assert.equal(calls.length,5);
  files[0].mtime_ms++;changed();await advance();await stop();await settle();assert.equal(calls.length,5);

  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1360,height:850}});
    p.setDefaultTimeout(5000);
    const errors=[];p.on('pageerror',e=>errors.push(e.message));
    await p.route('http://qgenieplug.localhost/**',route=>route.fulfill({path:base+'ui.html'}));
    await p.exposeFunction('rpc',async({method,params})=>structuredClone(await handlers[method](params)));
    await p.addInitScript(()=>{
      if(top!==window)return;
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='plugin_approval_preview')return {all:[{id:'fs.read',granted:true,scope:['C:/build']}]};
        if(cmd==='plugin_rt_call')return rpc(args);
        if(cmd==='list_devices')return [{avd:'A',serial:'one',state:'device'},{avd:'B',serial:'two',state:'device'}];
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');await p.waitForTimeout(400);
    await p.evaluate(m=>{
      selected='A';running.A='one';running.B='two';
      const caps=m.capabilities.map(c=>c.id);
      const row={id:'com.qgenie.apk-watch',name:'APK 热装监听',enabled:true,has_runtime:true,settings_entry:'ui.html',approved_caps:caps,capabilities:caps,...m.contributes};
      PLUG_DATA={items:[row]};syncPluginSettingsNav([row]);renderPluginButtons([row]);
    },m);
    await p.click('[data-btn-id="watch"]');
    const f=p.frameLocator('#plugSetFrame');
    await f.locator('#toggle:enabled').waitFor();
    assert.equal(await f.locator('#dir').inputValue(),root);
    await f.locator('#file').fill('debug.apk');
    await f.locator('#launch').check();
    await f.locator('#toggle').click();
    await f.locator('#status').filter({hasText:'监听中'}).waitFor();
    assert.equal(prefs.file,'debug.apk');assert(prefs.launch);
    await p.evaluate(()=>{selected='B';pushStageToSurfaces();});
    assert.match(await f.locator('#target').textContent(),/one/);
    await f.locator('#toggle').click();
    await f.locator('#target').filter({hasText:'two'}).waitFor();
    assert(!state().active);assert.deepEqual(errors,[]);
    console.log('热装监听、稳定写入、覆盖去重、设备绑定、拒绝、启动、筛选、停止与设置页通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
