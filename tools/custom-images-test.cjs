// 使用模拟 IPC 验证新建窗口；不会在用户的 SDK 或 AVD 目录写入文件。
const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const p=await browser.newPage({locale:'zh-CN',viewport:{width:1280,height:820}});
    p.setDefaultTimeout(4000);
    const errors=[];
    p.on('pageerror',e=>errors.push(e.message));
    await p.addInitScript(()=>{
      window.created=[];
      window.rows=['36','35'].map(api=>({id:'android-'+api+'/google_apis/x86_64',api,tag:'google_apis',release:api==='36'?'16':'15',abi:'x86_64',path:'SDK / android-'+api+' / google_apis / x86_64'}));
      rows.push({id:'bad',issue:'当前仅支持 x86_64',path:'invalid'});
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='probe_env')return {mem_gb:16,images:[],image_options:rows,image_count:rows.length-1,cpu_cores:8,avd_count:0};
        if(cmd==='import_avd_image'){
          if(window.cancelPick)return null;
          const local={...rows[1],id:'local:35',tag:'custom',external:true,path:'D:\\Android Images\\测试镜像\\x86_64'};
          rows.push(local);
          return local.id;
        }
        if(cmd==='create_avd')created.push(args.spec);
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(350);
    await p.evaluate(()=>openConfig('new'));
    await p.click('#imgOther');
    assert(await p.isVisible('#imgChooser'));
    await p.selectOption('#imgSelect','bad');
    await p.evaluate(()=>doCreate(false));
    assert.match(await p.textContent('#imgError'),/x86_64/);
    assert.equal(await p.evaluate(()=>created.length),0);
    const old='android-35/google_apis/x86_64';
    await p.selectOption('#imgSelect',old);
    assert(await p.isVisible('#slimGoogleRow'));
    await p.evaluate(async()=>{window.cancelPick=true; await $('imgImport').onclick();});
    assert.equal(await p.inputValue('#imgSelect'),old);
    await p.evaluate(async()=>{window.cancelPick=false;await runProbe(true);});
    assert.equal(await p.inputValue('#imgSelect'),old);
    await p.click('#imgImport');
    await p.waitForFunction(()=>$('imgSelect').value==='local:35');
    assert(!await p.isVisible('#slimGoogleRow'));
    assert.match(await p.textContent('#imgSource'),/测试镜像/);
    if(process.env.QGENIE_IMAGE_PREVIEW){
      await p.locator('#imgSec').screenshot({path:process.env.QGENIE_IMAGE_PREVIEW});
    }
    await p.fill('#inpName','mock_custom');
    await p.click('#btnCreateOnly');
    const spec=await p.evaluate(()=>created[0]);
    assert.deepEqual([spec.image_id,spec.api,spec.tag,spec.abi,spec.slim_google],['local:35','35','custom','x86_64',false]);
    await p.evaluate(()=>openConfig('new'));
    assert(!await p.isVisible('#imgChooser'));
    await p.click('#imgOther');
    await p.selectOption('#imgSelect',old);
    await p.evaluate(async()=>{rows.splice(1,1);await runProbe(true);await doCreate(false);});
    assert.equal(await p.evaluate(()=>created.length),1);
    assert.match(await p.textContent('#imgError'),/选择/);
    assert.deepEqual(errors,[]);
    console.log('指定旧版、手动导入、取消、版本丢失、架构不符、创建参数和重开复位通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
