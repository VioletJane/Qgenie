import { definePlugin } from './sdk/index.js';
import { compare, snapshot, publish, renderReport } from './report.mjs';
import { randomUUID } from 'node:crypto';

import {labels,redact,ref,track,issues,needsTest,dismissed} from './issues.mjs';

const states = ['partial','untested','passed','failed','blocked','review','cancelled','not_applicable'];
const active=needsTest;
const number=n=>'C'+String(n).padStart(2,'0');
function identify(r){
  r.cases.forEach((c,i)=>{c.id??=number(i+1)});
  for(const c of r.cases)if(!c.issue&&['failed','review'].includes(c.status))c.issue={state:'suspected',at:c.at};
  r.nextId??=Math.max(0,...r.cases.map(c=>Number(c.id.slice(1))))+1;
  return r;
}
function audit(r){
  const todo=r.cases.filter(c=>c.status==='untested');
  const duplicates=[];
  const normalize=s=>(s||'').toLowerCase().replace(/[^\p{L}\p{N}]/gu,'');
  const pairs=s=>new Set(Array.from(s.slice(1),(_,i)=>s.slice(i,i+2)));
  const known=r.cases.filter(active).map(c=>({c,title:normalize(c.title),goal:normalize(c.expected)}));
  for(const {c,title,goal} of known){
    if(c.status!=='untested')continue;
    const parts=pairs(title),criteria=pairs(goal);
    for(const x of known){
      if(c===x.c||x.c.status==='untested'&&x.c.id<c.id)continue;
      const common=[...parts].filter(v=>x.title.includes(v)).length;
      const related=!goal||!x.goal||[...criteria].filter(v=>x.goal.includes(v)).length>=3;
      if((title&&title===x.title)||(goal.length>=8&&goal===x.goal)||
        (related&&common>=3&&common>=Math.min(parts.size,x.title.length-1)*0.5)){
        duplicates.push([c.id,x.c.id]);break;
      }
    }
  }
  const ids=status=>r.cases.filter(c=>active(c)&&c.status===status).map(c=>c.id);
  return {issues:issues(r),partial:ids("partial"),untested:todo.map(c=>c.id),blocked:ids('blocked'),review:ids('review'),possible_duplicates:duplicates,
    next:todo.slice(0,4).map(({id,title})=>({id,title}))};
}
const requireThat = (ok,msg) => { if (!ok) throw Error(msg); };
function field(v,n,required=false) {
  if (v==null) v='';
  requireThat(typeof v==='string' && v.length<=n && (!required || v.trim()),'字段为空或超过 '+n+' 字');
  return redact(v.trim());
}
function counts(r) {
  const c={total:r.cases.filter(active).length,partial:0,dismissed:0,cancelled:0,not_applicable:0,untested:0,passed:0,failed:0,blocked:0,review:0};
  for (const item of r.cases) c[dismissed(item)?'dismissed':item.status]++;
  return c;
}
function header(r) {
  const {cases,baseline,nextId,originalScope,purpose,partial_reason,installation,...data}=r;
  const stats=counts(r);
  return {...data,partial:!!partial_reason||!!(r.finished&&stats.untested),counts:stats};
}
function page(rows,offset=0,size=12) {
  requireThat(Number.isInteger(offset) && offset>=0,'无效的起始位置');
  return {items:rows.slice(offset,offset+size),next:offset+size<rows.length?offset+size:null};
}
function lookup(r){
  return r.cases.map(c=>[c.id,c.title,c.status,c.issue?.state].filter(Boolean).join(' | '));
}
function diagnose(r,item,old,error){
  const options=r.cases.filter(c=>active(c)&&['failed','review','partial'].includes(c.status))
    .slice(0,8).map(c=>c.id+' '+c.title.slice(0,30)).join('、');
  const who=old?[old.id,old.title,old.status,old.issue?.state].filter(Boolean).join(' · '):String(item.id||item.title||'新用例').slice(0,80);
  return Error(who+'：'+error.message+'。本批未写入。'+(options?'可核对的问题：'+options:'用 test_report(run) 核对编号'));
}
function assess(old,c,item,warnings){
  const incoming=item.checks||[];
  requireThat(Array.isArray(incoming)&&incoming.length<=12,'checks 最多 12 项');
  const map=new Map();
  for(const point of incoming){
    const name=field(point.name,96,true);
    requireThat(!map.has(name)&&['passed','failed','untested','blocked'].includes(point.status),'验收点重名或状态无效');
    const evidence=field(point.evidence,300);
    map.set(name,{name,status:point.status,evidence});
  }
  for(const {name} of old?.checks||[])if(!map.has(name))map.set(name,{name,status:'untested'});
  requireThat(map.size<=12,'验收点过多，请拆分用例');
  if(map.size)c.checks=[...map.values()];
  if(!['passed','partial','failed'].includes(c.status))return;
  const points=c.checks||[];
  if(c.status==='passed'&&!points.length){
    c.status='review';
    warnings.push(c.id+' 未列出验收点，请用 checks 逐项核对');
    return;
  }
  const good=points.filter(p=>p.status==='passed'&&(p.evidence||points.length===1&&(c.evidence||c.photo)));
  if(c.status==='partial'&&!good.length&&points.length){
    c.status=points.some(p=>p.status==='failed')&&c.steps.length?'failed':'review';
    warnings.push(c.id+' 没有已验证通过的验收点');
  }
  if(c.status==='passed'&&good.length!==points.length){
    c.status=good.length?'partial':points.some(p=>p.status==='failed')?'failed':'review';
    warnings.push(c.id+' 未全部验证：'+points.filter(p=>!good.includes(p)).map(p=>p.name).join('、'));
  }
  if(c.status==='failed'&&!c.steps.length)c.status='review';
  if(c.status==='partial'&&points.some(p=>p.status==='failed'))c.severity=item.severity||old?.severity||'medium';
  if(!c.evidence)c.evidence=points.filter(p=>p.evidence).map(p=>p.name+' · '+p.evidence).join('；').slice(0,1000);
}
function update(old,item) {
  const title=field(item.title??old?.title,96,true);
  if(item.status&&item.status===old?.status&&item.decision&&!item.actual&&!item.expected&&!item.steps&&!item.checks)delete item.status;
  if(old&&item.status==null){
    requireThat(item.title||item.decision||item.note||item.evidence||item.actual,'请填写 status 或 decision');
    requireThat(!item.checks&&item.steps==null&&item.expected==null,'修改步骤、预期或验收点时请一并填写 status');
    const c={...old,title};
    if(item.actual)c.actual=field(item.actual,700,true);
    if(item.evidence){
      c.evidence=field(item.evidence,1000,true);
      c.evidence_type=item.evidence_type||'other';
    }
    return c;
  }
  const status=item.status;
  requireThat(states.includes(status),'未知测试状态');
  const steps=item.steps ?? old?.steps ?? [];
  requireThat(Array.isArray(steps)&&steps.length<=20,'每条用例最多 20 步');
  const c={title,status,steps:steps.map(x=>field(x,200,true)),expected:field(item.expected??old?.expected,500),
    actual:field(item.actual,700),evidence:field(item.evidence,1000),at:Date.now()};
  if(c.evidence){
    c.evidence_type=item.evidence_type||'other';
    requireThat(['screen','log','state','source','other'].includes(c.evidence_type),'未知证据类型');
  }
  if (item.severity)requireThat(['high','medium','low'].includes(item.severity),'severity 请选择 high、medium 或 low');
  if (status==='failed') {
    c.severity=item.severity??old?.severity??'medium';
    requireThat(['high','medium','low'].includes(c.severity)&&c.steps.length,'缺陷需填写复现步骤和有效严重程度');
  }
  if (status==='blocked'||!active(c)) requireThat(c.actual,'请填写阻塞、取消或不适用的原因');
  if (status==='passed'||status==='failed'||status==='partial') requireThat(c.expected&&c.actual,'通过或失败需记录预期与实际结果');
  return c;
}

export default definePlugin(ctx=>{
  const db=ctx.store;
  let queue=Promise.resolve();
  function serial(fn) {
    return (args,context)=>{
      const work=queue.then(()=>fn(args||{},context));
      queue=work.catch(()=>{});
      return work;
    };
  }
  const index=async()=>await db.get('runs')||[];
  async function read(id) {
    requireThat(typeof id==='string' && /^T-[0-9a-f]{12}$/.test(id),'需要有效的测试编号');
    const r=await db.get(id);
    requireThat(r?.id===id,'未找到测试记录，请重新列出');
    return identify(r);
  }
  async function save(r,ops=[]) {
    const rows=(await index()).filter(x=>x.id!==r.id);
    requireThat(rows.length<100,'已达 100 份记录，请在测试工坊中清理旧记录');
    r.at=Math.max(Date.now(),(r.at||0)+1);
    requireThat(Buffer.byteLength(JSON.stringify(r))<240*1024,'记录较大，请另建测试或缩短证据');
    rows.unshift(header(r));
    await db.tx([...ops,['set',r.id,r],['set','runs',rows]]);
  }
  const online=async()=> (await ctx.device.list()).filter(d=>d.state==='device' && d.serial)
    .map(({serial,avd})=>({serial,device:avd||serial}));
  async function target(name,r) {
    const found=(await online()).filter(d=>!name || d.serial===name || d.device===name);
    requireThat(found.length===1,found.length?'多台设备在线，请明确指定 device':'测试设备未连接');
    const d=found[0];
    requireThat(!r || (r.device===d.device && r.serial===d.serial),'设备绑定已变化，本次未写入。请核实实例后另建测试');
    return d;
  }
  function detail(r,offset,ids) {
    if(ids!=null)requireThat(Array.isArray(ids)&&ids.length>0&&ids.length<=6&&ids.every(id=>r.cases.some(c=>c.id===id)),'请传入 1–6 个有效编号。'+lookup(r).join('；'));
    const result=ids?{items:ids.map(id=>r.cases.find(c=>c.id===id)),next:null}:offset!=null?page(r.cases,offset,6):{items:[],next:null};
    const index=ids||offset!=null?undefined:lookup(r);
    const before=r.upgrade?(ids?result.items:r.cases.slice(offset||0,(offset||0)+6)).map(c=>({id:c.id,actual:c.before})):undefined;
    return {...header(r),invocation:undefined,before,index,installation:r.installation,purpose:r.purpose,originalScope:r.originalScope,partial_reason:r.partial_reason,run:r.id,...result,items:result.items.map(({photo,...c})=>photo?{...c,photo:{w:photo.w,h:photo.h,at:photo.at}}:c)};
  }
  function group(rows){
    const byId=new Map(rows.map(r=>[r.id,r])),groups=new Map();
    for(const {invocation,...row} of rows){
      let root=row;
      for(let n=0;n<rows.length&&byId.has(root.base);n++)root=byId.get(root.base);
      const id=root.task||root.base||root.id;
      if(!groups.has(id))groups.set(id,[]);
      groups.get(id).push(row);
    }
    return Array.from(groups,([task,runs])=>{
      runs.sort((a,b)=>b.created-a.created||b.at-a.at);
      const [latest,...history]=runs;
      return {...latest,task,history};
    });
  }
  async function identity(d,pkg) {
    if(!pkg.startsWith('dev.qgenie.a'))return null;
    const result=await ctx.device.installedBuild(d.serial,pkg);
    requireThat(result?.package===pkg&&/^[a-f0-9]{64}$/.test(result.sha256),'当前安装版本无法核对');
    const v=result.artifact;
    if(v)requireThat(v.sha256===result.sha256&&v.build,'安装包与构建摘要不同');
    return {digest:result.sha256,build:v?.build||'',version:v?.name||'',code:v?.code};
  }
  async function verify(r){
    if(!r.digest)return;
    const current=await identity(r,r.package);
    requireThat(current?.digest===r.digest,'安装版本已变化，请核对目标并使用 regress 建立新一轮测试，原记录已保留');
  }
  const sameProject=(x,r)=>['package','device','serial','provider','project'].every(k=>x[k]===r[k]);
  function replacement(r,rows){
    if(r.finished||r.supersededBy||r.cases.some(c=>c.status!=='untested'||c.actual||c.evidence||c.photo||c.issue||
        c.checks?.some(p=>p.status!=='untested'||p.evidence)))return;
    const current=group(rows).find(x=>x.history.some(h=>h.id===r.id));
    if(current&&sameProject(current,r)&&current.created>r.created)return current.id;
  }
  async function open(a,{invocation}={}) {
    if(a.action==='list') {
      const rows=await index();
      const matching=rows.filter(x=>(!a.package||x.package===a.package)&&(!a.device||[x.serial,x.device].includes(a.device))&&
        (!a.provider||x.provider===a.provider)&&(!a.project||x.project===a.project));
      const tasks=group(matching.filter(x=>!a.build||x.build===a.build));
      const candidates=a.package&&a.build&&!tasks.length?matching.filter(x=>x.build&&!x.supersededBy&&x.counts.total):[];
      candidates.sort((a,b)=>b.created-a.created);
      const prior=candidates.find(x=>invocation&&x.invocation===invocation)||candidates[0];
      return {...page(tasks.map(({history,scope,...x})=>({...x,rounds:history.length+1})),a.offset),
        reuse:prior?{run:prior.id,device:prior.device,scope:prior.scope,action:'regress',note:'核对实例后可沿用该轮用例，结果需重新验证'}:undefined,
        online:await online().catch(()=>[])};
    }
    if(a.action==='resume') {
      const r=await read(a.run);
      requireThat(!a.build||a.build===r.build,'指定构建与测试记录不符，请按构建查询或从原记录发起回归');
      await target(a.device,r);
      if(!r.finished&&!r.supersededBy)await verify(r);
      const followups=(await index()).filter(x=>x.base===r.id).slice(0,5).map(({id,build,device,finished,counts})=>({run:id,build,device,finished,counts}));
      return {...detail(r,a.offset),check:audit(r),followups};
    }
    requireThat(['create','regress'].includes(a.action),'请选择有效的测试操作');
    const source=a.action==='regress'?await read(a.run):null;
    const pkg=field(a.package??source?.package,160,true);
    requireThat(!source||source.package===pkg,'回归需要相同包名');
    let build=field(a.build,100);
    requireThat(!build||/^[a-zA-Z0-9_-]+$/.test(build),'请填写实际构建编号');
    requireThat(/^[a-zA-Z]\w*(\.[a-zA-Z]\w*)+$/.test(pkg),'需要实际的 Android 应用包名');
    const d=await target(a.device);
    const live=await identity(d,pkg);
    if(live){
      requireThat(!build||build===live.build,'已安装的 APK 与指定构建不符，请核对实例并安装指定版本后再建档，或改选当前安装的构建');
      build=live.build;
    }
    const r={id:'T-'+randomUUID().replaceAll('-','').slice(0,12),...d,
      provider:ref(a.provider)||source?.provider||'',project:ref(a.project)||source?.project||'',
      installation:field(a.installation,300),build,purpose:field(a.purpose,240),app:field(a.app,60)||source?.app||pkg,package:pkg,version:field(a.version,48),scope:field(a.scope,180)||source?.scope||"",
      created:Date.now(),finished:false,cases:[]};
    if(live){
      r.digest=live.digest;
      r.versionCode=live.code;
      r.version=live.version||r.version;
      r.installation='设备 APK SHA-256 '+r.digest+(build?' · 已匹配构建 '+build+' · 版本号 '+live.code:' · 无本机构建匹配');
      if(build){
        requireThat(!r.provider||r.provider==='com.qgenie.workshop','构建来源不匹配');
        r.provider='com.qgenie.workshop';
        r.project ||= pkg;
      }
    }
    if(invocation){
      r.invocation=invocation;
      const prior=(await index()).filter(x=>x.invocation===invocation&&sameProject(x,r)).sort((a,b)=>b.created-a.created)[0];
      if(prior)r.created=Math.max(r.created,prior.created+1);
      if(!source&&prior)r.task=prior.task||prior.id;
    }
    if(source){
      requireThat(['failed','all','upgrade',undefined].includes(a.only),'未知复测范围');
      const ids=a.ids;
      if(ids!=null)requireThat(Array.isArray(ids)&&ids.length&&new Set(ids).size===ids.length&&a.only!=='failed','选择有效且不重复的编号，不能同时指定仅缺陷');
      if(source.project&&source.project!==r.project||source.provider&&source.provider!==r.provider)throw Error('工程来源与基线冲突，请重新核对');
      const chosen=source.cases.filter(c=>needsTest(c)&&(ids?ids.includes(c.id):a.only!=='failed'||c.status==='failed'||c.checks?.some(p=>p.status==='failed')));
      if(ids)requireThat(chosen.length===ids.length,'选择中有不存在或已排除的用例');
      for(const c of chosen)if(c.issue?.state==='changed'&&(!c.issue.candidate||c.issue.candidate!==build))
        throw Error('候选构建缺失或不匹配，请先用 changed 记录 candidate 并核对已安装构建');
      if(a.only==='upgrade'){
        requireThat(source.finished&&source.device===r.device&&source.serial===r.serial,'升级复测需同一设备上的已结束基线');
        requireThat(source.build&&build&&build!==source.build&&live?.code>source.versionCode&&source.digest!==r.digest,'需已核实的更高版本与含版本号的基线');
        requireThat(chosen.length&&chosen.every(c=>c.actual&&(c.evidence||c.checks?.some(p=>p.evidence))),'请只选择有旧版实测结果和证据的编号');
        r.upgrade={from:source.versionCode,to:live.code,build:source.build};
        r.installation+=' · 升级对照 '+source.versionCode+' → '+live.code+' · 请核对原数据';
      }
      r.nextId=source.nextId;
      requireThat(chosen.length,'没有可复测的用例');
      r.only=r.upgrade?'upgrade':ids?'selected':a.only||'all';
      r.base=source.id;
      r.task=source.task||source.base||source.id;
      r.baseline=snapshot(source,chosen);
      r.cases=chosen.map(({id,title,steps,expected,issue,checks,actual})=>({id,title,steps,expected,...(r.upgrade?{before:actual}:{}),checks:r.upgrade?[{name:'升级前后数据对照',status:'untested'}]:checks?.map(x=>({name:x.name,status:'untested'})),status:'untested',actual:'',evidence:'',at:r.created,
        ...(issue?.state==='changed'?{issue:{state:'pending',origin:source.id,note:issue.note,candidate:issue.candidate}}:{})}));
    }
    if(a.offset!=null)page([],a.offset);
    await save(identify(r));
    return detail(r,a.offset);
  }

  // 取证授权仅限单份测试、本次插件运行，截图不进入模型和会话文本。
  const allow=new Set();
  const chunk=180*1024;
  const drop=photo=>Array.from({length:photo?.parts||0},(_,i)=>['del',photo.key+i]);
  async function capture(r,ops,freed) {
    requireThat(allow.has(r.id),'请先在测试详情中允许截图');
    const check=async()=>{
      const fg=await ctx.device.foreground(r.serial);
      requireThat(fg.online && fg.activity?.split('/')[0]===r.package,'前台应用与测试目标不符');
      return fg.activity;
    };
    const activity=await check();
    const {png,w,h}=await ctx.device.screenshot(r.serial);
    requireThat(await check()===activity && allow.has(r.id),'页面或取证权限变化');
    requireThat(png?.startsWith('iVBORw0KGgo') && w>0 && h>0,'未取得有效 PNG');
    const parts=Math.ceil(png.length/chunk);
    requireThat(parts+(await db.keys('shot:')).length-freed<=5,'截图空间不足，请清理旧截图或改用文字证据');
    const key='shot:'+randomUUID()+':';
    for(let i=0;i<parts;i++) ops.push(['set',key+i,png.slice(i*chunk,(i+1)*chunk)]);
    return {key,parts,w,h,at:Date.now()};
  }
  async function record(a) {
    const r=await read(a.run);
    requireThat(!r.supersededBy,"该轮已替代，请先恢复或改用 "+r.supersededBy);
    requireThat(Array.isArray(a.cases)&&a.cases.length>0&&a.cases.length<=12,'每次记录 1–12 条用例');
    requireThat(!a.capture || a.cases.length===1,'截图只可关联一条用例');
    await target(a.device,r);
    const measured=a.capture||a.cases.some(c=>c.status||c.checks||c.actual||c.evidence);
    if(measured)await verify(r);
    for(const field of ['provider','project'])if(a[field]!=null){
      const value=ref(a[field]);
      requireThat(value&&(!r[field]||value===r[field]),'来源已绑定，不能替换原工程');
      r[field]=value;
    }
    if(a.scope!=null){r.originalScope??=r.scope;r.scope=field(a.scope,180,true)}
    if(a.purpose!=null)r.purpose=field(a.purpose,240,true);
    const ops=[], seen=new Set(), targets=new Set(), warnings=[],saved=[];
    for(const item of a.cases) {
      const i=r.cases.findIndex(c=>item.id!=null?c.id===item.id:c.title===item.title?.trim());
      const old=r.cases[i];
      if(item.id!=null&&!old){
        const ids=r.cases.map(c=>c.id).join('、')||'无';
        throw Error('编号 '+String(item.id).slice(0,32)+' 不存在，本批未写入。本轮已有编号：'+ids+'。新建省略 id，例如 {"title":"启动","expected":"显示首页","status":"untested"}');
      }
      try {
      if(item.merge_into!=null){
        const dest=r.cases.find(c=>c.id===item.merge_into);
        requireThat(item.id&&old.status==='untested'&&!old.photo&&!old.evidence&&!old.actual&&dest&&active(dest)&&dest!==old&&!a.capture&&
          !seen.has(item.id)&&!targets.has(item.id)&&Object.keys(item).every(k=>k==='id'||k==='merge_into'),'仅可把没有证据的未测项合并到另一有效编号');
        if(dest.status==='untested'){
          if(!dest.steps.length)dest.steps=old.steps;
          if(!dest.expected)dest.expected=old.expected;
        }
        r.cases.splice(i,1);
        targets.add(dest.id);seen.add(old.id);saved.push({id:old.id,merged_into:dest.id});
        continue;
      }
      if(!item.status&&item.checks)item.status=item.actual?'passed':'untested';
      if(!item.status&&!old&&item.expected)item.status='untested';
      const c=update(old,item);
      c.id=old?.id??number(r.nextId++);
      requireThat(!seen.has(c.id)&&!r.cases.some(x=>x!==old&&x.title===c.title),'批次重复或标题冲突，请核对编号');
      seen.add(c.id);
      if(a.capture) {
        requireThat(item.status,"截图请随新的实测结果提交");
        try { c.photo=await capture(r,ops,old?.photo?.parts||0); }
        catch(e) { warnings.push('未截图：'+e.message); }
      }
      if (old?.photo && !c.photo && !a.capture && old.actual===c.actual && old.status===c.status && old.expected===c.expected && JSON.stringify(old.steps)===JSON.stringify(c.steps)) c.photo=old.photo;
      if(old?.photo&&a.capture&&!c.photo)throw Error(warnings.join('；')+'。已保留旧记录，请核实后重试或改用文字证据');
      if(old?.photo&&old.photo.key!==c.photo?.key)ops.push(...drop(old.photo));
      if(item.status)assess(old,c,item,warnings);
      if(old?.before&&r.upgrade){
        c.before=old.before;
        if(c.status==='passed')requireThat(c.checks?.some(x=>x.name==='升级前后数据对照'&&x.status==='passed'&&x.evidence),'需填写升级前后数据对照证据');
      }
      if(['passed','failed','partial'].includes(c.status)&&(!c.evidence||c.evidence_type==='source')&&!c.photo) {
        c.status='review';delete c.severity;
        warnings.push(c.title+' 缺少证据，已标记待复核');
      }
      if(item.note&&!item.decision)c.note=field(item.note,500,true);
      if(item.decision==='confirmed'&&c.status==='review'&&item.status){
        warnings.push(c.id+' 证据不足，未确认缺陷');
        c.note=field(item.note,500);
        delete item.decision;
      }
      track(r,c,old,item);
      if(item.status&&c.status==='passed'&&c.issue?.state==='pending')warnings.push(c.id+' 当前通过，但安装、独立证据或复测条件不足，暂不判为已修复');
      saved.push({id:c.id,title:c.title,status:c.status,issue:c.issue?.state});
      if(i===-1) r.cases.push(c);
      else r.cases[i]=c;
      }catch(error){throw diagnose(r,item,old,error)}
    }
    requireThat(r.cases.length<=100,'单份测试最多 100 条用例');
    if(a.capture){await target(r.serial,r);await verify(r);}
    r.finished=false;delete r.partial_reason;
    await save(r,ops);
    const check=audit(r);
    return {run:r.id,saved,next:check.next[0],duplicates:check.possible_duplicates.length?check.possible_duplicates:undefined,updated:seen.size,captured:!!(a.capture&&ops.some(op=>op[0]==='set')),warnings};
  }
  async function report(a) {
    const r=await read(a.run);
    const base=await reference(r,a.baseline);
    const diff=compare(r,base);
    const changes=diff&&Array.isArray(a.ids)?diff.changes.filter(x=>r.cases.some(c=>a.ids.includes(c.id)&&c.title===x.title)):diff?.changes;
    const extra=diff?{comparison:{base:diff.base,counts:diff.counts,...(a.finish?{}:page(changes,a.offset,6))}}:{};
    const check=audit(r);
    extra.check=check;
    if(a.finish){
      requireThat(!r.supersededBy,"该轮已替代，不能收尾");
      requireThat(r.cases.length,'尚无用例，无法生成报告');
      const reason=field(a.partial_reason,300);
      if(check.untested.length&&!reason)return {...detail(r,a.offset),...extra,finished:false,needs_attention:true,
        message:'还有未测项。先核对重复编号、补测或说明不适用原因。确实无法继续才传 partial_reason。'};
      r.partial_reason=check.untested.length?reason:'';
    }
    const data=detail(r,a.offset,a.ids);
    if(a.format){
      try{ extra.exported=await publish(ctx,r,diff,a.format); }
      catch(e){ if(!a.finish&&!r.finished)throw e;extra.exportError=e.message; }
    }
    if(a.finish||r.finished){
      extra.downloadable=true;
      extra.exported??=false;
      extra.message=extra.exported?'报告可从成果卡下载，已另存到授权目录。':
        extra.exportError?'另存失败，仍可从成果卡直接下载报告。':'报告已就绪，可从成果卡直接下载，无需另存文件。';
    }
    if(!a.finish)return {...data,...extra};
    const c=counts(r);
    const excluded=c.cancelled+c.not_applicable+c.dismissed;
    const summary=[...Object.entries(check.issues.counts).map(([s,n])=>n+' '+labels[s]),...(r.partial_reason?['部分报告']:[]),...(excluded?[excluded+' 已排除']:[]),...(r.only==='failed'?['仅复测缺陷']:[]),c.passed+' 通过',c.failed+' 失败',c.partial+' 部分通过',c.blocked+' 阻塞',c.review+' 待复核',c.untested+' 未测试'].join(' · ');
    r.finished=true;
    await save(r);
    allow.delete(r.id);
    return {run:r.id,package:r.package,build:r.build,sha256:r.digest,finished:true,
      partial:!!r.partial_reason,counts:c,...extra,artifacts:[{id:r.id,kind:'report',action:'settings',status:'ready',
      label:(r.app+' · 测试报告').slice(0,64),summary,verification:c.failed?'failed':c.total&&c.passed===c.total&&!check.issues.pending.length?'passed':'pending'}]};
  }
  for(const [name,run] of Object.entries({test_open:open,test_record:record,test_report:report}))
    ctx.tools.register({name,run:serial(run)});
  async function reference(r,id){
    if(id==='')return null;
    if(!id||id===r.base)return r.baseline;
    const other=await read(id);
    requireThat(other.id!==r.id&&other.package===r.package,'仅可比较同包的不同记录');
    return snapshot(other,other.cases);
  }
  ctx.handle('qa.markdown',serial(async a=>{
    const r=await read(a.id);
    requireThat(r.finished,'请先完成测试报告');
    return renderReport(r,compare(r,r.baseline),'md');
  }));
  ctx.handle('qa.export',serial(async a=>{
    const r=await read(a.id);
    requireThat(r.at===a.at,'记录已变化，请刷新');
    return publish(ctx,r,compare(r,await reference(r,a.baseline)),a.format);
  }));
  ctx.handle('qa.compare',serial(async a=>{
    const r=await read(a.id);
    requireThat(r.at===a.at,'记录已变化，请刷新');
    return compare(r,await reference(r,a.baseline));
  }));
  ctx.handle('qa.list',serial(async()=>group(await index())));
  ctx.handle('qa.supersede',serial(async a=>{
    const r=await read(a.id);
    requireThat(a.at===r.at,'测试已更新，请刷新');
    if(a.undo&&r.supersededBy)delete r.supersededBy;
    else{
      requireThat(a.by&&a.by===replacement(r,await index()),'仅能替代没有证据的未完成旧轮次，请刷新');
      r.supersededBy=a.by;
    }
    await save(r);
    allow.delete(r.id);
    return true;
  }));
  ctx.handle('qa.detail',serial(async a=>{
    const r=await read(a.id),rows=await index();
    return {...r,invocation:undefined,replacement:replacement(r,rows),counts:counts(r),issueLabels:labels,
      check:audit(r),comparison:compare(r,r.baseline),capture:allow.has(a.id),
      options:rows.filter(x=>x.package===r.package&&x.id!==r.id&&x.id!==r.base).map(({invocation,...row})=>row)};
  }));
  ctx.handle('qa.allow',serial(async a=>{
    const r=await read(a.id);
    requireThat(!r.supersededBy,'该轮已替代');
    if(a.enabled===true) allow.add(r.id); else allow.delete(r.id);
    return allow.has(r.id);
  }));
  ctx.handle('qa.photo',serial(async a=>{
    const r=await read(a.id),p=r.cases.find(c=>c.title===a.title)?.photo;
    requireThat(p && p.key===a.key,'截图已更新或删除，请刷新');
    const pieces=await Promise.all(drop(p).map(([,k])=>db.get(k)));
    requireThat(pieces.every(Boolean),'截图不完整');
    return pieces.join('');
  }));
  ctx.handle('qa.remove',serial(async a=>{
    const r=await read(a.id);
    requireThat(a.at===r.at,'测试已更新，请刷新后重试');
    if(a.photo) {
      const c=r.cases.find(c=>c.photo?.key===a.photo);
      requireThat(c,'未找到截图');
      const ops=drop(c.photo);
      delete c.photo;
      if((!c.evidence||c.evidence_type==='source') && ['passed','failed','partial'].includes(c.status)) {
        c.status='review';delete c.severity;c.issue={state:'suspected',at:Date.now()};r.finished=false;
      }
      await save(r,ops);
    } else {
      await db.tx([...r.cases.flatMap(c=>drop(c.photo)),['del',r.id],['set','runs',(await index()).filter(x=>x.id!==r.id)]]);
      allow.delete(r.id);
    }
    return true;
  }));
});
