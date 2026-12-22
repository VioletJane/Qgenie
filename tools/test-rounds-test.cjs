// Exercise the real plugin SDK against an isolated, in-memory host.
const assert = require('node:assert/strict');
const {spawn} = require('node:child_process');
const child = spawn(process.execPath,['plugins/com.qgenie.test-workshop/index.mjs'],
  {windowsHide:true,stdio:['pipe','pipe','inherit']});
const output = require('node:readline').createInterface({input:child.stdout})[Symbol.asyncIterator]();
const db = new Map();
const send = frame => child.stdin.write(JSON.stringify(frame)+'\n');
async function rpc(method,params) {
  if(method)send({id:'test',method,params});
  for(;;){
    const line=await output.next();
    if(line.done)throw Error('Plugin stopped');
    const {id,method:m,params:p,data,ok,error}=JSON.parse(line.value);
    if(!m){
      assert.equal(id,'test');
      if(!ok)throw Error(error.message);
      return method==='tool.run'?JSON.parse(data):data;
    }
    let result={};
    if(m==='store.get')result.value=db.get(p.key);
    else if(m==='store.tx')for(const [op,k,v] of p.ops)op==='del'?db.delete(k):db.set(k,v);
    else if(m==='device.list')result=['A','B'].map(serial=>({serial,state:'device'}));
    else assert(['host.config','host.hello'].includes(m),m);
    send({id,ok:true,data:result});
    if(m==='host.hello')return;
  }
}
async function test(){
  await rpc();
  const open=(args,invocation='one')=>rpc('tool.run',{name:'test_open',invocation,
    args:{action:'create',device:'A',package:'org.demo.app',project:'demo',scope:'首页',...args}});
  const record=(run,item)=>rpc('tool.run',{name:'test_record',args:{device:'A',run,cases:[item]}});
  const old=await open({build:'v1'});
  await record(old.run,{title:'按钮',status:'untested'});
  const hint=await open({action:'list',build:'v2'});
  assert.equal(hint.reuse.run,old.run);
  const current=await open({build:'v2'});
  assert.equal(current.counts.total,0);
  const detail=await rpc('qa.detail',{id:old.run});
  assert.equal(detail.replacement,current.run);
  const mark={id:old.run,by:current.run,at:detail.at};
  await assert.rejects(rpc('qa.supersede',{...mark,by:'invalid'}));
  await rpc('qa.supersede',mark);
  await assert.rejects(record(old.run,{title:'按钮'}),/已替代/);
  let rows=await rpc('qa.list');
  assert.equal(rows.length,1);
  assert.equal(rows[0].history[0].supersededBy,current.run);
  await rpc('qa.supersede',{...mark,undo:true,at:rows[0].history[0].at});
  await record(old.run,{title:'按钮',status:'passed',expected:'1',actual:'1',evidence:'读屏为1'});
  const saved=await rpc('qa.detail',{id:old.run});
  assert(!saved.replacement);
  await assert.rejects(rpc('qa.supersede',{...mark,at:saved.at}));
  await open({build:'v3'},'other');
  await open({build:'v3',device:'B'});
  await open({build:'v3',project:'different'});
  rows=await rpc('qa.list');
  assert.equal(rows.length,4);
  assert.equal(saved.cases[0].evidence,'读屏为1');
  console.log('测试轮次归组、范围提示、隔离、替代与证据保护通过');
}
const timer=setTimeout(()=>child.kill(),15000);
test().catch(e=>{console.error(e);process.exitCode=1}).finally(()=>{clearTimeout(timer);child.kill()});
