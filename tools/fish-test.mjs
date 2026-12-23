/** node tools/fish-test.mjs — 虚拟时钟与设备，覆盖模式、心愿和放风结算。 */
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import assert from 'node:assert/strict';

// Quotas roll over at UTC+8, while the fish sleeps according to local time.
process.env.TZ = 'Asia/Shanghai';
const src = readFileSync(new URL('../src-tauri/templates/examples/big-fat-fish/index.mjs', import.meta.url), 'utf8');
const handlers = {}, intervals = {}, runs = [];
const saved = new Map();
let visit, failPhoto = false, summary, photo, response, completed = 0;
const body = '我看见蓝色的海浪轻轻拍打金色的沙滩';
const diary = body => JSON.stringify({title:'海边',body,emoji:'🐳',interest:'潮汐',outcome:'solved',evidence:'看到了海浪'});
let now = new Date(2026,11,12,10).getTime(), expire, idleMs = 14000, result = 'busy', deadline = 0;
const tick = () => new Promise(resolve => setImmediate(resolve));
const run = async req => {
  runs.push(req);
  return { status: result, reason: result === 'budget_exceeded' ? '今日剩余模型额度不足，剩余 2503 Token，本轮需预留 5475。' : '', visit:visit, stop_code:result === 'done' ? 'goal' : result,
    trace:[{step:1,raw:12,visible:9,clickable:4,issue:'timeout_web',action:'tap',result:'executed',image:true,text:'SECRET'},
                {step:2,raw:10,visible:8,issue:"SECRET",clickable:2,action:'done',result:'done'}], screenshots: [(photo || String(runs.length)).repeat(220 * 1024)], apps: ['example.reader'], actions: ['打开阅读器'], has_observation:true, summary: summary ?? ('看到了海浪和沙滩' + runs.length) };
};
const ctx = {
  config: {}, on(k,fn) { handlers[k]=fn; }, log: console.error, tools: { register() {} },
  store: { get: async k => k === 'fish_state_v2' ? { wishes: [{id:1,pkg:'example.reader',text:'去看看海浪'}] } : null, keys: async () => [], set: async (k,v) => saved.set(k,structuredClone(v)),
    tx: async ops => {
      if (failPhoto) throw Error('模拟照片写入失败');
      for (const [op,key,value] of ops) {
        if (op === 'del') saved.delete(key);
        else {
          assert(Buffer.byteLength(JSON.stringify(value)) < 256 * 1024);
          saved.set(key,structuredClone(value));
        }
      }
    } },
  device: { app:{list:async()=>({packages:['example.reader','tv.danmaku.bili','com.android.gallery3d','com.tencent.mm','org.bank.pay','com.google.android.apps.photos']})}, list: async () => [{state:'device',serial:'emu'}], idle: async () => ({busy:false,idle_ms:idleMs}) },
  ui: { setButton:async () => {} }, handle: (k,fn) => handlers[k] = fn,
  agent: { run, session:async(enable,seconds=600)=>{
    assert.equal(seconds,600);
    deadline=enable ? deadline || now+seconds*1000 : 0;
    return {id:deadline?1:0,remaining_ms:Math.max(0,deadline-now)};
  }, note:async () => {}, complete: async opts => {
    assert.equal(opts.max_tokens,2048);
    assert.equal(opts.max_output_tokens,4096);
    assert(!opts.prompt.includes('出发时想做的事'));
    completed++;
    return {status:'done',text:response ?? diary(completed === 1 ? body : body + '，又飞来一只海鸥')};
  } },
};
const start = () => runInNewContext(src.replace(/^import .*$/m,'').replace('export default definePlugin','definePlugin'), {
  definePlugin: setup => setup(ctx), process: {on() {}}, setImmediate,
  setInterval: (fn,n) => intervals[n]=fn, setTimeout: (fn,n) => {expire=fn;assert(n<=600000)}, clearTimeout(){},
  Date: class extends Date {static now(){return now}},
  hostCall: async method=>assert.equal(method,'agent.note')
});
await start();
// 后台设备的动作不能覆盖当前舞台，切换设备也不能带走旧坐标。
const actHint = async serial => (await handlers['fish.overlay_tick']({stage:{serial}})).act_hint;
await actHint('other');
handlers.act({serial:'other',x:22,y:33});
handlers.act({serial:'emu',x:44,y:55});
assert.equal((await actHint('other')).x,22);
assert.equal(await actHint('emu'), null);
const state=handlers['fish.state'], mode=enable=>handlers['fish.mode']({enable});
const fast=async()=>{intervals[5000]();await tick()};
assert.equal((await state()).mode_until,0);
const end=(await mode(true)).mode_until;
await tick();assert.equal(runs.length,0);
now+=5000;idleMs=15000;await fast();
assert.equal(runs[0].max_steps,24);
assert.equal(runs[0].web_search,true);
assert.equal(runs[0].search_input,true);
assert.deepEqual([...runs[0].candidates],['example.reader','tv.danmaku.bili']);
assert.equal(runs[0].timeout_ms,150000);
assert.match(runs[0].task,/去看看海浪/);
assert.equal((await state()).vitals.energy,86);
assert.equal((await state()).wishes.length,1);
result='preempted';now+=31000;await fast();
assert.equal((await state()).vitals.curiosity,58);
assert.equal((await state()).wishes.length,1);
result='done';now+=31000;await fast();
assert.equal((await state()).wishes.length,0);
assert.equal((await state()).diaries[0].interest,'潮汐');
const first=saved.get('fish_state_v2').diaries[0];
assert(!first.screenshot_b64 && saved.get(first.photo_key).length===220*1024);
failPhoto=true;
assert.equal((await mode(true)).mode_until,end);
now=end;await expire();await fast();
assert.equal((await state()).mode_until,0);
assert.equal(runs.length,3);
await handlers['fish.explore_now']({});await tick();
assert.equal(saved.get('fish_state_v2').diaries.length,2);
assert(!saved.get('fish_state_v2').diaries[0].photo_key);
assert.match((await state()).report,/文字已保存/);
failPhoto=false;
await handlers['fish.pet']({});
assert(saved.get('fish_state_v2').diaries[0].photo_key);
assert.equal(runs[3].max_steps,8);assert.match(runs[3].task,/潮汐/);
await handlers['fish.mode']({enable:false,pet:true});
assert.equal((await state()).prefs.auto_explore,false);
now+=40000;await fast();assert.equal(runs.length,4);
assert.equal((await state()).mode_until,0);
// 模拟跨重启加载，确认照片从独立键复原，正文也能在缺图时读取。
ctx.store.get = async key => structuredClone(saved.get(key));
ctx.store.keys = async prefix => [...saved.keys()].filter(k => k.startsWith(prefix));
await start();
const reloaded = await handlers['fish.state']();
assert.equal(reloaded.diaries.length,2);
assert.equal(reloaded.prefs.auto_explore,false,'重启仍为桌宠');
await handlers['fish.mode']({enable:true});
assert((await handlers['fish.state']()).mode_until>now);
await handlers['fish.mode']({enable:false});
assert.equal((await handlers['fish.state']()).prefs.auto_explore,false,'结束探索恢复桌宠');
assert.equal(reloaded.diaries[0].screenshot_b64.length,220*1024);
saved.delete(first.photo_key);
await start();
const missing = await handlers['fish.state']();
assert.equal(missing.diaries[1].body,body);
assert(!missing.diaries[1].screenshot_b64);
const current = () => handlers['fish.state']();
// 舞台交互复用摸头逻辑，拖动只写位置。重载后恢复，手账和偏好不受影响。
const spot = {x:0.13,y:0.87};
const beforeMove = await current();
await handlers['fish.position'](spot);
await assert.rejects(handlers['fish.position']({x:1.1,y:0}), /位置无效/);
await start();
assert.deepEqual({...((await handlers['fish.overlay_tick']()).position)},spot);
assert.equal((await current()).vitals.affinity,beforeMove.vitals.affinity);
await handlers['fish.position']({reset:true});
assert.equal((await handlers['fish.overlay_tick']()).position,null);
assert.equal((await current()).diaries.length,beforeMove.diaries.length);
const trip = async () => {now+=31000;await handlers['fish.explore_now']({});await tick()};
const energy = missing.vitals.energy;
for (summary of ['', '没有看到任何新发现', '看到了海浪和沙滩4', '出发时想做的事：去海边看看']) {
  await trip();
  assert.equal((await current()).vitals.energy,energy);
  assert.equal((await current()).diaries.length,2);
}
assert.equal(completed,2);
summary='海鸥在一条木船上停下';photo='4';response='{"title":"半截';
await trip();
assert.equal((await current()).pending_count,1);
assert.equal((await current()).diaries.length,2);
assert(!saved.get('fish_state_v2').pending[0].photo_key);
const spent=(await current()).vitals.energy, count=runs.length;
assert.equal(spent,energy-12);
await start();
assert.equal((await current()).pending_count,1);
const retry=async()=>{await handlers['fish.retry_diary']({});await tick()};
for(response of ['', '{}',diary(body),diary('出发时想做的事：沿着海滩一直走到木船那里')]){
  await retry();
  assert.equal((await current()).pending_count,1);
}
response=diary('一只白色海鸥在小木船上收起了翅膀');
await retry();await retry();
assert.equal((await current()).pending_count,0);
assert.equal((await current()).diaries.length,3);
assert.equal((await current()).vitals.energy,spent);
assert.equal(runs.length,count);
assert.equal(completed,8);
await handlers['fish.save_prefs']({auto_explore:true,allowed_apps:'tv.danmaku.bili,com.android.gallery3d,org.missing'});
summary='第一次看到特厨探店的天津菜，红亮的酱汁';
visit={page:'page1',picture:'0f0f0f0f0f0f0f0f',topic:'特厨探店天津菜',navigated:true};
photo='T';response=diary('特厨探店的天津菜红亮亮的，看得我摇尾巴');
await trip();
assert.deepEqual([...runs.at(-1).candidates],['tv.danmaku.bili']);
assert.equal(runs.at(-1).trigger,'manual');
const beforeRepeat=(await current()).vitals.energy;
assert.equal((await current()).diaries.length,4);
await start();
visit={...visit,picture:'0f0f0f0f0f0f0f0e',navigated:false};
summary='这一盘看上去真诱人，瞧那几粒葱花';photo='U';
await trip();
assert.equal((await current()).vitals.energy,beforeRepeat);
assert(runs.at(-1).recent_pages.includes('page1'));
visit={...visit,picture:'ff00ff00ff00ff00',topic:'天津菜特厨探店',navigated:true};
summary='美食栏目里的厨师说这是一道家常菜';
await trip();
assert.equal((await current()).vitals.energy,beforeRepeat);
assert.equal((await current()).diaries.length,4);
assert.equal((await handlers['fish.trip_trace']({})).length,0);
const logs=await handlers['fish.trip_trace']({confirm:true});
assert.equal(logs[0].reason,'repeat');
assert.equal(logs[0].steps[0].clickable,4);
assert.equal(logs[0].steps[0].issue,'timeout_web');
assert.equal(logs[0].steps[1].issue,'');
assert(logs.length<=10);
assert(!/SECRET|天津|0f0f|page1|example.reader/.test(JSON.stringify(logs)));
assert(!JSON.stringify(await current()).includes('"clickable"'));
idleMs=600000; now+=600000;
const seen = [];
ctx.agent.complete=async opts => {
  seen.push(opts);
  if (opts.system.includes('explore_phone')) return {status:'done',text:JSON.stringify({
    decision:'explore_phone',explore_goal:'去看相册',activity_label:'偷看相册',reason:'去相册',bubble:'偷看相册'})};
  return {status:'done',text:diary('潮间带有好多小螃蟹躲在石头后面')};
};
const prior=runs.length;
visit={page:'page2',picture:'3333333333333333',topic:'潮间带',navigated:true};
summary='在潮间带看见了小螃蟹';photo='V';
await handlers['fish.think_now']();await tick();
assert.equal(runs.length,prior+1);
assert(seen[0].prompt.includes('tv.danmaku.bili'));
assert(!seen[0].prompt.includes('gallery3d'));
assert.equal(runs.at(-1).activity_label,'发现公开内容');
assert.equal(runs.at(-1).trigger,'auto');
assert.equal(seen[0].trigger,'manual');
assert(!runs.at(-1).task.includes('去看相册'));
assert.equal((await current()).diaries.length,5);
// 额度不足有明确提示，不消耗体力，不误写手账，也不会在自动模式反复发请求。
now = Date.UTC(2026, 11, 13, 12);
const beforeQuota = await current();
result='budget_exceeded';
await trip();
const limited = await current();
assert.match(limited.report,/2503 Token.*5475.*0 点/);
assert.match(limited.bubble,/额度/);
assert.equal(limited.quota_limited,true);
assert.equal(limited.diaries.length,beforeQuota.diaries.length);
assert.equal(limited.vitals.energy,beforeQuota.vitals.energy);
assert.equal((await handlers['fish.trip_trace']({confirm:true}))[0].reason,'budget_exceeded');
const limitedAt=runs.length;
await handlers['fish.mode']({enable:true});
now+=200000;await fast();
assert.equal(runs.length,limitedAt);
await handlers['agent.budget_changed']();
assert.equal((await current()).quota_limited,false);
result='timeout';await fast();
assert.equal(runs.length,limitedAt+1);
await handlers['fish.mode']({enable:false});
let quietCalls=0;
ctx.agent.complete=async()=>{quietCalls++;return {status:'budget_exceeded',message:'今日剩余模型额度不足'}};
await handlers['fish.think_now']();await tick();
assert.equal(quietCalls,1);
assert.equal((await current()).quota_limited,true);
now=Date.UTC(2026,11,13,15,59,59);
intervals[15000]();await tick();
assert.equal(quietCalls,1);
now+=1000;
ctx.device.metrics=async()=>({temp_c:43}); // 深夜、过热均不增加模型请求
assert.equal((await current()).quota_limited,false);
intervals[15000]();await tick();
assert.equal(quietCalls,1);
now+=8*3600000;
ctx.device.metrics=async()=>({temp_c:28});
ctx.device.foreground=async()=>({online:true,activity:'org.news/.Home'});
saved.get('fish_state_v2').vitals.curiosity=90;
await start();intervals[15000]();await tick();
assert.equal(quietCalls,2);
result='error';await trip();
assert.match((await current()).report,/放风请求失败/);
assert.match((await current()).bubble,/放风请求失败/);
// 虚拟时间、旧存档和模拟模型。打开应用不等于找到了答案。
now=new Date(2027,0,5,10).getTime();
saved.clear();
saved.set('fish_state_v2',{wishes:[{id:4,text:'水母为什么会发光',pkg:'example.reader'}],
  diaries:[{id:2,ts:now-86400000,interest:'海洋',observation:'海里的蓝色小鱼躲进珊瑚'}]});
ctx.device.metrics=async()=>({temp_c:27});
idleMs=200000;result='done';visit=undefined;
let record={}, calls=0;
ctx.agent.complete=async opts=>{
  calls++;
  assert(opts.system.includes('outcome'));
  return {status:'done',text:JSON.stringify({title:'水母的秘密',interest:'水母',topic:'水母',
    body:'今天在海洋图鉴里读到一个有趣的小故事，第'+calls+'篇',emoji:'🌊',...record})};
};
await start();
assert.equal((await current()).interests[0].name,'海洋');
summary='我打开了海洋图鉴，看见浅蓝色的目录';photo='k';
record={outcome:'solved',evidence:'虚构的证据'};
await trip();
assert.equal((await current()).wishes[0].misses,1);
now+=610000;summary='部分水母体内有发光蛋白，原因还要再查';photo='l';
record={outcome:'clue',evidence:'水母体内有发光蛋白'};
await trip();
assert.equal((await current()).wishes[0].clue,record.evidence);
assert.equal(calls,2);
await start();
await actHint('emu');
now+=190000;
summary='钙离子结合后触发发光蛋白发出蓝光';photo='m';
record={outcome:'solved',evidence:'触发发光蛋白发出蓝光',followup:'哪些水母生活在深海'};
await handlers['fish.mode']({enable:true});await tick();
assert.match(runs.at(-1).task,/水母体内有发光蛋白/);
const updated=await current();
assert.equal(updated.diaries[0].fulfilled,'水母为什么会发光');
assert.equal(updated.wishes.length,1);
assert.equal(updated.wishes[0].text,record.followup);
assert(updated.interests[0].heat>50);
assert.equal(calls,3);
const stage=active=>handlers['fish.overlay_tick']({stage:{serial:'emu',user_active:active,user_idle_ms:active?0:9000}});
assert(!(await stage(true)).sharing);
now+=9500;
const shared=await stage(false);
assert(shared.sharing);
assert.match(shared.bubble,/触发发光蛋白发出蓝光/);
now+=16000;
assert(!(await stage(false)).sharing);
assert.equal(calls,3);
await handlers['fish.mode']({enable:false});
const oldHeat=updated.interests[0].heat;
now+=14*86400000;
assert((await current()).interests[0].heat<=Math.ceil(oldHeat/2));
for (let i=0;i<3;i++) {
  now+=3700000;summary='没有新的发现';photo='n';
  await trip();
}
assert.equal((await current()).wishes.length,0);
assert.equal(calls,3);
now=new Date(2027,0,23,2).getTime();
intervals[15000]();await tick();
assert.equal((await current()).mood_tag,'sleepy');
assert.equal(calls,3);
// 活动结束后低精力休息，切换设备会丢弃原舞台的分享，不消费另一轮模型请求。
now=new Date(2027,0,24,10).getTime();
const seed=saved.get('fish_state_v2');
seed.vitals.energy=35;
seed.retry_at=seed.rest_until=0;
await start();await actHint('emu');
summary='黑色的火山岩旁边长着一小片红珊瑚';photo='o';record={topic:'珊瑚礁'};
await handlers['fish.mode']({enable:true});await tick();
assert.equal(calls,4);
const trips=runs.length;
now+=45000;await fast();
assert.equal(runs.length,trips);
assert.equal((await current()).mood_tag,'sleepy');
await actHint('other');
now+=180000;await stage(true);now+=9000;
assert(!(await stage(false)).sharing);
await handlers['fish.mode']({enable:false});
now = new Date(2026,11,15,12).getTime();
saved.clear();
idleMs = 0;
await start();
await actHint('emu');
async function sample(fps) {
  ctx.device.metrics = async () => ({fps});
  now += 15000;
  intervals[15000]();
  await tick();
  return /帧率掉到/.test((await handlers['fish.overlay_tick']()).bubble);
}
assert.equal(await sample(17),false);
assert.equal(await sample(60),false);
assert.equal(await sample(15),false);
assert.equal(await sample(18),true);
assert.equal(saved.get('fish_state_v2').next_fps_hint,now+1800000);
assert.equal(await sample(16),false);
now+=1800000;
assert.equal(await sample(16),false);
assert.equal(await sample(16),true);
console.log('旧手账迁移、证据核对、追踪线索、兴趣衰减、一次分享、放下心愿和夜间休息通过');
console.log('限额不足、失败提示、自动暂停、保存恢复和北京时间零点重置通过');
console.log('放风模式、恢复、结算、安装列表与白名单、私密目标、页面和主题去重、诊断隔离通过');
