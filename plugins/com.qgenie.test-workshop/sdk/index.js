/**
 * Qgenie 插件 SDK —— 运行时侧。
 *
 * 协议是「一行一个 JSON」的 stdio 通道：stdin 收宿主发来的帧，stdout 回帧。
 * 这里把那些细节包起来，作者只需要写一个 setup 函数。
 *
 * 三条纪律（写在这里，是因为写错的表现很难查）：
 *   1. stdout 只能出协议帧。要打日志用 ctx.log / console.error（走 stderr）。
 *      不小心 console.log 一次，宿主那边会当成畸形帧丢掉，表现得像"插件没反应"。
 *   2. 所有宿主调用都是 Promise。跨进程没有同步这回事，别指望返回值当场就有。
 *   3. 能力没声明，调用会被宿主拒绝。拒绝是运行时才知道的，所以一定要 catch。
 */
import readline from 'node:readline';

/** @type {Map<number, {resolve: Function, reject: Function, timer: any}>} */
const pending = new Map();
let nextId = 1;
const tools = new Map();
const listeners = new Map();
/** 插件暴露给界面调用的方法：名字 → 函数 */
const handlers = new Map();

function send(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}

/**
 * 调一个宿主方法。宿主会按 manifest 里声明的能力判一次，没申请就 reject。
 * @param {string} method 例如 'device.tap'
 * @param {object} [params]
 * @param {number} [timeoutMs] 默认 15 秒
 */
export function call(method, params = {}, timeoutMs = 15000) {
  const id = nextId++;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(id);
      reject(Object.assign(new Error(`${method} 超时（${timeoutMs}ms）`), { code: 'timeout' }));
    }, timeoutMs);
    pending.set(id, { resolve, reject, timer });
    send({ id, method, params });
  });
}

async function runTool(frame) {
  const p = frame.params || {};
  const t = tools.get(p.name);
  if (!t) {
    send({ id: frame.id, ok: false, error: { code: 'no_such_tool', message: `没有注册工具 ${p.name}` } });
    return;
  }
  try {
    const out = await t.run(p.args || {}, { invocation: p.invocation || undefined });
    // 宿主那边工具结果是字符串：对象就序列化，别让模型看到一个 [object Object]
    send({ id: frame.id, ok: true, data: typeof out === 'string' ? out : JSON.stringify(out) });
  } catch (e) {
    send({
      id: frame.id,
      ok: false,
      error: { code: 'tool_failed', message: String((e && e.message) || e) },
    });
  }
}

function dispatch(line) {
  let f;
  try {
    f = JSON.parse(line);
  } catch {
    return; // 畸形帧：丢掉继续，别因为一行坏数据把自己弄死
  }
  if (!f || typeof f !== 'object') return;

  // 回应
  if (f.id !== undefined && f.method === undefined) {
    const p = pending.get(f.id);
    if (!p) return;
    pending.delete(f.id);
    clearTimeout(p.timer);
    if (f.ok) p.resolve(f.data);
    else {
      const err = f.error || {};
      p.reject(Object.assign(new Error(err.message || '调用失败'), { code: err.code || 'error' }));
    }
    return;
  }

  if (f.method === 'plugin.shutdown') {
    process.exit(0);
  }
  if (f.method === 'tool.run') {
    runTool(f);
    return;
  }
  if (f.id !== undefined) {
    // 界面调过来的自定义方法
    const h = handlers.get(f.method);
    if (!h) {
      send({
        id: f.id,
        ok: false,
        error: { code: 'no_such_method', message: `插件没有实现 ${f.method}` },
      });
      return;
    }
    Promise.resolve()
      .then(() => h(f.params || {}))
      .then((data) => send({ id: f.id, ok: true, data: data === undefined ? null : data }))
      .catch((e) =>
        send({
          id: f.id,
          ok: false,
          error: { code: 'handler_failed', message: String((e && e.message) || e) },
        })
      );
    return;
  }
  if (f.method === 'event.act') {
    (listeners.get('act') || []).forEach((fn) => {
      try {
        fn(f.params);
      } catch (e) {
        console.error('事件处理抛错：' + ((e && e.stack) || e));
      }
    });
    return;
  }
  if (f.method === 'event.fs') {
    (listeners.get('fs') || []).forEach((fn) => {
      try {
        fn(f.params);
      } catch (e) {
        console.error('文件监听事件抛错：' + ((e && e.stack) || e));
      }
    });
  }
}

/** 启动协议循环。definePlugin 会自动调它，手写入口的人才需要自己调。 */
export function start() {
  const rl = readline.createInterface({ input: process.stdin });
  rl.on('line', dispatch);
}

/**
 * 定义一个插件。**这是唯一的入口**。
 *
 * ```js
 * import { definePlugin } from '@qgenie/plugin-sdk'
 *
 * export default definePlugin(async (ctx) => {
 *   ctx.tools.register({ name: 'my_tool', run: async (args) => '结果' })
 *   ctx.on('act', (e) => ctx.log('它动了：' + e.kind))
 * })
 * ```
 *
 * @param {(ctx: import('./index.d.ts').Context) => void | Promise<void>} setup
 */
export function definePlugin(setup) {
  start();
  // 等当前模块求值完再启动：作者可能在模块顶层做同步初始化
  queueMicrotask(async () => {
    let config = {};
    try {
      config = await call('host.config');
    } catch (e) {
      // 拿不到配置不该让插件起不来：清单里没声明配置时宿主也可能直接给空
      console.error('拿配置失败，按空配置继续：' + ((e && e.message) || e));
    }
    const ctx = buildContext(config);
    try {
      await setup(ctx);
      /* setup 完成后再握手。宿主据此知道"handler 都注册好了"，
         否则启用后立刻点界面会撞上 no_such_method——不是插件写错了，
         只是它还在异步 setup 里。 */
      try { await call('host.hello'); } catch (e) { console.error('就绪握手失败：' + ((e && e.message) || e)); }
    } catch (e) {
      // 启动就抛错要响亮：宿主会看到非零退出并记下来
      console.error('setup 失败：' + ((e && e.stack) || e));
      process.exit(1);
    }
  });
  return { name: process.env.QGENIE_PLUGIN_ID || 'plugin' };
}

function buildContext(config) {
  return {
    id: process.env.QGENIE_PLUGIN_ID || '',
    dir: process.env.QGENIE_PLUGIN_DIR || process.cwd(),
    config,

    /** 打日志。走 stderr，宿主会收进这个插件的 log.txt。**别用 console.log**。 */
    log: (...args) => console.error(...args),

    call,

    tools: {
      /**
       * 注册一个工具的实现。工具的名字/描述/参数仍然写在 manifest.json 里——
       * 这里只负责"被调用时干什么"，不重复声明形状（两份描述一定会不一致）。
       */
      register: (t) => {
        if (!t || !t.name || typeof t.run !== 'function') {
          throw new Error('register 需要 { name, run }');
        }
        tools.set(t.name, t);
      },
    },

    /**
     * 订阅事件。目前只有 'act'（agent 对设备做了什么）。
     * 需要 manifest 里声明 device.read。
     */
    on: (topic, fn) => {
      if (!listeners.has(topic)) listeners.set(topic, []);
      listeners.get(topic).push(fn);
      if (topic === 'act') {
        // 重复订阅是幂等的，宿主那边按主题记
        call('agent.on', {}).catch((e) => console.error('订阅失败：' + e.message));
      }
      return () => {
        const arr = listeners.get(topic) || [];
        const i = arr.indexOf(fn);
        if (i >= 0) arr.splice(i, 1);
        if (topic === 'act' && arr.length === 0) {
          call('agent.off', {}).catch(() => {});
        }
      };
    },

    /**
     * 暴露一个方法给**自己的界面**调用（界面上 qgenie.call('名字', 参数)）。
     * 只对当前插件自己的界面有效——宿主按 iframe 归属绑身份，别的插件调不到。
     */
    handle: (name, fn) => {
      if (typeof fn !== 'function') throw new Error('handle 需要 (名字, 函数)');
      handlers.set(name, fn);
    },

    /** 设备。每个方法都要对应的能力，没声明会被宿主拒。 */
    device: {      /** 列出正在运行的实例。需要 device.read */
      list: () => call('device.list'),
      /** 当前前台应用与页面。需要 device.read */
      installedBuild: (serial,pkg) => call('device.installedBuild',{serial,package:pkg},30000),
      foreground: (serial) => call('device.foreground', { serial }),
      /** 当前屏幕的控件表。需要 device.read */
      elements: (serial) => call('device.elements', { serial }),
      /** 设备实时性能指标（FPS / CPU / 内存 / 电量温度）。需要 device.read */
      metrics: (serial) => call('device.metrics', { serial }),
      /** 查询设备人类闲置时长与当前占用者（user / main_agent / plugin / idle）。需要 device.read */
      idle: (serial = '') => call('device.idle', serial ? { serial } : {}),
      /** 截图，返回 { w, h, png: base64 }。需要 device.read */
      screenshot: (serial) => call('device.screenshot', { serial }, 30000),
      /** 按设备像素点一下。需要 device.input */
      tap: (serial, x, y) => call('device.tap', { serial, x, y }),
      /** 按系统按键，例如 KEYCODE_BACK。需要 device.input */
      key: (serial, key) => call('device.key', { serial, key }),
      /** 上下滑。需要 device.input */
      swipe: (serial, dir) => call('device.swipe', { serial, dir }),
      /** 应用管理：列表 / 装包 / 启动与 DeepLink / 强杀 / 清数据 / 重启 */
      app: {
        /** 需要 device.read */
        list: (serial, thirdParty = false) =>
          call('device.app.list', { serial, third_party: !!thirdParty }),
        /** 需要 device.app */
        install: (serial, path, development = false) => call('device.app.install', { serial, path, development }, 90000),
        /** 需要 device.app（支持包名或 scheme:// DeepLink） */
        launch: (serial, target) => call('device.app.launch', { serial, target }),
        /** 需要 device.app */
        stop: (serial, pkg) => call('device.app.stop', { serial, pkg }),
        /** 需要 device.app */
        clear: (serial, pkg) => call('device.app.clear', { serial, pkg }),
        /** 需要 device.app */
        restart: (serial, pkg) => call('device.app.restart', { serial, pkg }),
      },
      /** 在设备上执行 shell 命令。需要 device.shell */
      shell: (serial, cmd, asRoot = false) =>
        call('device.shell', { serial, cmd, as_root: !!asRoot }, 35000),
      /** 读写 Android 系统设置（system / secure / global）。需要 device.settings */
      settings: {
        get: (serial, namespace, key) => call('device.settings.get', { serial, namespace, key }),
        put: (serial, namespace, key, value) =>
          call('device.settings.put', { serial, namespace, key, value: String(value) }),
        delete: (serial, namespace, key) =>
          call('device.settings.delete', { serial, namespace, key }),
      },
    },

    /** 授权目录内的文件系统读写与变动监听（默认限于工作区，可在授权页追加工程目录）。 */
    fs: {
      /** 需要 fs.read */
      stat: (path) => call('fs.stat', { path }),
      /** 需要 fs.read */
      list: (path = '.') => call('fs.list', { path }),
      /** 需要 fs.read */
      read: (path, maxBytes) =>
        call('fs.read', maxBytes ? { path, max_bytes: maxBytes } : { path }),
      /** 需要 fs.write */
      write: (path, content) => call('fs.write', { path, content: String(content) }),
      /** 监听文件/目录变化，配合 ctx.on('fs', fn) 接收事件。需要 fs.read */
      watch: (path, intervalMs = 1200) => call('fs.watch', { path, interval_ms: intervalMs }),
      /** 取消监听。需要 fs.read */
      unwatch: (path) => call('fs.unwatch', { path }),
    },

    /** 本地模拟器实例管理。 */
    avd: {
      /** 需要 avd.read */
      list: () => call('avd.list'),
      /** 需要 avd.lifecycle */
      start: (name, cold = false) => call('avd.start', { name, cold: !!cold }, 30000),
      /** 需要 avd.lifecycle */
      stop: (name) => call('avd.stop', { name }, 30000),
    },

    /**
     * 网络。只有用户批准 net.egress 之后才能用；这是整包开关，
     * 这一版不按域名分（P5-4）。没批准时宿主返回「网络未授权」。
     */
    net: {
      /** GET 一个 http(s) 地址，返回 { status, body, bytes }。10 秒 / 256KB 上限 */
      get: (url) => call('net.fetch', { url }, 15000),
    },

    /**
     * 数据层。每个插件一份，存在自己的数据目录里，别的插件碰不到。
     *
     * 不要自己 `fs.writeFile` 一个 json：写到一半断电就得到半截文件，
     * 下次启动读不出来，用户看到的是"我的东西全没了"。这里的写是原子的。
     */
    store: {
      /** 读一个键。没存过就是 null */
      get: async (key) => (await call('store.get', { key })).value,
      /** 写一个键。单条上限 256KB，整库 2MB */
      set: (key, value) => call('store.set', { key, value }),
      /** 删一个键。返回原本是否存在 */
      del: async (key) => (await call('store.del', { key })).deleted,
      /** 按前缀列键。只给键名，不给值——"有 200 条"和"把 200 条内容全传过去"量级差很远 */
      keys: async (prefix = '') => (await call('store.keys', { prefix })).keys,
      /**
       * 一批写操作，全成功或全不写。
       * ops 形如：[['set','日记:1',{...}], ['del','草稿']]
       */
      tx: (ops) => call('store.tx', { ops }),
      /** 数据结构版本，用来做迁移 */
      version: async () => (await call('store.version')).v,
      /** 升版本。不能降——降版本是回滚，得由用户显式做 */
      setVersion: async (v) => (await call('store.set_version', { v })).v,
    },

    /** agent 相关。 */
    agent: {
      /**
       * 往 agent 下一轮的上下文里塞一句注记（不是用户说的话，会标明来源）。
       * 每个实例只留最新一条，下一次任务消费，10 分钟过期。多设备请传 serial。
       * 需要 agent.invoke。
       */
      note: (text, serial) => call('agent.note', { text, serial }),
      /**
       * 复用宿主已配置的模型做单轮轻量补全（可选 image_base64 识图 / json_mode）。
       * 不碰手机屏幕、不污染主对话；受并发与每日额度约束。需要 agent.invoke。
       */
      complete: (opts) => call('agent.complete', opts || {}, 45000),
      /**
       * 委托 Qgenie 宿主 Agent 在安全红线与设备租约仲裁下执行受限探索任务。
       * 自动遵守「人类 > 主Agent > 插件」抢占铁律；不写入用户主对话。需要 agent.invoke。
       */
      session: (enable, duration_seconds = 600) => call('agent.session', {enable,duration_seconds}),
      run: (opts) => call('agent.run', opts || {}, opts?.session_id ? 220000 : 90000),
    },

    /** 宿主界面插槽控制：只可更新自己 manifest.contributes.buttons 声明过的按钮。 */
    ui: {
      setButton: (id, patch = {}) => call('ui.set_button', Object.assign({ id }, patch || {})),
    },
  };
}
