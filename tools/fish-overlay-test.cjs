// 在项目根目录运行 node tools/fish-overlay-test.cjs，需要 playwright-core 和 Chrome。
// 加载真实宿主、立绘和性能悬浮窗，仅模拟设备与插件运行时。
const { chromium } = require('playwright-core');
const { pathToFileURL } = require('node:url');
const assert = require('node:assert/strict');
const root = 'src-tauri/templates/examples/';
const rows = ['big-fat-fish','perf-hud'].map(id => {
  const m = JSON.parse(require('node:fs').readFileSync(root+id+'/manifest.json','utf8'));
  const ov = m.surfaces.overlay;
  return {id,name:id,enabled:true,has_runtime:true,overlay_entry:ov.entry,overlay_scope:ov.scope,overlay_auto_mount:ov.auto_mount,
    overlay_interactive:ov.interactive,overlay_draggable:ov.draggable,panel_entry:m.surfaces.panel.entry,
    settings_entry:m.surfaces.settings.entry,...m.contributes};
});
const center = r => [Math.round(r.x+r.width/2), Math.round(r.y+r.height/2)];

(async () => {
  const browser = await chromium.launch({channel:'chrome', headless:true});
  try {
    const p = await browser.newPage({locale:'zh-CN',reducedMotion:'no-preference',viewport:{width:1440,height:880}});
    const errors = [];
    p.on('pageerror', e => errors.push(e.message));
    p.setDefaultTimeout(4500);
    await p.route('http://qgenieplug.localhost/**', route => {
      const [, id, ...rest] = new URL(route.request().url()).pathname.split('/');
      const file = rest.join('/');
      if (file === 'ui.html' && id === 'big-fat-fish') return route.fulfill({path:root+id+'/ui.html'});
      if (file === 'ui.html') return route.fulfill({contentType:'text/html',body:'test panel'});
      if (!['big-fat-fish','perf-hud'].includes(id) ||
          !/^(overlay\.html|assets\/fish_(front|side|back|sleep)\.png)$/.test(file)) return route.abort();
      return route.fulfill({path:root + id + '/' + file});
    });
    await p.addInitScript(() => {
      if (top !== window) {
        // Out-of-process frames can inherit the runner's reduced motion preference.
        if (location.pathname.endsWith('/big-fat-fish/overlay.html')) {
          const media = window.matchMedia.bind(window);
          window.matchMedia = query => media(query === '(prefers-reduced-motion: reduce)' ? 'not all' : query);
        }
        return;
      }
      window.events = [];
      window.leads=[];
      window.fish = {position_version:0,prefs:{motion_mode:'gentle',sprite_scale:100}};
      window.__TAURI_INTERNALS__ = {invoke:async (cmd,args) => {
        if(cmd==='stream_alive') return true;
        if(cmd==='list_devices' && window.mockOnline) return [{avd:'mock',serial:'dummy',state:'device'}];
        if(cmd==='stage_preview_owner') leads.push(args);
        if (['touch','scroll'].includes(cmd) && (args.streamId !== 42 || args.serial !== 'dummy')) events.push('wrong target');
        if (['touch','scroll','plugin_user_input'].includes(cmd)) events.push(cmd);
        if (cmd === 'plugin_rt_call') {
          if (args.method === 'fish.overlay_tick' || args.method === 'fish.state') return structuredClone(fish);
          if (args.method === 'fish.mark_read') { window.readCount=(window.readCount||0)+1; return {}; }
          if (args.method === 'fish.mode') {fish.prefs.auto_explore=!args.params.pet; return {mode_until:0};}
          if (args.method === 'fish.save_prefs') Object.assign(fish.prefs,args.params);
          if (args.method === 'fish.position') {
            fish.position = args.params;
            fish.position_version++;
            events.push(args.method);
            return {version:fish.position_version};
          }
          if (args.method === 'fish.pet') fish.bubble = '咕噜咕噜…被摸头好安心呀。';
          if (args.method === 'perf.sample') return {online:false,prefs:{}};
          events.push(args.method);
          if (args.method === 'fish.explore_now') return {message:'正在准备…'};
          return {ok:true,bubble:fish.bubble,version:fish.position_version};
        }
        return [];
      }};
    });
    await p.goto(pathToFileURL('src/index.html').href);
    await p.click('#btnRoleUser');
    await p.waitForTimeout(400);
    await p.evaluate(items => {
      window.mockOnline=true; selected='mock'; running.mock='dummy';
      stageLink={name:selected,avd:selected,serial:running.mock,streamId:42,mode:'stream'};
      scMode=true;
      canvasOn(true); $('placeholder').classList.add('hide');
      window.row = items[0];
      PLUG_DATA = {items};
      syncPluginSettingsNav(items);
      renderPluginButtons(items);
      for (const item of items) mountSurface('overlay',item);
      const rect=()=>$('screenFrame').getBoundingClientRect().toJSON();
      const before=rect();
      plugAgentActive.set('dummy',{plugin_id:row.id,plugin_name:row.name,step:3,max_steps:8});
      syncPlugAgentPill();
      if($('plugAgentPill').hidden || JSON.stringify(before)!==JSON.stringify(rect()))throw Error('放风提示影响投屏位置');
    },rows);
    const hit=p.locator('.surf-hit');
    await hit.waitFor();
    const frame=()=>p.frames().find(f=>f.url().includes('/big-fat-fish/overlay.html'));
    const actions=async()=>{await p.waitForTimeout(120);return p.evaluate(()=>events.splice(0));};
    const drag=async (a,b)=>{
      await p.mouse.move(...a);await p.mouse.down();
      await p.mouse.move(...b,{steps:7});await p.mouse.up();
    };
    const rect=await p.locator('#screenCanvas').boundingBox(), c=center(rect);
    const stage=await p.locator('#surfStageOverlay').boundingBox();
    const at=pt=>p.evaluate(([x,y])=>{const el=document.elementFromPoint(x,y);return el.id||el.className},pt);
    await frame().waitForFunction(()=>[...document.images].every(img=>img.naturalWidth));
    await p.waitForFunction(()=>$('fxAgentStyle').querySelector('option[value="plugin:big-fat-fish"]'));
    const act=(kind,phase)=>p.evaluate(({kind,phase})=>{
      const {w,h}=devicePixelSize();
      stageFeedback({source:'plugin',plugin_id:row.id,shape:kind==='tap'?'point':'phase',
        x:w*.5,y:h*.5,kind,phase,duration:2200});
    },{kind,phase});
    const startBox=await hit.boundingBox();
    await p.evaluate(()=>{
      $('fxAgentStyle').value='plugin:'+row.id;
      $('fxAgentStyle').onchange();
      $('swFxLead').click();
    });
    assert.deepEqual(await p.evaluate(()=>leads.at(-1)),{plugin:rows[0].id,serial:'dummy'});
    await act('tap','prepare');
    await frame().waitForFunction(()=>$('actor').classList.contains('busy'));
    await p.waitForTimeout(245);
    assert.equal(await hit.isVisible(),false,'移动时不能拦截触摸');
    const moving=await p.frameLocator('iframe[data-plug-id="big-fat-fish"]').locator('#actor').boundingBox();
    assert(Math.abs(moving.y+moving.height*.78-c[1])<4,'到达实际纵坐标');
    assert(Math.abs(moving.x+moving.width*.35-c[0])<5 || Math.abs(moving.x+moving.width*.65-c[0])<5,'到达实际横坐标');
    await act('tap','execute');
    await frame().waitForFunction(()=>document.querySelector('.splash'));
    await hit.waitFor();
    assert.deepEqual(await hit.boundingBox(),startBox,'演出后恢复位置');
    const life=async (state,cls)=>{
      await p.evaluate(s=>Object.assign(fish,s),state);
      await frame().evaluate(()=>syncTick());
      await frame().waitForFunction(c=>$('actor').classList.contains(c),cls);
      assert.deepEqual(await hit.boundingBox(),startBox);
    };
    await life({mood_tag:'sleepy'},'anim-sleep');
    await frame().waitForFunction(()=>{
      const img=document.querySelector('.sp-sleep');
      return img.naturalWidth===216 && img.naturalHeight===280 && getComputedStyle(img).opacity==='1';
    });
    await p.mouse.click(...center(startBox));
    assert.deepEqual(await actions(),['fish.pet']);
    await life({mood_tag:'sleepy'},'anim-sleep');
    await life({thinking:true},'anim-ponder');
    await life({mood_tag:'happy',thinking:false,sharing:true},'anim-share');
    await life({mood_tag:'idle',sharing:false},'anim-breathe');
    await act('wait_for','begin');
    await frame().waitForFunction(()=>$('actor').classList.contains('anim-sleep'));
    await act('wait_for','done');
    await hit.waitFor();
    await act('tap','prepare');
    await frame().waitForFunction(()=>$('actor').classList.contains('busy'));
    await p.evaluate(()=>resetFeedback());
    await hit.waitFor();
    await p.evaluate(()=>{$('fxAgentStyle').value='cursor';$('fxAgentStyle').onchange();});
    assert.equal(await p.evaluate(()=>leads.at(-1).plugin),'');
    assert.deepEqual(await actions(),[],'演出不发送设备点击或保存位置');
    await drag(center(await hit.boundingBox()),c);
    assert.deepEqual(await actions(),['fish.position']);
    // Keep the pointer target fixed across slow menu interactions on CI.
    await frame().evaluate(()=>{nextWanderAt=Infinity;});
    assert.equal(await at(c),'surf-hit');
    const r=await hit.boundingBox();
    assert.equal(await at([r.x+2,r.y+2]),'screenCanvas');
    const menu=p.locator('#pluginCtx'), deviceMenu=p.locator('#screenCtx');
    const right=pt=>p.mouse.click(...pt,{button:'right'});
    const choose=label=>menu.getByRole('menuitem',{name:label,exact:true}).click();
    const corner=[r.x+2,r.y+2];
    await right(corner);
    assert(await deviceMenu.isVisible() && !await menu.isVisible());
    await p.keyboard.press('Escape');
    await right(c);
    assert(!await deviceMenu.isVisible());
    assert.deepEqual(await menu.locator('button').allTextContents(),['摸摸头','喂小鱼干','出门放风','打开手账','设置','隐藏']);
    await p.keyboard.press('Escape');
    assert(!await menu.isVisible());
    await right(c);
    await p.mouse.click(...corner);
    assert(!await menu.isVisible());
    assert.deepEqual(await actions(),[],'右键和取消菜单不应摸头、拖动或接管设备');
    await right(c);
    await p.keyboard.press('ArrowDown');
    await p.keyboard.press('Enter');
    assert.deepEqual(await actions(),['fish.feed']);
    await right(c);
    await choose('出门放风');
    assert.deepEqual(await actions(),['fish.explore_now']);
    assert.equal(await p.locator('#stageToastText').textContent(),'正在准备…');
    await right(c);
    await p.evaluate(()=>Object.assign(fish,{
      interests:[{name:'水母',heat:78,clue:'发光蛋白可以发出蓝光'}],
      wishes:[{text:'水母喜欢住在多深的海里？',clue:'上次在图鉴里看到了深海水母'}]}));
    await choose('打开手账');
    assert(await p.locator('#plugWin.show').count());
    const waitOpen=selector=>p.locator(selector).evaluate(el=>Promise.all(el.getAnimations().map(a=>a.finished)).then(()=>true));
    await waitOpen('#plugWin');
    const panel=p.frameLocator('#plugFrame');
    await panel.locator('[data-tab="diary"].on').waitFor();
    await p.waitForFunction(()=>window.readCount===1);
    await panel.locator('[data-tab="memory"]').click();
    await panel.locator('#interestList b').waitFor();
    assert.equal(await panel.locator('#interestList b').textContent(),'水母');
    assert.match(await panel.locator('#wishList').textContent(),/有线索/);
    if (process.env.FISH_SHOT) await panel.locator('#pane-memory').screenshot({path:process.env.FISH_SHOT});
    await panel.locator('[data-tab="prefs"]').click();
    await panel.getByRole('button',{name:'隐藏大肥鱼'}).waitFor();
    await p.locator('#plugClose').click();
    await p.waitForTimeout(250);
    await right(c);
    await choose('摸摸头');
    assert.deepEqual(await actions(),['fish.pet']);
    await menu.waitFor({state:'hidden'});
    await p.waitForFunction(([x,y])=>document.elementFromPoint(x,y)?.classList.contains('surf-hit'),c);
    // 取消拖动必须回到原位，不计为摸头或保存位置。
    await p.mouse.move(...c);
    await p.mouse.down();
    await frame().waitForFunction(()=>!!grab);
    await p.mouse.move(c[0]+55,c[1]+35,{steps:4});
    await frame().waitForFunction(()=>$('actor').classList.contains('anim-lift') && Math.abs(angle)>1);
    await hit.evaluate(el=>el.dispatchEvent(new PointerEvent('pointercancel',{pointerId:1})));
    await p.mouse.up();
    assert.deepEqual(await actions(),[]);
    assert.deepEqual(await hit.boundingBox(),r);
    await frame().waitForFunction(()=>!angle && !$('actor').classList.contains('anim-lift'));
    await p.mouse.click(...c);
    assert.deepEqual(await actions(),['fish.pet']);
    await frame().waitForSelector('#bubble.show');
    assert.equal(await at([c[0],r.y-16]),'screenCanvas');
    await p.mouse.click(c[0],r.y-16);
    assert.deepEqual(await actions(),['plugin_user_input','touch','touch']);
    await drag(c,[c[0]+2,c[1]+1]);
    assert.deepEqual(await actions(),['fish.pet']);
    await drag(c,[stage.x+stage.width+30,stage.y-5]);
    assert.deepEqual(await actions(),['fish.position']);
    const pinned=await hit.boundingBox();
    assert(pinned.x>rect.x+rect.width && pinned.y>=stage.y && pinned.x+pinned.width<=stage.x+stage.width);
    await right(center(pinned));
    assert(await menu.isVisible());
    await p.evaluate(()=>{unmountSurface('overlay','',row.id);mountSurface('overlay',row);});
    assert(!await menu.isVisible());
    await hit.waitFor();await p.waitForTimeout(250);
    assert.deepEqual(await hit.boundingBox(),pinned);
    await p.evaluate(()=>{fish.prefs={motion_mode:'still',sprite_scale:150};fish.bubble='';});
    await frame().evaluate(()=>syncTick());
    await p.setViewportSize({width:1140,height:710});await p.waitForTimeout(500);
    const big=await hit.boundingBox(), smaller=await p.locator('#surfStageOverlay').boundingBox();
    assert.equal(big.height,168);
    await p.mouse.move(...center(big));await p.mouse.down();
    await p.mouse.move(big.x-30,big.y+45,{steps:5});
    await frame().waitForFunction(()=>grab?.moving);
    assert(await frame().evaluate(()=>!angle && !$('actor').classList.contains('anim-lift')));
    await hit.evaluate(el=>el.dispatchEvent(new PointerEvent('pointercancel',{pointerId:1})));
    await p.mouse.up();
    assert(big.x+big.width<=smaller.x+smaller.width && big.y>=smaller.y);
    const hud=p.locator('.surf-float-wrap');
    await drag(center(await hud.boundingBox()),center(smaller));
    assert.deepEqual(await actions(),[]);
    assert.equal(await at(center(smaller)),'surf-float-wrap');
    await right(center(smaller));
    assert.deepEqual(await menu.locator('button').allTextContents(),['性能曲线','设置','隐藏']);
    await choose('设置');
    assert(await p.locator('#setWin.show').count());
    assert.equal(await p.evaluate(()=>plugSetId),'perf-hud');
    await p.keyboard.press('Escape');
    await p.waitForTimeout(250);
    await right(center(smaller));
    await choose('隐藏');
    assert.equal(await hud.count(),0);
    assert.equal(await hit.count(),1);
    assert.deepEqual(await actions(),[]);
    await p.evaluate(()=>{fish.position=null;fish.position_version++;fish.prefs.motion_mode='gentle';});
    await frame().evaluate(async()=>{await syncTick();Math.random=()=>0.1;nextWanderAt=0;});
    await p.waitForTimeout(300);
    const start=await hit.boundingBox();
    await p.waitForTimeout(950);
    const end=await hit.boundingBox();
    assert(end.x<start.x-2 && end.y<start.y-2,'全舞台漫游应沿两个方向移动');
    assert.equal(await frame().locator('#actor').getAttribute('data-view'),'side');
    // 右键隐藏后，可从设置恢复。更新显隐不能保存或重置尚未提交的表单。
    await p.evaluate(()=>{fish.prefs.motion_mode='still';});
    await frame().evaluate(()=>syncTick());
    await right(center(await hit.boundingBox()));
    await choose('隐藏');
    const toolbar=p.locator('[data-plug-id="big-fat-fish"][data-btn-id="fish-toggle"]');
    assert.equal(await hit.count(),0);
    assert(!await toolbar.evaluate(b=>b.classList.contains('on')));
    // The narrow viewport above exercises dragging. Keep the settings controls
    // in view so opening details does not scroll the iframe during a click.
    await p.setViewportSize({width:1440,height:1050});
    await p.evaluate(()=>openSetWin('plug:'+row.id));
    await waitOpen('#setWin');
    const prefs=p.frameLocator('#plugSetFrame');
    await prefs.locator('[data-tab="prefs"].on').waitFor();
    assert.equal(await p.evaluate(()=>window.readCount),1,'打开设置不清空未读手账');
    await prefs.locator('#pane-prefs').evaluate(async el=>{
      await document.fonts.ready;
      await Promise.all(el.getAnimations().map(a=>a.finished));
    });
    const more=prefs.locator('summary').first();
    await more.click({trial:true});
    await more.press('Enter');
    await prefs.locator('#fAllowed').waitFor();
    await more.press('Enter');
    await prefs.locator('#fAllowed').waitFor({state:'hidden'});
    await prefs.locator('#modePet').click();
    await prefs.locator('#modePet[aria-pressed=true]').waitFor();
    assert.equal(await p.evaluate(()=>fish.prefs.auto_explore),false);
    await prefs.locator('#fScale').fill('125');
    const show=prefs.getByRole('button',{name:'显示大肥鱼'});
    const hide=prefs.getByRole('button',{name:'隐藏大肥鱼'});
    await show.click();
    await hit.waitFor({state:'attached'});
    assert.equal(await hit.isVisible(),false,'管理页不能让舞台浮层盖住表单');
    assert(await toolbar.evaluate(b=>b.classList.contains('on')));
    assert(!await p.evaluate(()=>isPlugSurfHidden('overlay',row.id)));
    await hide.click();
    await show.waitFor();
    await p.evaluate(()=>syncPluginSurfaces(PLUG_DATA.items));
    assert.equal(await hit.count(),0,'隐藏偏好要跨重新加载保留');
    assert(await p.evaluate(()=>isPlugSurfHidden('overlay',row.id)));
    assert.equal(await prefs.locator('#fScale').inputValue(),'125');
    const save=prefs.getByRole('button',{name:'保存设置',exact:true});
    await save.click({trial:true});
    await save.press('Enter');
    await p.waitForFunction(()=>fish.prefs.sprite_scale===125);
    assert.equal(await p.evaluate(()=>fish.prefs.auto_explore),false);
    assert.deepEqual(await actions(),['fish.save_prefs']);
    await toolbar.evaluate(b=>b.click());
    await hide.waitFor();
    await p.click('#setClose');
    await hit.waitFor();
    assert.deepEqual(await actions(),[],'显隐不能触发设备操作或保存其它设置');
    await p.evaluate(()=>unmountSurface('overlay','',row.id));
    assert.equal(await hit.count(),0);
    assert.deepEqual(errors,[]);
    console.log('全舞台漫游、单击摸头、透明区透传、拖动防误触、位置恢复、缩放、浮窗共存、右键菜单分派、键盘操作、设置显隐同步及卸载通过');
  } catch (error) {
    const page = browser.contexts()[0]?.pages()[0];
    if (page) console.error('Test actions:',await page.evaluate(()=>({
      events:window.events?.slice(-6), scale:window.fish?.prefs?.sprite_scale
    })).catch(()=>null));
    const overlay = page?.frames().find(f=>f.url().includes('/big-fat-fish/overlay.html'));
    if (overlay) console.error('Fish state:',await overlay.evaluate(()=>({
      moving:grab?.moving, angle, quiet:quiet(), reduced:reduced.matches, mode:fishData.prefs?.motion_mode, animation:$('actor').className
    })).catch(()=>null));
    if (page && process.env.QG_TEST_REPORT)
      await page.screenshot({path:require('node:path').join(process.env.QG_TEST_REPORT,'fish.png'),timeout:3000}).catch(console.error);
    throw error;
  } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
