// Keep ordinary generator scripts offline even on Node versions without a network permission.
'use strict';
const {registerHooks, isBuiltin} = require('node:module');
const blocked = new Set(['net','tls','dgram','dns','dns/promises','http','https','http2','inspector','inspector/promises','cluster']);
function check(name) {
  if (typeof name === 'string' && blocked.has(name.replace(/^node:/,'')))
    throw Error('生成脚本不提供网络模块');
}
registerHooks({
  resolve(name, context, next) {
    if (isBuiltin(name)) check(name);
    return next(name, context);
  }
});
const builtin = process.getBuiltinModule;
process.getBuiltinModule = name => { check(name); return builtin(name); };
for (const key of ['fetch','WebSocket','EventSource']) delete globalThis[key];
