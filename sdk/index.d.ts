/**
 * Qgenie 插件 SDK 的类型声明。
 *
 * 写插件时把这些类型带上，编辑器就能告诉你「这个方法需要什么参数、
 * 要申请哪条能力」——不用一边翻文档一边试。
 */

/** 能力 id。写进 manifest.json 的 capabilities[].id */
export type CapId =
  | 'device.read'
  | 'device.input'
  | 'device.app'
  | 'device.shell'
  | 'device.settings'
  | 'avd.read'
  | 'avd.lifecycle'
  | 'avd.destroy'
  | 'fs.read'
  | 'fs.write'
  | 'fs.execute'
  | 'net.egress'
  | 'agent.invoke'
  | 'host.theme';

/** 宿主拒绝时的错误。code 用来区分「没申请能力」和「插件自己写错了」 */
export interface RpcError extends Error {
  /** 'forbidden' = 没申请能力；'no_such_method' = 方法不在白名单；'timeout' = 超时 */
  code: string;
}

export interface ActEvent {
  /** 动作种类：tap / type / scroll / open / key … */
  kind: string;
  /** 形状：rect / dot / line … */
  shape?: string;
  /** 被操作控件的矩形（设备像素） */
  rect?: [number, number, number, number];
  /** 控件文字。需要 device.read */
  text?: string;
}

export interface FsEvent {
  path: string;
  kind: 'created' | 'changed' | 'removed';
  is_dir: boolean;
  size: number;
  mtime_ms: number;
}

export interface DeviceInstance {
  serial: string;
  avd: string;
  state: string;
}

export interface ToolRegistration {
  /** 必须和 manifest.json 里 tools[].name 完全一致 */
  name: string;
  /** 被 agent 调用时执行。返回字符串（或会被 JSON 序列化的对象） */
  run: (args: Record<string, unknown>, context: { invocation?: string }) => unknown | Promise<unknown>;
}

export interface Context {
  /** 插件 id，等于目录名 */
  id: string;
  /** 插件目录（绝对路径）。读自己的资源用 path.join(ctx.dir, 'assets/x.png') */
  dir: string;
  /** 用户在设置里填的配置，已经补好默认值 */
  config: Record<string, unknown>;

  /**
   * 打日志。走 stderr，会进这个插件的 log.txt。
   * **不要用 console.log**——stdout 是协议通道，多打一行会变成畸形帧。
   */
  log: (...args: unknown[]) => void;

  /** 直接调宿主方法。平时用下面的封装就够了，这里给需要新方法时留的路 */
  call: <T = unknown>(method: string, params?: object, timeoutMs?: number) => Promise<T>;

  tools: {
    /**
     * 注册工具实现。
     * 名字、描述、参数 schema 仍然写在 manifest.json 里——这里只回答「被调用时做什么」。
     */
    register: (tool: ToolRegistration) => void;
  };

  /**
   * 暴露一个方法给自己的界面调用：界面上 `qgenie.call('名字', 参数)`。
   * 别的插件调不到——宿主按 iframe 归属绑身份。
   */
  handle: <T = unknown, R = unknown>(name: string, fn: (params: T) => R | Promise<R>) => void;

  /**
   * 订阅事件。返回退订函数。
   * 'act' 需要 manifest 声明 device.read；'fs' 配合 ctx.fs.watch 使用（需要 fs.read）。
   */
  on: {
    (topic: 'act', handler: (e: ActEvent) => void): () => void;
    (topic: 'fs', handler: (e: FsEvent) => void): () => void;
  };

  device: {
    /** 需要 device.read */
    list: () => Promise<DeviceInstance[]>;
    /** 需要 device.read。`online=false` 表示这台设备现在不在线（不是"没有前台应用"） */
    installedBuild: (serial:string,pkg:string)=>Promise<{package:string;sha256:string;artifact:null|{build:string;code:number;name:string;sha256:string;permissions:string[]}}>;
    foreground: (serial: string) => Promise<{ activity: string; online: boolean }>;
    /** 需要 device.read */
    elements: (serial: string) => Promise<{ seq: number; nodes: unknown[] }>;
    /** 需要 device.read。实时采集 FPS / CPU / 内存 / 电量与温度 */
    metrics: (serial: string) => Promise<{
      ts: number;
      fps: number;
      cpu_pct: number | null;
      mem_used_mb: number;
      mem_total_mb: number;
      mem_pct: number;
      battery_pct: number | null;
      temp_c: number | null;
      charging: boolean;
    }>;
    /** 需要 device.read。查询设备人类闲置时长与当前控制权占用状态 */
    idle: (serial?: string) => Promise<{
      serial: string;
      idle_ms: number;
      user_active: boolean;
      busy: boolean;
      holder: 'idle' | 'user' | 'main_agent' | 'plugin';
      holder_plugin: string | null;
      retry_after_ms: number;
    }>;
    /** 需要 device.read */
    screenshot: (serial: string) => Promise<{ w: number; h: number; png: string }>;
    /** 需要 device.input */
    tap: (serial: string, x: number, y: number) => Promise<{ ok: true }>;
    /** 需要 device.input */
    key: (serial: string, key: string) => Promise<{ ok: true }>;
    /** 需要 device.input */
    swipe: (serial: string, dir: 'up' | 'down') => Promise<{ ok: true }>;
    /** 应用管理 */
    app: {
      /** 需要 device.read */
      list: (serial: string, thirdParty?: boolean) => Promise<{ packages: string[] }>;
      /** 需要 device.app */
      install: (serial: string, path: string, development?: boolean) => Promise<{ ok: true; message: string; package?: string | null }>;
      /** 需要 device.app（支持包名或 DeepLink） */
      launch: (serial: string, target: string) => Promise<{ ok: true }>;
      /** 需要 device.app */
      stop: (serial: string, pkg: string) => Promise<{ ok: true; message: string }>;
      /** 需要 device.app */
      clear: (serial: string, pkg: string) => Promise<{ ok: true; message: string }>;
      /** 需要 device.app */
      restart: (serial: string, pkg: string) => Promise<{ ok: true; message: string }>;
    };
    /** 需要 device.shell */
    shell: (serial: string, cmd: string, asRoot?: boolean) => Promise<{ output: string; exit_code: number }>;
    /** 需要 device.settings */
    settings: {
      get: (serial: string, namespace: 'system' | 'secure' | 'global', key: string) => Promise<{ value: string }>;
      put: (serial: string, namespace: 'system' | 'secure' | 'global', key: string, value: string) => Promise<{ ok: true }>;
      delete: (serial: string, namespace: 'system' | 'secure' | 'global', key: string) => Promise<{ ok: true }>;
    };
  };

  /** 授权目录内的文件读写与变动监听 */
  fs: {
    stat: (path: string) => Promise<{ exists: boolean; path: string; is_file: boolean; is_dir: boolean; size: number; mtime_ms: number }>;
    list: (path?: string) => Promise<{ path: string; entries: Array<{ name: string; path: string; is_dir: boolean; size: number; mtime_ms: number }> }>;
    read: (path: string, maxBytes?: number) => Promise<{ path: string; content: string; bytes: number }>;
    write: (path: string, content: string) => Promise<{ path: string; bytes: number }>;
    watch: (path: string, intervalMs?: number) => Promise<{ watching: string; interval_ms: number }>;
    unwatch: (path: string) => Promise<{ removed: boolean }>;
  };

  /** 本地模拟器实例管理 */
  avd: {
    list: () => Promise<Array<{ name: string; api: string; tag: string; abi: string; kind: string; width: number; height: number; running: boolean; serial: string }>>;
    start: (name: string, cold?: boolean) => Promise<{ ok: true; note: string }>;
    stop: (name: string) => Promise<{ ok: true }>;
  };

  /**
   * 网络。需要 net.egress 被批准；未批准时调用会得到「网络未授权」。
   * 这一版是整包开关，不按域名分。
   */
  net: {
    /** GET 一个 http(s) 地址。10 秒超时、256KB 上限 */
    get: (url: string) => Promise<{ status: number; body: string; bytes: number }>;
  };

  /**
   * 数据层。每个插件一份，存在自己的数据目录里。
   * 写是原子的：不会出现"写了一半"的半截文件。
   */
  store: {
    /** 读一个键；没存过返回 null */
    get: <T = unknown>(key: string) => Promise<T | null>;
    /** 写一个键。单条 ≤256KB，整库 ≤2MB */
    set: (key: string, value: unknown) => Promise<{ bytes: number }>;
    /** 删一个键；返回原本是否存在 */
    del: (key: string) => Promise<boolean>;
    /** 按前缀列键（只给键名） */
    keys: (prefix?: string) => Promise<string[]>;
    /**
     * 一批写操作，全成功或全不写。
     * @example ctx.store.tx([['set','日记:1',{...}], ['del','草稿']])
     */
    tx: (ops: Array<['set', string, unknown] | ['del', string]>) => Promise<{ bytes: number }>;
    /** 数据结构版本 */
    version: () => Promise<number>;
    /** 升版本（不能降） */
    setVersion: (v: number) => Promise<number>;
  };

  agent: {
    session: (enable: boolean, duration_seconds?: number) => Promise<{id:number;remaining_ms:number}>;
    /**
     * 往 agent 下一轮的上下文里塞一句注记。
     * 指定 serial，省略时必须只有一台已授权在线设备。当前会话仅消费一次，10 分钟过期。需要 agent.invoke。
     */
    note: (text: string, serial?: string) => Promise<{ pending: number }>;
    /**
     * 复用宿主已配置模型做单轮轻量补全（可选识图 / JSON 输出）。
     * 不碰手机屏幕、不污染主聊天记录，受并发/频率/每日额度约束。需要 agent.invoke。
     */
    complete: (opts: {
      prompt: string;
      /** 可选触发来源，仅用于活动账本，不改变任务权限或调度。 */
      trigger?: 'manual' | 'idle' | 'scheduled' | 'event' | 'auto';
      system?: string;
      image_base64?: string;
      /** 初次输出上限，默认 320。 */
      max_tokens?: number;
      /** 可选扩容上限，最多 4096。不填时沿用 max_tokens。 */
      max_output_tokens?: number;
      temperature?: number;
      json_mode?: boolean;
    }) => Promise<{
      status: 'done' | 'paused' | 'budget_exceeded' | 'busy' | 'rate_limited';
      text: string;
      reasoning?: string;
      model?: string;
      tokens_in?: number;
      tokens_out?: number;
      duration_ms?: number;
      retry_after_ms?: number;
      message?: string;
    }>;
    /**
     * 委托 Qgenie 宿主 Agent 在安全红线与设备租约下执行受限探索任务。
     * 严格遵守 P0 人类 > P1 主 Agent > P2 插件抢占铁律；不写入主对话。需要 agent.invoke。
     */
    run: (opts: {
      session_id?: number;
      profile?: 'public_browse';
      /** Requests only. The host requires separate user grants for these. */
      web_search?: boolean;
      search_input?: boolean;
      candidates?: string[];
      observation?: 'adaptive'|'manual';
      first_view_review?: string;
      recent_pages?: string[];
      task: string;
      /** 可选触发来源，仅用于活动账本，不改变任务权限或调度。 */
      trigger?: 'manual' | 'idle' | 'scheduled' | 'event' | 'auto';
      serial?: string;
      activity_label?: string;
      max_steps?: number;
      timeout_ms?: number;
      read_only?: boolean;
      allowed_apps?: string[];
      policy?: 'skip_if_busy' | 'queue';
      queue_wait_ms?: number;
      capture_screenshots?: boolean;
    }) => Promise<{
      status: 'done' | 'preempted' | 'busy' | 'step_limit' | 'timeout' | 'blocked' | 'paused' | 'budget_exceeded' | 'error';
      reason?: string;
      holder?: string;
      holder_plugin?: string | null;
      retry_after_ms?: number;
      steps_done: number;
      summary: string;
      actions: string[];
      apps: string[];
      screenshots: string[];
      has_observation?: boolean;
      stop_code?: string;
      trace?: Record<string,unknown>[];
      visit?: {page:string;picture:string;topic:string;navigated:boolean};
      vision_available?: boolean | null;
      vision_status?: 'supported' | 'unsupported' | 'unknown';
      tokens_in: number;
      tokens_out: number;
      duration_ms: number;
    }>;
  };

  /** 宿主界面插槽控制：只可更新自己 manifest.contributes.buttons 声明过的按钮。 */
  ui: {
    setButton: (
      id: string,
      patch: {
        active?: boolean;
        badge?: string;
        label?: string;
        title?: string;
        hidden?: boolean;
      }
    ) => Promise<{ ok: true }>;
  };
}

/**
 * 定义一个插件。这是唯一入口。
 *
 * ```ts
 * import { definePlugin } from '@qgenie/plugin-sdk'
 * export default definePlugin(async (ctx) => {
 *   ctx.tools.register({
 *     name: 'my_report',
 *     run: async () => {
 *       const list = await ctx.device.list()
 *       return `现在有 ${list.length} 个实例`
 *     },
 *   })
 * })
 * ```
 */
export function definePlugin(
  setup: (ctx: Context) => void | Promise<void>,
): { name: string };

/** 手动启动协议循环。只有不通过 definePlugin 写入口时才需要。 */
export function start(): void;

/** 直接调宿主方法。 */
export function call<T = unknown>(
  method: string,
  params?: object,
  timeoutMs?: number,
): Promise<T>;
