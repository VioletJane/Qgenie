// 通过 CDP 在运行中的 WebView2 里执行一段 JS。
// 用法: node cdp.mjs <expr-file>   或   node cdp.mjs -e "<expr>"
//      加 -t <url片段> 可以连到 iframe（插件沙箱是个独立 target，正好用来验证隔离）
// Node 22 自带全局 WebSocket，不用装依赖。
import fs from 'node:fs';

const argv = process.argv.slice(2);
let target = null;
const rest = [];
for (let i = 0; i < argv.length; i++) {
  if (argv[i] === '-t') { target = argv[++i]; }
  else rest.push(argv[i]);
}
let expr;
if (rest[0] === '-e') expr = rest[1];
else expr = fs.readFileSync(rest[0], 'utf8');

const list = await (await fetch('http://127.0.0.1:9222/json/list')).json();
const page = target
  ? list.find((t) => (t.url || '').includes(target) && t.webSocketDebuggerUrl)
  : list.find((t) => t.type === 'page');
if (!page) { console.error('no target, available: ' + list.map((t) => t.url).join(' | ')); process.exit(1); }

const ws = new WebSocket(page.webSocketDebuggerUrl);
let id = 0;
const pending = new Map();
function send(method, params) {
  const mid = ++id;
  ws.send(JSON.stringify({ id: mid, method, params: params || {} }));
  return new Promise((res) => pending.set(mid, res));
}
ws.addEventListener('message', (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg); pending.delete(msg.id); }
});

await new Promise((r) => ws.addEventListener('open', r));
const r = await send('Runtime.evaluate', {
  expression: expr,
  returnByValue: true,
  awaitPromise: true,
  userGesture: true,
});
if (r.result && r.result.exceptionDetails) {
  console.error('EXCEPTION:', JSON.stringify(r.result.exceptionDetails.exception, null, 1));
} else if (r.result && r.result.result) {
  const v = r.result.result.value;
  console.log(typeof v === 'string' ? v : JSON.stringify(v, null, 1));
} else {
  console.log(JSON.stringify(r, null, 1));
}
ws.close();
process.exit(0);
