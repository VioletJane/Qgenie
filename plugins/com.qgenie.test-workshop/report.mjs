import {randomUUID} from 'node:crypto';
import {dismissed,signature,labels as issueLabels,issues} from './issues.mjs';
export function snapshot(r,items){
  return {id:r.id,device:r.device,serial:r.serial,build:r.build,version:r.version,at:r.at,
    rows:items.map(c=>({id:c.id,title:c.title,status:c.status,sig:signature(c),...(c.issue?.state==='changed'?{candidate:c.issue.candidate,change:c.issue.note,previous:c.evidence?.slice(0,240),actual:c.actual?.slice(0,200),severity:c.severity}:{})}))};
}
const labels={partial:'部分通过',passed:'通过',failed:'失败',blocked:'阻塞',review:'待复核',untested:'未测试',cancelled:'已取消',not_applicable:'不适用'};
export function compare(r,base){
  if(!base)return null;
  const {rows,serial,...info}=base,old=new Map(rows.map(c=>[c.title,c])),changes=[],counts={};
  function add(title,kind,before,after){
    counts[kind]=(counts[kind]||0)+1;
    changes.push({title,kind,before,after});
  }
  const sameLine=r.base===base.id&&rows.every(x=>x.id);
  for(const c of r.cases){
    const last=sameLine?rows.find(x=>x.id===c.id):old.get(c.title);
    if(last)old.delete(last.title);
    const a=last?.status,b=c.status;
    const k=b==='partial'?'部分通过':['cancelled','not_applicable'].includes(b)?labels[b]:!last?'新增用例':signature(c)!==last.sig?'条件变化':
      !['passed','failed'].includes(b)?'待验证':
      b==='failed'?(a==='passed'?'出现回退':a==='failed'?'仍失败':'首次失败'):
      a==='failed'?(c.issue?.state==='fixed'&&c.issue.origin===base.id?'已修复':'复测通过'):a==='passed'?'持续通过':'首次通过';
    add(c.title,k,labels[a],labels[b]);
  }
  for(const c of old.values())add(c.title,'本次未覆盖',labels[c.status]);
  return {base:info,counts,changes};
}
const esc=s=>String(s).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;');
const md=s=>esc(s).replace(/([\\[\]*_#|~!()+>\x60.-])/g,'\\$1').replace(/\r?\n/g,'  \n    ');
export function renderReport(r,diff,format){
  if(!['html','md'].includes(format)||!r.cases.length)throw Error('需要有效格式和测试用例');
  const html=format==='html',lines=[];
  function line(s,level=0){
    const tag=level?'h'+level:'p';
    lines.push(html?'<'+tag+'>'+esc(s)+'</'+tag+'>':(level?'#'.repeat(level)+' ':'')+md(s));
  }
  if(html)lines.push('<!doctype html><html lang="zh"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><meta http-equiv="Content-Security-Policy" content="default-src \'none\';style-src \'unsafe-inline\'"><title>测试报告</title><style>body{font:15px/1.7 system-ui;color:#20332c;max-width:840px;margin:auto;padding:5%;overflow-wrap:anywhere}h1,h2{color:#116846}h3{border-top:1px solid #dde7e1;padding-top:16px;break-after:avoid}p{white-space:pre-wrap;margin:6px 0}</style><body>');
  line(r.app+' · 测试报告',1);
  line([r.package,r.version,r.build,r.device,r.id,new Date(r.at).toISOString()].filter(Boolean).join(' · '));
  if(r.provider||r.project)line('工程 · '+[r.provider,r.project].filter(Boolean).join(' / '));
  if(r.base)line('来源测试 · '+r.base+(r.only==='selected'?' · 选定范围':r.only==='failed'?' · 仅复测缺陷':''));
  if(r.installation)line('安装核验 · '+r.installation);
  const stats=Object.entries(issues(r).counts).map(([s,n])=>issueLabels[s]+' '+n);
  if(stats.length)line(stats.join(' · '));
  if(r.purpose)line(r.purpose);
  if(r.originalScope&&r.scope!==r.originalScope)line('原范围 · '+r.originalScope);
  if(r.scope)line('范围 · '+r.scope);
  if(r.partial_reason)line('部分报告 · '+r.partial_reason);
  line([...Object.keys(labels).map(k=>[labels[k],r.cases.filter(c=>!dismissed(c)&&c.status===k).length]),['误报或符合设计',r.cases.filter(dismissed).length]].filter(([,n])=>n).map(([k,n])=>k+' '+n).join(' · '));
  if(diff){
    const b=diff.base;
    line('对比记录',2);
    line([b.id,b.device,b.version,b.build,r.only==='failed'&&r.base===b.id?'仅复测缺陷':''].filter(Boolean).join(' · '));
    for(const c of diff.changes)line(c.kind+' · '+c.title+'（'+(c.before||'—')+' → '+(c.after||'—')+'）');
  }
  line('测试明细',2);
  for(const c of r.cases){
    line(c.id+' · '+(dismissed(c)?issueLabels[c.issue.state]:labels[c.status])+' · '+c.title+(c.severity?' · '+({high:'高',medium:'中',low:'低'})[c.severity]+'严重度':''),3);
    if(c.issue){
      line('处理 · '+[issueLabels[c.issue.state],c.issue.candidate,c.issue.note].filter(Boolean).join(' · '));
      if(c.issue.confirmation&&c.issue.confirmation!==c.issue.note)line('确认依据 · '+c.issue.confirmation);
      const prev=r.baseline?.rows.find(x=>x.id===c.id);
      if(prev?.actual)line('原始现象 · '+prev.actual);
      if(prev?.previous)line('原始证据摘要 · '+prev.previous);
    }
    for(const point of c.checks||[])line('验收 · '+point.name+' · '+labels[point.status]+(point.evidence?' · '+point.evidence:''));
    if(c.note)line('备注 · '+c.note);
    if(!c.checks?.length&&c.status==='passed')line('历史结论，未逐项核验');
    c.steps.forEach((s,i)=>line((i+1)+'. '+s));
    for(const [k,v] of [['预期',c.expected],['升级前',c.before],['实际',c.actual],['证据',c.evidence]])if(v)line(k+' · '+v);
    if(c.photo)line('截图仅在本机测试详情中查看');
  }
  if(html)lines.push('</body></html>');
  const body=lines.join('\n\n');
  if(Buffer.byteLength(body)>512*1024)throw Error('报告超过 512 KiB，请缩短记录后再导出');
  return body;
}
export async function publish(ctx,r,diff,format){
  const body=renderReport(r,diff,format);
  return ctx.fs.write('QA-'+r.id+'-'+randomUUID().slice(0,8)+'.'+format,body);
}
