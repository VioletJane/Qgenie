// 延迟返回选择结果，验证快速连点、跨入口、取消和错误恢复。
const {chromium}=require('playwright-core');
const {pathToFileURL}=require('node:url');
const assert=require('node:assert/strict');
(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try{
    const page=await browser.newPage({locale:'zh-CN'});
    const errors=[];
    page.on('pageerror',e=>errors.push(e.message));
    await page.addInitScript(()=>{
      window.confirm=msg=>msg.includes('本地目录') && msg.includes('D:/mock');
      window.pickerRequests=[];
      window.installed=[];
      window.__TAURI_INTERNALS__={invoke:async(cmd,args)=>{
        if(['pick_folder','pick_file','import_avd_image'].includes(cmd)){
          return new Promise((resolve,reject)=>pickerRequests.push({cmd,args,resolve,reject}));
        }
        if(cmd==='plugin_install'){
          if(!args.confirm)return {preview:{id:'mock',origin:args.src,version:'1.0',added:[]},token:'checked'};
          if(args.confirm!=='checked')throw Error('未确认来源');
          installed.push(args.src);return {id:'mock'};
        }
        return [];
      }};
    });
    await page.goto(pathToFileURL('src/index.html').href);
    await page.click('#btnRoleUser');
    await page.waitForTimeout(400);
    await page.evaluate(()=>openSetWin('plugins'));
    const install=page.locator('#btnPlugInstall');
    assert.equal(await install.textContent(),'安装');
    assert.equal(await page.locator('#btnPlugTpl,#btnPlugExample').count(),0);
    await install.click();
    assert(await install.isDisabled());
    await page.evaluate(async()=>{
      const tick=()=>new Promise(resolve=>setTimeout(resolve,0));
      const check=(cmd)=>{
        if(pickerRequests.length!==1 || pickerRequests[0].cmd!==cmd)throw Error('选择器队列异常 '+cmd);
        return pickerRequests.shift();
      };
      for(let n=0;n<20;n++){
        $('btnPlugInstall').click();
        $('btnPlus').click();
        $('btnSkillExportCustom').click();
        $('imgImport').click();
      }
      check('pick_folder').resolve(null);
      await tick();
      if(installed.length || $('btnPlugInstall').disabled)throw Error('取消后未恢复');
      $('btnPlugInstall').click();
      check('pick_folder').reject(Error('模拟失败'));
      await tick();
      $('btnPlugInstall').click();
      check('pick_folder').resolve('D:/mock');
      await tick();
      $('btnPlus').click();
      $('btnPlus').click();
      $('btnPlugInstall').click();
      check('pick_file').resolve(null);
      await tick();
      $('imgImport').click();
      $('imgImport').click();
      check('import_avd_image').resolve(null);
      await tick();
      if(pickerRequests.length || $('imgImport').disabled)throw Error('取消后仍有请求');
    });
    assert.deepEqual(await page.evaluate(()=>installed),['D:/mock']);
    assert.deepEqual(errors,[]);
    console.log('插件按钮、选择器首击、跨入口连点、取消、失败恢复和单次安装通过');
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
