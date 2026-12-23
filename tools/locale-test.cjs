const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const path = require('node:path');
const {pathToFileURL}=require('node:url');

(async()=>{
  const browser=await chromium.launch({channel:'chrome',headless:true});
  try {
    for (const web of [true,false]) {
      const p=await browser.newPage({viewport:{width:1060,height:760},locale:web?'en-US':'zh-CN',reducedMotion:'reduce'});
      p.setDefaultTimeout(6000);
      const errors=[];
      p.on('pageerror',e=>errors.push(e.message));
      let exports=0;
      await p.addInitScript(web=>{
        window.exportCount=0;
        window.WebSocket=class {constructor(){this.readyState=1;} close(){}};
        if(!web)window.__TAURI_INTERNALS__={invoke:async cmd=>cmd==='diagnostics_export'?(++window.exportCount===1?null:'UEsDBA=='):({env_info:{ok:true},list_devices:[],list_avds:[],agent_statuses:[],plugins_list:{items:[]}})[cmd]??null};
      },web);
      if(web)await p.route('**/*',route=>{
        const file=new URL(route.request().url()).pathname;
        if(file==='/api/auth/status')return route.fulfill({json:{needAuth:true,authenticated:true}});
        if(file==='/api/invoke/diagnostics_export')return route.fulfill({json:{ok:true,data:++exports===1?null:'UEsDBA=='}});
        if(file.startsWith('/api/invoke/')){
          const data=({env_info:{ok:true,standalone:true,hostPlatform:'linux'},list_avds:[],list_devices:[],plugins_list:{items:[]},agent_statuses:[]})[file.split('/').pop()];
          return route.fulfill({json:{ok:true,data:data??null}});
        }
        if(['/','/locale.js','/en.js','/main.js','/style.css','/logo.png'].includes(file))
          return route.fulfill({path:path.resolve('src',file==='/'?'index.html':file.slice(1))});
        return route.fulfill({status:404});
      });
      await p.goto(web?'http://localhost:18765':pathToFileURL('src/index.html').href);
      const language=lang=>p.waitForFunction(v=>document.documentElement.lang===v,lang);
      await language(web?'en':'zh-CN');
      if(web){
        assert.doesNotMatch(await p.innerText('#btnRoleDev'),/[\u3400-\u9fff]/);
        const untranslated=await p.evaluate(()=>{
          const walker=document.createTreeWalker(document.body,NodeFilter.SHOW_TEXT),out=[];
          while(walker.nextNode()){
            const n=walker.currentNode;
            if(!n.parentElement.closest('script,style,pre,[translate=no]')&&/[\u3400-\u9fff]/.test(n.data))out.push(n.data.trim().slice(0,60));
          }
          return out.slice(0,35);
        });
        assert.deepEqual(untranslated,[]);
      }
      await p.click('#btnRoleDev');
      if(web&&process.env.QG_LANG_SHOTS){
        await p.waitForTimeout(450);
        await p.screenshot({path:path.join(process.env.QG_LANG_SHOTS,'stage.png')});
      }
      await p.evaluate(()=>openSetWin('appearance'));
      await p.selectOption('#uiLanguage','en');
      await language('en');
      assert.equal(await p.textContent('label[for=uiLanguage]'),'Interface language');
      assert.equal(await p.textContent('#workRefresh'),'刷新');
      await p.evaluate(()=>{
        $('cmdInput').value='设置';
        $('goalTx').textContent='设置';
        $('footInfo').textContent='已完成';
      });
      await p.waitForFunction(()=>$('footInfo').textContent==='Completed');
      assert.equal(await p.textContent('#goalTx'),'设置');
      await p.fill('#setQ','language');
      assert.match(await p.innerText('#setMatches'),/Interface language/);
      await p.fill('#setQ','');
      await p.setViewportSize({width:650,height:760});
      assert.ok(await p.evaluate(()=>$('paneAppearance').scrollWidth <= $('paneAppearance').clientWidth+1));
      if(process.env.QG_LANG_SHOTS && web){
        await p.screenshot({path:path.join(process.env.QG_LANG_SHOTS,'small.png')});
        console.log('untranslated',await p.evaluate(()=>[...document.querySelectorAll('[placeholder],[title],[aria-label]')].filter(el=>!el.closest('[translate=no]')).flatMap(el=>[el.placeholder,el.title,el.ariaLabel].filter(v=>v&&/[\u3400-\u9fff]/.test(v))).slice(0,25)));
        await p.setViewportSize({width:1060,height:760});
        for(const key of ['appearance','general','network','about','behavior','plugins','model','device','data','connection','mcp','skills','provision']){
          await p.evaluate(k=>openSetWin(k),key);
          await p.waitForTimeout(180);
          console.log(key,await p.evaluate(()=>document.body.innerText.split('\n').filter(s=>/[\u4e00-\u9fff]/.test(s)).slice(0,10).join('|')));
          if(['appearance','general','about'].includes(key))await p.screenshot({path:path.join(process.env.QG_LANG_SHOTS,key+'.png')});
        }
        await p.evaluate(()=>openSetWin('appearance'));
      }
      await p.evaluate(()=>{
        $('footInfo').textContent='3/4 已启用';
        $('cmdInput').placeholder='设置';
      });
      await p.waitForFunction(()=>$('footInfo').textContent==='3/4 enabled' && $('cmdInput').placeholder==='Settings');
      await p.evaluate(()=>openSetWin('about'));
      assert.equal(web?exports:await p.evaluate(()=>window.exportCount),0);
      await p.click('#diagExport');
      await p.waitForFunction(()=>$('diagNote').textContent.startsWith('Export failed'));
      const [download]=await Promise.all([p.waitForEvent('download'),p.click('#diagExport')]);
      assert.match(download.suggestedFilename(),/^Qgenie-diagnostics-\d+\.zip$/);
      await download.delete();
      await p.evaluate(()=>openSetWin('appearance'));
      await p.selectOption('#uiLanguage','zh');
      await language('zh-CN');
      assert.equal(await p.inputValue('#cmdInput'),'设置');
      assert.equal(await p.getAttribute('#cmdInput','placeholder'),'设置');
      assert.equal(await p.textContent('#footInfo'),'3/4 已启用');
      assert.equal(await p.textContent('label[for=uiLanguage]'),'界面语言');
      await p.reload();
      await language('zh-CN');
      assert.equal(await p.inputValue('#uiLanguage'),'zh');
      await p.evaluate(()=>openSetWin('appearance'));
      await p.selectOption('#uiLanguage','auto');
      await language(web?'en':'zh-CN');
      assert.deepEqual(errors,[]);
      await p.close();
    }
    console.log('Desktop and WebUI locales OK');
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
