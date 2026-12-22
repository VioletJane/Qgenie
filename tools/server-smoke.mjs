// Run against a local native qgenie-server build. Never reuse desktop data.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { randomBytes } from 'node:crypto';
import { mkdtempSync, existsSync, rmSync, mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createServer } from 'node:net';
import assert from 'node:assert/strict';

const exe=resolve(process.argv[2] || 'src-tauri/target/debug/qgenie-server');
const dir=mkdtempSync(join(tmpdir(),'qgenie-server-'));
const token=randomBytes(24).toString('hex');
const listener=createServer().listen(0,'127.0.0.1');
await once(listener,'listening');
const port=listener.address().port;
await new Promise(resolve=>listener.close(resolve));
const url='http://127.0.0.1:'+port;
const env={...process.env,QGENIE_WEB_TOKEN:token,QGENIE_HOME:dir};
for(const key of Object.keys(env)) if(key.startsWith('QGENIE_') && !['QGENIE_WEB_TOKEN','QGENIE_HOME'].includes(key)) delete env[key];
const child=spawn(exe,['--stop-on-eof','--port',String(port)],{env,windowsHide:true,stdio:['pipe','ignore','pipe']});
const done=once(child,'exit');
let logs='';
child.stderr.on('data',chunk=>{logs+=chunk});
const rpc=(cmd,headers={})=>fetch(url+'/api/invoke/'+cmd,{method:'POST',headers,body:'{}',signal:AbortSignal.timeout(3000)});
try {
  for(let i=0;i<150 && !logs.includes('Qgenie WebUI listening') && child.exitCode===null;i++)
    await new Promise(r=>setTimeout(r,100));
  assert.ok(logs.includes('Qgenie WebUI listening'),logs);
  assert.ok(!logs.includes(token));
  for (const file of ['/','/style.css','/main.js','/locale.js','/en.js','/logo.png','/favicon.ico']) {
    const raw=await fetch(url+file,{headers:{'accept-encoding':'identity'}});
    assert.equal(raw.status,200);
    const body=Buffer.from(await raw.arrayBuffer());
    if(file==='/logo.png') assert.equal(raw.headers.get('content-type'),'image/png');
    const gzip=await fetch(url+file,{headers:{'accept-encoding':'gzip'}});
    assert.deepEqual(Buffer.from(await gzip.arrayBuffer()),body);
    if(!file.match(/png|ico/)) {
      assert.equal(gzip.headers.get('content-encoding'),'gzip');
      console.log(file,body.length,'->',gzip.headers.get('content-length'));
    }
    const tag=raw.headers.get('etag');
    assert.ok(tag);
    assert.equal((await fetch(url+file,{headers:{'if-none-match':tag}})).status,304);
  }
  assert.equal((await rpc('env_info')).status,401);
  const login=await fetch(url+'/api/auth/login',{method:'POST',body:JSON.stringify({token})});
  assert.equal(login.status,200);
  const headers={cookie:login.headers.get('set-cookie').split(';')[0]};
  const screen=(await (await rpc('stream_opts_get',headers)).json()).data;
  assert.deepEqual([screen.max_size,screen.max_fps,screen.bitrate,screen.show_touches,screen.no_anim],
    [1080,60,4000000,true,true]);
  assert.equal((await (await rpc('first_boot_opts_get',headers)).json()).data.slim_google,true);
  for(const cmd of ['software_check','software_update']){
    assert.equal((await rpc(cmd,headers)).status,403);
    assert.equal((await rpc(cmd,{...headers,'X-Qgenie-Update':'1','Sec-Fetch-Site':'cross-site'})).status,403);
  }
  if(!process.env.QGENIE_UPDATE_REPO) {
    const result=await (await rpc('software_check',{...headers,'X-Qgenie-Update':'1'})).json();
    assert.deepEqual(result.data,{configured:false});
  }
  for(const cmd of ['plugin_market','plugin_market_install']){
    assert.equal((await rpc(cmd,headers)).status,403);
    assert.equal((await rpc(cmd,{...headers,'X-Qgenie-Market':'1','Sec-Fetch-Site':'cross-site'})).status,403);
  }
  mkdirSync(join(dir,'cache'),{recursive:true});
  writeFileSync(join(dir,'cache','market.json'),'[]');
  const market=await (await rpc('plugin_market',{...headers,'X-Qgenie-Market':'1'})).json();
  assert.deepEqual(market.data.items,[]);
  const info=(await (await rpc('env_info',headers)).json()).data;
  assert.equal(info.webMode,true);
  assert.equal(info.apkBuild,false);
  assert.deepEqual(info.redroidSlots,[]);
  if(info.instanceEngine==='redroid')assert.equal(info.instanceManagement,false);
  assert.equal((await (await rpc('redroid_status',headers)).json()).ok,false);
  assert.equal((await fetch(url+'/plugins/example/a.png')).status,401);
  const status=(await (await rpc('webui_status',headers)).json()).data;
  assert.ok(status.running && !status.token && !status.ctl_port && !status.mcp_enabled);
  for(const cmd of ['webui_config_set','quit_app','pick_folder','adb_shell','developer_plan','developer_install','android_install','workshop_export','workshop_prepare','workshop_file','workshop_list'])
    assert.equal((await (await rpc(cmd,headers)).json()).ok,false);
  assert.equal((await rpc('ctl_status',headers)).status,403);
  assert.ok(!existsSync(join(dir,'data','webview')));
  assert.ok(!existsSync(join(dir,'data','config','webui.json')));
  assert.equal((await (await rpc('stream_ws_info',headers)).json()).ok,false);
  await fetch(url+'/api/auth/logout',{method:'POST',headers});
  assert.equal((await rpc('env_info',headers)).status,401);
  child.stdin.end();
  assert.equal((await done)[0],0);
  console.log('WebUI auth, runtime state, desktop boundaries, ephemeral token and clean stop OK');
} finally {
  if(child.exitCode===null) { child.kill(); await done; }
  rmSync(dir,{recursive:true,force:true});
}
