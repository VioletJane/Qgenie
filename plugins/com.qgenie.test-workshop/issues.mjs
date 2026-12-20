import {createHash} from 'node:crypto';

export const labels={
  suspected:'疑似缺陷',confirmed:'已确认',changed:'已修改',pending:'待验证',
  fixed:'已修复',persists:'仍存在',dismissed:'误报',by_design:'符合设计',deferred:'暂缓'
};
const reasons=new Set(['confirmed','changed','dismissed','by_design','deferred']);
export const dismissed=c=>['dismissed','by_design'].includes(c.issue?.state);
export const needsTest=c=>!dismissed(c)&&!['cancelled','not_applicable'].includes(c.status);
export const signature=c=>createHash('sha256').update(JSON.stringify([c.expected,c.steps])).digest('hex');
export function redact(s){
  return s.replace(/\bBearer\s+[\w.~+\/=-]+/gi,'Bearer [已隐藏]')
    .replace(/((?:password|passwd|secret|api[_-]?key|access[_-]?token|token|密码)\s*["']?\s*[:=]\s*["']?)[^\s,;"'&]+/gi,'$1[已隐藏]')
    .replace(/\b1[3-9]\d{9}\b/g,'[手机号]');
}
export function ref(s){
  if(s==null||s==='')return '';
  if(typeof s!=='string'||!/^[\w.-]{1,100}$/.test(s)||s==='.'||s==='..')throw Error('工程与构建标识须为 1–100 位字母、数字、点、下划线或短横线');
  return s;
}
export function track(r,c,old,item){
  const action=item.decision;
  let issue=old?.issue;
  const row=r.baseline?.rows.find(x=>x.id===c.id);
  if(item.status){
    const repeated=c.status==='passed'&&row?.candidate&&row.previous&&row.previous===c.evidence?.slice(0,240);
    const fresh=(c.evidence&&c.evidence_type!=='source'&&!repeated)||c.photo;
    const same=row?.sig===signature(c);
    const linked=row?.candidate&&row.candidate===r.build&&r.build!==r.baseline.build;
    if(linked){
      const valid=same&&fresh&&r.installation&&(!r.package.startsWith("dev.qgenie.a")||!!r.digest)&&r.device===r.baseline.device&&r.serial===r.baseline.serial;
      const state=valid&&c.status==='passed'?'fixed':valid&&c.status==='failed'?'persists':'pending';
      issue={state,note:row.change,origin:r.base,candidate:row.candidate,at:Date.now()};
    }else if(['failed','review','partial'].includes(c.status)){
      issue={state:'suspected',at:Date.now()};
    }else issue=undefined;
    if(old?.issue?.state==='changed')throw Error('修改后请用 regress 建立新版本记录，保留原始失败现场');
  }
  if(action){
    if(item.status&&action==='changed')throw Error('请单独提交修改进度，保留失败证据');
    if(!reasons.has(action)||!issue||!['review','failed','partial'].includes(c.status))throw Error('decision 需要问题记录。核对编号，或提交 status=failed、steps、expected、actual 和 evidence；修复结论由回归产生');
    if(!item.note&&action==='confirmed')item.note=(c.evidence||c.actual).slice(0,500);
    if(typeof item.note!=='string'||!item.note.trim()||item.note.length>500)throw Error('请用 note 提供判断或修改依据（最多 500 字）');
    if(action==='confirmed'&&!((c.status==='failed'||c.status==='partial'&&c.checks?.some(p=>p.status==='failed'))&&c.steps.length&&c.expected&&c.actual&&(c.evidence&&c.evidence_type!=='source'||c.photo)))throw Error('确认缺陷需要失败记录、复现步骤、预期、实际和证据');
    if(action==='changed'&&!['confirmed','changed','persists'].includes(issue.state))throw Error('先复现并确认缺陷，再记录修复');
    if(item.candidate&&action!=='changed')throw Error('候选构建只能和 changed 一起记录');
    const candidate=action==='changed'?ref(item.candidate):'';
    if(candidate&&candidate===r.build)throw Error('候选构建不能与原构建相同');
    const note=redact(item.note.trim());
    issue={state:action,note,candidate,at:Date.now(),confirmation:action==='confirmed'?note:issue.confirmation};
  }else if(item.candidate)throw Error('candidate 需搭配 decision=changed');
  if(issue)c.issue=issue;else delete c.issue;
}
export function issues(r){
  const counts={},pending=[];
  for(const c of r.cases){
    const s=c.issue?.state;
    if(!s)continue;
    counts[s]=(counts[s]||0)+1;
    if(['confirmed','changed','pending','persists'].includes(s))
      pending.push({id:c.id,state:s,candidate:c.issue.candidate||undefined});
  }
  return {counts,pending};
}
