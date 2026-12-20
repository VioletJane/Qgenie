// 由 Rust 内嵌，仅读取 stdin 上的一次下载任务。独立 TLS 实现，直接连接，不接收代理凭据。
'use strict';
const fs = require('node:fs');
const { pipeline } = require('node:stream/promises');
const { Transform } = require('node:stream');
const { url, path, ua, referer, limit, redirects, timeout } = JSON.parse(fs.readFileSync(0, 'utf8'));

function fail(code) {
  throw Object.assign(new Error(), { code });
}
async function download() {
  const signal = AbortSignal.timeout(timeout * 1000);
  const headers = { 'User-Agent': ua, 'Accept-Encoding': 'identity' };
  if (referer) headers.Referer = referer;
  let target = new URL(url);
  for (let i = 0; i <= redirects; i++) {
    if (!['http:', 'https:'].includes(target.protocol) || target.username || target.password)
      fail('REDIRECT');
    const client = require(target.protocol === 'https:' ? 'node:https' : 'node:http');
    const res = await new Promise((resolve, reject) => {
      const req = client.get(target, { headers, signal, agent: false, rejectUnauthorized: true }, resolve);
      const timer = setTimeout(() => req.destroy(Object.assign(new Error(), { code: 'ETIMEDOUT' })), 10000);
      const clear = () => clearTimeout(timer);
      req.on('response', clear).on('error', err => { clear(); reject(err); });
      req.setTimeout(30000, () => req.destroy(Object.assign(new Error(), { code: 'ETIMEDOUT' })));
    });
    const status = res.statusCode;
    if ([301, 302, 303, 307, 308].includes(status) && res.headers.location) {
      res.destroy();
      const next = new URL(res.headers.location, target);
      if (target.protocol === 'https:' && next.protocol !== 'https:') fail('REDIRECT');
      target = next;
      continue;
    }
    if (status !== 200) {
      res.destroy();
      return { status };
    }
    const length = Number(res.headers['content-length']);
    if (length > limit) { res.destroy(); fail('LIMIT'); }
    let size = 0;
    const guard = new Transform({
      transform(chunk, enc, done) {
        size += chunk.length;
        if (size > limit) done(Object.assign(new Error(), { code: 'LIMIT' }));
        else done(null, chunk);
      }
    });
    // Rust 已使用 create_new 独占创建本次尝试的临时文件。
    await pipeline(res, guard, fs.createWriteStream(path), { signal });
    if (!res.complete || (Number.isFinite(length) && size !== length)) fail('INCOMPLETE');
    return { status, type: res.headers['content-type'] || '' };
  }
  fail('REDIRECT');
}
download().then(
  meta => process.stdout.write(JSON.stringify(meta)),
  err => process.stdout.write(JSON.stringify({ error: String(err.code || 'UNKNOWN').slice(0, 64) }))
);
