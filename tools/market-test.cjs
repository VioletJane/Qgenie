const assert=require('node:assert/strict');
const {chromium}=require('playwright-core');
const path=require('node:path');

(async()=>{
  const {collect}=await import('./market-index.mjs');
  assert.deepEqual(await collect(async()=>({items:[],total_count:0}),true),[]);
  await assert.rejects(collect(async()=>({items:[{}],total_count:1}),true),/No valid releases/);
  const repo={full_name:'demo/timer',id:42,topics:['qgenie-plugin'],stargazers_count:170};
  const manifest={id:'demo.timer',name:'专注时钟',version:'1.2.0',description:'专注计时与休息提醒'};
  const release={tag_name:'v1.2.0',published_at:'2026-01-01',assets:[{name:'plugin.zip'},{name:'manifest.json'}]};
  const collectOne=()=>collect(async u=>u.includes('/search/')?{items:[repo]}:u.endsWith('/latest')?release:manifest);
  const [item]=await collectOne();
  assert.equal(item.repository,42);
  release.prerelease=true;assert.equal((await collectOne()).length,0);
  release.prerelease=false;manifest.version='2';assert.equal((await collectOne()).length,0);
  manifest.version='1.2.0';delete manifest.id;
  assert.equal((await collectOne()).length,0);
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const page=await browser.newPage({viewport:{width:1060,height:760},reducedMotion:'reduce'});
    page.setDefaultTimeout(6000);
    const errors=[],calls=[];
    page.on('pageerror',e=>errors.push(e.message));
    await page.addInitScript(()=>{
      window.WebSocket=class {constructor(){this.readyState=1;} close(){}};
      window.confirm=()=>true;
    });
    const rows=[item,{...item,repo:'ink/note',repository:43,id:'ink.note',name:'随手记',description:'在实例旁快速记下想法'},
      {...item,repo:'tools/gallery',repository:44,id:'tools.gallery',name:'截图画廊',description:'按日期浏览实例截图',reason:'仅支持 windows'}];
    const installed=[{...item,version:'1.0',source:'github:42:key',capabilities:[],pending_caps:[],issues:[]}];
    await page.route('**/*',route=>{
      const req=route.request(),file=new URL(req.url()).pathname;
      if(file==='/api/auth/status')return route.fulfill({json:{needAuth:true,authenticated:true}});
      if(file.startsWith('/api/invoke/')){
        const cmd=file.split('/').pop(),a=req.postDataJSON();
        let data=({env_info:{standalone:true,ok:true},plugins_list:{items:installed},list_avds:[],list_devices:[],agent_statuses:[],agent_state:{steps:[],turns:[]}})[cmd];
        if(cmd.startsWith('plugin_market'))assert.equal(req.headers()['x-qgenie-market'],'1');
        if(cmd==='plugin_market'){
          calls.push(a);
          data={items:a.query?[rows[1]]:rows,note:'GitHub 索引'};
        }
        if(cmd==='plugin_market_install'){
          const x=rows.find(x=>x.id===a.id);
          const old=installed.find(p=>p.id===x.id);
          if(!a.confirm)data={preview:{...x,old:old?.version,added:[],origin:'github:'+x.repository+':key'},token:'checked'};
          else{
            assert.equal(a.confirm,'checked');
            if(old)old.version=x.version;
            else installed.push({...x,source:'github:'+x.repository+':key',capabilities:[],pending_caps:[],issues:[]});
            data={id:x.id};
          }
        }
        return route.fulfill({json:{ok:true,data:data??null}});
      }
      if(['/','/style.css','/main.js','/logo.png'].includes(file))return route.fulfill({path:path.resolve('src',file==='/'?'index.html':file.slice(1))});
      return route.fulfill({status:404});
    });
    await page.goto('http://localhost:18765');
    await page.waitForFunction(()=>!!PLUG_DATA?.items);
    await page.click('#btnRoleDev');
    await page.evaluate(()=>openSetWin('plugins'));
    await page.click('[data-view=discover]');
    await page.waitForSelector('#marketList .market-glyph');
    assert.equal(await page.textContent('#marketCount'),'1');
    assert(await page.getByRole('button',{name:'不兼容'}).isDisabled());
    if(process.env.QG_MARKET_SHOT)await page.locator('#panePlugins').screenshot({path:process.env.QG_MARKET_SHOT});
    await page.click('[data-view=updates]');
    await page.click('#marketList button');
    await page.waitForFunction(()=>!market.busy && !$('marketCount').textContent);
    await page.click('[data-view=discover]');
    await page.fill('#marketQuery','随手');
    assert.equal(await page.locator('#marketList .s-row').count(),1);
    await page.fill('#marketQuery','https://github.com/ink/note');
    await page.press('#marketQuery','Enter');
    await page.click('#marketList button');
    await page.waitForFunction(()=>!market.busy && PLUG_DATA.items.length===2);
    assert.equal(calls.at(-1).query,'https://github.com/ink/note');
    await page.setViewportSize({width:650,height:720});
    await page.evaluate(()=>{document.documentElement.dataset.theme='dark';market.results[0].description='<img onerror=alert(1)>';paintMarket()});
    assert.equal(await page.locator('#marketList img').count(),0);
    assert(await page.locator('#marketPanel').evaluate(e=>e.scrollWidth<=e.clientWidth+1));
    await page.evaluate(()=>{
      market.results=null;
      market.rows.slice(0,2).forEach(x=>x.version='2');
      marketQuery.value='';
      paintMarket();
    });
    rows.slice(0,2).forEach(x=>x.version='2');
    await page.click('[data-view=updates]');
    await page.click('#marketBatch');
    await page.waitForFunction(()=>!market.busy && !$('marketCount').textContent);
    assert(installed.every(x=>x.version==='2'));
    assert.deepEqual(errors,[]);
    console.log('GitHub index, WebUI search, updates, install, platform and narrow layout OK');
  } finally {await browser.close()}
})().catch(e=>{console.error(e);process.exitCode=1});
