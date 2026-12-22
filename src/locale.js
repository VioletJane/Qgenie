// Local UI strings only. Never enter plugin frames or translate model/user content.
(() => {
  const picker = document.getElementById('uiLanguage');
  const key = 'qgenie.language', root = document.documentElement;
  const attrs = ['title','placeholder','aria-label','alt'];
  const ignore = 'script,style,code:not(.ui-example),pre,[translate=no],[contenteditable],.bubble,.task-plan li span,.task-plan footer,.agent-chip,.attach-name,.inst-name-t,.inst-opt,.log-row,.appr-chip,.cp-cat-chip,.plug-raw,.plug-slot-btn,.archive-title,.plug-id,.plug-name:not(#apprTitle,#replayTitle,#detTitle,#plugTitle),.model-item .nm,#dbgLogList,#tbInst,#popModel .pop-item:not([data-m=settings]) .body .t,#rdTitle,#apDetail,#avdShotsDevice,#monSub,#cfgSub';
  const originals = new WeakMap();
  let english = false, loading, words;
  function preference() {
    try { return localStorage.getItem(key) === 'en' ? 'en' : localStorage.getItem(key) === 'zh' ? 'zh' : 'auto'; }
    catch { return 'auto'; }
  }
  function translate(value) {
    if (!english || typeof value !== 'string') return value;
    const s = value.trim();
    if (!/[\u3400-\u9fff]/.test(s)) return value;
    let result=words.get(s);
    if (!result) {
      // Match complete host formats, preserving numbers, identifiers and error details.
      const count=s.match(/^(.+?) · 共 (\d+) 步$/);
      const since=s.match(/^(\d+) (秒|分钟|小时)前$/);
      const running=s.match(/^已思考 (?:(\d+) 分 )?(\d+) 秒$/);
      if (count) result=(words.get(count[1])||count[1])+' · '+count[2]+(count[2]==='1'?' step':' steps');
      else if (since) result=since[1]+({秒:'s',分钟:'m',小时:'h'})[since[2]]+' ago';
      else if (running) result='Thought for '+(running[1]?running[1]+'m ':'')+running[2]+'s';
      else result=s.replace(/^版本 (?=\d)/,'Version ')
        .replace(/^(\d+\/\d+) 已启用$/,'$1 enabled')
        .replace(/^第 (\d+) 轮/,'Round $1')
        .replace(/^(\d+) 个实例/,(_,n)=>n+(n==='1'?' instance':' instances'))
        .replace(/^(\d+) 步$/,'$1 steps')
        .replace(/^· 共 (\d+) 个$/,'· $1 total')
        .replace(/^连接中断 · (\d+) 秒后重试　立即连接$/,'Disconnected · Retry in $1s · Connect now')
        .replace(/^(.{2,32}：)(.+)$/u,(m,p,detail)=>words.has(p)?words.get(p)+' '+detail:m)
        .split(' · ').map(part=>words.get(part)||part.replace(/^第 (\d+) 轮$/,'Round $1')).join(' · ');
    }
    return value.replace(s,()=>result);
  }
  function paint(el, field) {
    const text = field === 'text';
    const value = text ? el.data : el.getAttribute(field);
    const saved = originals.get(el);
    const before = saved?.[field];
    if (before && value === before.output && english) return;
    const source = before && value === before.output ? before.source : value;
    if (before) delete saved[field];
    if (!source || !/[\u3400-\u9fff]/.test(source)) return;
    const output = translate(source);
    if (output === value) return;
    if (english) {
      const record=saved||{};
      record[field]={source,output};
      originals.set(el,record);
    }
    if (text) el.data=output;
    else el.setAttribute(field,output);
  }
  function visit(node) {
    if (node.nodeType===3) { paint(node,'text'); return; }
    if (node.nodeType!==1 || node.matches(ignore) || node instanceof SVGElement) return;
    for (const attr of attrs) if (node.hasAttribute(attr)) paint(node,attr);
    if (node.tagName==='OPTION' && !node.hasAttribute('value') && translate(node.textContent)!==node.textContent) node.setAttribute("value",node.value);
    if (node.tagName!=='TEXTAREA') for (const child of node.childNodes) visit(child);
  }
  const observer=new MutationObserver(records=>{
    for (const m of records) {
      const parent=m.target.nodeType===3?m.target.parentElement:m.target;
      if (!parent?.isConnected || parent.closest(ignore)) continue;
      if (m.type==='attributes') paint(m.target,m.attributeName);
      else if (m.type==='characterData') paint(m.target,'text');
      else for (const n of m.addedNodes) if (n.parentNode===parent) visit(n);
    }
  });
  function dictionary() {
    if (!loading) loading=new Promise((resolve,reject)=>{
      const script=document.createElement('script');
      script.src='en.js';
      script.onload=()=>resolve(new Map(Object.entries(window.QGENIE_EN)));
      script.onerror=reject;
      document.head.append(script);
    });
    return loading;
  }
  let generation=0;
  async function sync() {
    const seq=++generation;
    picker.value=preference();
    const en=picker.value==='auto' ? !/^zh\b/i.test(navigator.language) : picker.value==='en';
    if (en && !words) {
      try { words=await dictionary(); }
      catch { loading=null; picker.value='zh'; picker.title='English could not be loaded. Please retry.'; return; }
      picker.removeAttribute('title');
    }
    if (seq!==generation || english===en) return;
    observer.disconnect();
    english=en;
    root.lang=en?'en':'zh-CN';
    visit(document.body);
    if (en) observer.observe(document.body,{childList:true,subtree:true,characterData:true,attributes:true,attributeFilter:attrs});
    window.dispatchEvent(new Event('qgenie-language'));
  }
  picker.onchange=()=>{
    try { localStorage.setItem(key,picker.value); } catch {}
    sync();
  };
  window.addEventListener('languagechange',sync);
  window.addEventListener('storage',e=>{ if (e.key===key) sync(); });
  window.qgText=translate;
  sync();
})();
