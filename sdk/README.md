# @qgenie/plugin-sdk

Qgenie 插件的运行时 SDK。把你的插件挂到宿主的上下文上，协议细节全包在里面。

```js
import { definePlugin } from './sdk/index.js';

export default definePlugin(async (ctx) => {
  ctx.tools.register({ name: 'demo_report', run: async () => '结果' }); // 形状写在 manifest.json
  ctx.handle('ui.list', () => ctx.store.keys('task:'));                 // 给自己的界面调
  ctx.on('act', (e) => ctx.log('它动了：' + e.kind));                   // agent 动了设备
});
```

- 安装：不用 npm。在 Qgenie 设置页「新建…」生成的插件目录里已经带了 `sdk/`。
- 类型：`index.d.ts`，每个方法标了需要哪条能力。
- [插件作者指南](../docs/插件作者指南.md)涵盖清单、权限、运行时 API 和页面交互。

三条纪律：

1. **stdout 只出协议帧。** 日志用 `ctx.log` 或 `console.error`（走 stderr）。`console.log` 一次，宿主那边会丢帧。
2. **所有宿主调用都是 Promise。** 跨进程没有同步这回事。
3. **没申请的能力会被拒。** 拒绝是运行时才知道的，一定要 `catch`。
