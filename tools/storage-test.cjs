const {chromium}=require('playwright-core');
const assert=require('node:assert/strict');
const {pathToFileURL}=require('node:url');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    const p=await browser.newPage({locale:'zh-CN'});
    await p.addInitScript(()=>{
      window.changes=[];
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(cmd==='env_info')return {ok:true,avdHome:'D:/instances',images:'D:/images',root:'D:/runtime/android'};
        if(cmd==='pick_folder')return 'E:/test';
        if(cmd==='set_storage_dir'){changes.push(args);return args.path||'D:/images';}
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.evaluate(()=>{ENV_INFO={avdHome:'D:/instances',images:'D:/images',root:'D:/runtime/android'};refreshEnvRows()});
    assert.equal(await p.textContent('#setImages'),'D:/images');
    for(const kind of ['images','instances','sdk']){
      for(const control of ['choose','default']){
        await p.locator('[data-storage="'+kind+'"] [data-'+control+']').evaluate(b=>b.click());
        await p.waitForFunction(([kind,control])=>changes.at(-1)?.kind===kind && changes.at(-1)?.path===(control==='default'?null:'E:/test'),[kind,control]);
      }
    }
    assert.match(await p.textContent('#storageHint'),/重启后生效/);
    assert.equal(await p.evaluate(()=>changes.length),6);
    console.log('Storage paths, change and reset OK');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
