import { definePlugin } from './sdk/index.js';

export default definePlugin(async ctx => {
  let prefs = await ctx.store.get('prefs') || {};
  let current = null, changing = false, installing = false;
  const events = [];
  function note(text, badge = '') {
    events.unshift({ at:Date.now(), text, badge });
    events.length = Math.min(12, events.length);
    ctx.ui.setButton('watch', { active:!!current, badge, title:'APK 热装监听 · ' + text }).catch(()=>{});
  }
  const state = () => ({ prefs, active:!!current, installing, events });
  const sig = f => f.size + ':' + f.mtime_ms;
  async function online(s) {
    const devices = await ctx.device.list();
    if (!devices.some(d=>d.serial===s.serial && d.avd===s.avd && d.state==='device'))
      throw Error('目标设备离线或已变更，请重新选择设备');
  }
  async function snapshot(s) {
    const { entries } = await ctx.fs.list(s.dir);
    if (entries.length >= 500) throw Error('目录过大，请选择少于 500 项的构建目录');
    return new Map(entries.filter(f=>!f.is_dir && /\.apk$/i.test(f.name) &&
      (!s.file || f.name===s.file)).map(f=>[f.path,f]));
  }
  function schedule(s) {
    if (s!==current) return;
    clearTimeout(s.timer);
    s.timer=setTimeout(()=>scan(s), 1200);
  }
  async function scan(s) {
    if (s!==current) return;
    if (s.busy) { s.again=true; return; }
    s.busy=true;
    try {
      const next=await snapshot(s);
      if (s!==current) return;
      const changes=[...next.values()].filter(f=>!s.files.has(f.path) || sig(s.files.get(f.path))!==sig(f));
      s.files=next;
      if (changes.length>1 && !s.file) {
        note('同时更新了多个 APK，已跳过。请指定完整文件名。','!');
        return;
      }
      const f=changes[0];
      if (!f || !f.size) return;
      // 两次采样前后大小、时间和实际路径均须一致，写入过程中的版本不入队。
      await new Promise(resolve=>setTimeout(resolve,1000));
      if (s!==current) return;
      const check=await ctx.fs.stat(f.path);
      if (!check.is_file || sig(check)!==sig(f)) { s.again=true; return; }
      if (check.path!==f.path) throw Error('已跳过链接文件，请使用构建目录中的原始 APK');
      await online(s);
      if (s!==current) return;
      s.installing=installing=true;
      note('正在安装 '+f.name+' → '+s.avd,'…');
      const result=await ctx.device.app.install(s.serial,f.path,true);
      if (!result.ok) throw Error(result.message || '安装失败');
      const done=f.name+' 已安装到 '+s.avd;
      if (s!==current || !s.launch) { note(done,'✓'); return; }
      if (!result.package) { note(done+'，未识别包名，未启动。请检查 SDK Build Tools。','!'); return; }
      try {
        await online(s);
        if (s!==current) { note(done); return; }
        await ctx.device.app.launch(s.serial,result.package);
        note(done+'，已请求启动 '+result.package,'✓');
      } catch(e) { note(done+'，启动失败：'+e.message,'!'); }
    } catch(e) {
      if (s===current || s.installing) note(e.message,'!');
    } finally {
      if (s.installing) s.installing=installing=false;
      s.busy=false;
      if (s.again) { s.again=false; schedule(s); }
    }
  }
  ctx.on('fs', e=>{
    const s=current;
    if (s && e.path===s.dir) schedule(s);
  });
  ctx.handle('watch.state',state);
  ctx.handle('watch.start',async ({dir,file='',avd,serial,launch})=>{
    if (changing || current || installing) throw Error('请先停止已有监听或等待安装结束');
    if (!dir || !avd || !serial) throw Error('请先选择目录并连接目标设备');
    file=file.trim();
    if (file && !/^[^\\/:*?"<>|]+\.apk$/i.test(file)) throw Error('请填写完整 APK 文件名，如 app-debug.apk');
    changing=true;
    let watch;
    try {
      const s={dir,file,avd,serial,launch:!!launch};
      await online(s);
      const info=await ctx.fs.stat(dir);
      if (!info.is_dir) throw Error('找不到监听目录');
      s.dir=info.path;
      s.files=await snapshot(s);
      watch=await ctx.fs.watch(s.dir,800);
      const settings={dir,file,avd,serial,launch:s.launch};
      await ctx.store.set('prefs',settings);
      prefs=settings;
      current=s;
      note('开始监听 → '+avd+'，已忽略现有 '+s.files.size+' 个 APK');
      schedule(s); // 补上初次扫描至监听建立之间的变化
      return state();
    } catch(e) {
      if (watch) await ctx.fs.unwatch(watch.watching).catch(()=>{});
      throw e;
    } finally { changing=false; }
  });
  ctx.handle('watch.stop',async ()=>{
    if (changing) throw Error('正在切换监听状态');
    const s=current;
    if (!s) return state();
    changing=true;
    current=null;
    clearTimeout(s.timer);
    note(installing?'已停止监听，正在进行的安装将继续，取消后续启动':'已停止监听');
    try { await ctx.fs.unwatch(s.dir); return state(); }
    finally { changing=false; }
  });
});
