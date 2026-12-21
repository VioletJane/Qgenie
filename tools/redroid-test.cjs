// Server capabilities, no Docker or device required.
const { chromium } = require('playwright-core');
const path = require('node:path');
const assert = require('node:assert/strict');

(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const page=await browser.newPage({viewport:{width:1280,height:850}});
    const errors=[], requests=[];
    page.on('pageerror',e=>errors.push(String(e)));
    page.setDefaultTimeout(5000);
    const addr='127.0.0.1:15555';
    const row={id:'a'.repeat(64),slot:1,image:'android12',state:'running',spec:{width:720,height:1280,dpi:320,cpu:1.5,memory:2048,fps:30}};
    let installed=false;
    await page.route('**/*',route=>{
      const request=route.request(),file=new URL(request.url()).pathname;
      if(file==='/api/auth/status')return route.fulfill({json:{needAuth:true,authenticated:true}});
      if(file.startsWith('/api/invoke/')) {
        const cmd=file.split('/').pop();
        const data={
          env_info:{ok:true,standalone:true,instanceEngine:'redroid',instanceManagement:true,redroidSlots:[1]},
          list_avds:[{kind:'remote',name:'Redroid-1',addr,width:720,height:1280,dpi:320}],
          redroid_status:{slot:1,address:addr,listening:true},list_devices:[],plugins_list:{items:[]},
          agent_statuses:[],agent_state:{turns:[],steps:[]}
        };
        if(cmd==='create_avd') errors.push(cmd);
        if(cmd==='instance_manage'){
          const args=request.postDataJSON();
          requests.push(args);
          if(args.action==='pull')installed=true;
          data[cmd]=args.action==='list'?{instances:[row],reserved:[2],images:[{id:'android12',label:'Android 12',installed,size:installed?900000000:0}],available_mb:1800}:{id:'test',busy:false};
        }
        return route.fulfill({json:{ok:true,data:data[cmd]??null}});
      }
      if(['/', '/main.js','/style.css','/logo.png'].includes(file))
        return route.fulfill({path:path.resolve('src',file==='/'?'index.html':file.slice(1))});
      return route.fulfill({status:404});
    });
    await page.goto('http://localhost:18767');
    await page.waitForFunction(()=>!!findInst('Redroid-1') && rdManaged());
    await page.click('#btnRoleUser');
    await page.evaluate(()=>openConfig('new'));
    await page.click('#rdImages button');
    await page.waitForSelector('#rdImages .ok');
    assert.equal(await page.isVisible('#hwSec'),false);
    assert.equal(await page.isVisible('#imgSec'),false);
    await page.click('[data-kind=remote]');
    assert.equal(await page.isVisible('#rdConfig'),false);
    await page.click('[data-kind=local]');
    for(const width of [1280,620]){
      await page.setViewportSize({width,height:850});
      await page.evaluate(()=>centerWin($('cfgWin')));
      assert(await page.evaluate(()=>$('rdConfig').scrollWidth<=$('rdConfig').clientWidth+1));
      if(process.env.QG_SHOTS)await page.locator('#cfgWin').screenshot({path:path.join(process.env.QG_SHOTS,width+'.png')});
    }
    await page.click('#btnCreateOnly');
    await page.waitForSelector('#cfgWin',{state:'hidden'});
    const create=requests.find(x=>x.action==='create');
    assert.equal(create.slot,3);
    assert.equal(create.launch,false);
    assert.equal(create.bluetooth,false);
    assert.deepEqual(create.spec,row.spec);
    await page.evaluate(()=>openRedroid(findInst('Redroid-1')));
    await page.click('#rdEdit');
    assert.equal(await page.getAttribute('#rdBluetooth','aria-checked'),'true');
    await page.click('#rdBluetooth');
    await page.selectOption('#rdCpu','2');
    await page.click('#btnCreate');
    await page.waitForSelector('#cfgWin',{state:'hidden'});
    assert.equal(requests.find(x=>x.action==='update').id,row.id);
    assert.equal(requests.find(x=>x.action==='update').bluetooth,false);
    await page.evaluate(()=>openSetWin('device'));
    await page.waitForSelector('#rdCatalog .ok');
    assert.equal(await page.isVisible('#androidEntry'),false);
    assert.deepEqual(errors,[]);
    console.log('ReDroid image, resources, responsive form, slot selection and guarded edit OK');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
