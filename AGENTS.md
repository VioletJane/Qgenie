# Qgenie 项目协作协议

用户直接提出优化、修复或开发需求即自动执行本协议，不重复询问分工。只要求分析、计划或只读检查时不动代码。项目已进入稳定迭代期，先保护现有主流程，只做满足验收条件的最小变更。禁止顺手重构、批量格式化、无关依赖更新及覆盖用户改动。

## 协作树

根节点 Codex 是工头兼主程，负责影响面、接口、公共热点、审查、验收和集成。下表为三个本地 Orca Antigravity（agy）工人槽位。Rust 路径相对 src-tauri/src/，其余相对仓库根。槽位是分工偏好，每次派单的文件白名单才是写权限。

| Orca 子工作区 | 可独立分派的模块 | 交界点 |
| --- | --- | --- |
| qg-core | runner/ 执行、手势与历史，llm/ 模型，host/ 文件与下载，websearch/、mcp.rs | 工具契约、传输池、权限与模型配置由根节点协调 |
| qg-device | avd/、instances.rs、scrcpy/、screen.rs、ws_stream.rs，downloads/ 组件与 Android 构建，service.rs，helper/ | 设备绑定、生命周期、WebUI RPC 与平台接口由根节点协调 |
| qg-extensions | plugins/ 下各独立插件，providers/、workshop/、plugin_agent/ 专项实现，tools/ 下独立界面回归用例 | SDK、插件权限与宿主桥接、共享页面由根节点协调 |

公共热点只由 Codex 修改。包括 AGENTS.md、src/{index.html,main.js,style.css}（桌面和 WebUI 共用）、src-tauri/{Cargo.toml,Cargo.lock,build.rs,tauri.conf.json,capabilities/}、Rust 入口 main.rs、bin/server.rs、lib.rs、bridge.rs、webui.rs，以及 runner.rs、runner/{registry,task,prompt}.rs、runner/prompts/、agent.rs、tool.rs、llm.rs、host.rs、http.rs、access.rs、store*.rs、paths.rs、platform.rs、avd.rs、downloads.rs、plugin.rs、runtime.rs、plugin_agent.rs、sdk/、公共构建脚本和跨模块类型、状态、配置。未列文件先判断所有权，跨域接口由根节点先定。不可通过拆分同一文件的不同行来并行写入。

## 每次迭代

1. Codex 先查 git status -sb、git worktree list、HEAD 和现有差异。定义用户可见结果、受影响调用链、回归风险、验收命令、公共接口及互斥文件集。热点或不可拆任务亲自做，独立任务并行派发。必要时按依赖分波，接口先行。不要为了凑并行度扩大范围。
2. 使用 Orca orchestration 技能。通过本机 worker-list 和工作区名核对归属、模型、空闲状态和分支。优先用 orchestration send --to dispatch:<最近的派单ID> 续用本会话工人。跨会话无权续用或节点已失效时，确认旧工人停工后，在对应空闲工作区重新绑定。新建使用 orchestration worker-start --environment local --worktree new-child --name <槽位> --base-branch main --agent antigravity --model gemini-4-carbon --effort high --keep-open；已有工作区改用 --worktree <精确选择器> 并省略创建参数。附带自包含的 --spec-file。禁止静默换模型或用普通子代理替代。动态 ID、密钥和本机路径不入库。
3. 一工人一个独立 Git worktree 和分支。派单前确认无旧差异、无未集成提交，干净分支用 git merge --ff-only <本批基线> 对齐。分叉或占用时保留旧现场，另开带批次后缀的隔离区。禁止强制重置、清空、覆盖或共享可写 target、测试数据和端口。不能建树时只允许明确互斥的文件白名单，无法隔离则串行。
4. 工人只执行派单中明确的目标、允许文件、禁区、接口约定和自检。不得再派单、越界编辑、提交、合并、发布、安装环境或修改真实配置。需要越界先向根节点说明。交回未提交 diff、新文件清单、自检命令、结果和未验证风险，完成后待命。工人收到派单只执行本条及相关约束，不再触发根节点调度。
5. Codex 比对基线、git status --short、git diff、暂存及未跟踪文件，检查边界、正确性、错误和取消路径、权限、兼容性及测试证据。不合格给原工人具体复现与通过条件。首次交付后同一子任务最多返工两次，仍不合格由 Codex 确认停工后亲自兜底。禁止未经审查直接合并。
6. Codex 仅暂存核准文件，在子分支检查并提交，回主分支逐项合并，亲自处理冲突，集成后复测主流程。不得把用户未提交改动混入提交。每批本地 Git 存档，正式里程碑按 snapshot-NNN 递增打标签，不自动推送。简报变更、验证证据、未验证项及交付范围，区分源码、程序和部署。

## 工人进度巡检、防绕路与超时催工

每次派单、续派和返工默认执行。下列子命令均通过本次会话的 Orca CLI 执行，动态派单记录只留在会话或仓库外。

1. **随单硬约束。** 每单列明可写文件白名单（含允许新建的文件）、核心验收标准和自检命令，原样附上以下指令。工人收到后必须执行。

   > 若修改前发现方案与预期不符，或同一报错尝试 2 次未解决，必须立刻停手汇报卡点，严禁自己扩大搜索/修改范围或反复盲试。

   汇报时给出报错、已尝试方案及需要工头决定的事项。两次尝试的上限与交付后最多两次返工分别计算。

2. **异步巡检。** Codex 记录每单起始时间、最新 dispatch、工作树、基线、白名单和预期耗时。异步派发，优先处理其他独立工作。默认每 3 分钟复核进展，最迟 5 分钟查现场，异常或用户查岗立即查。等待使用有限超时；若 Orca 要求结束回合等唤醒，恢复后先补查到期工单。不得用循环消费收件箱或无限阻塞。长编译、测试以日志里程碑判断进展。

3. **两路查现场。** 用 `orchestration worker-list --environment local --json` 对照本轮工单，按最新派单执行 `orchestration worker-show --dispatch <id> --json` 和 `orchestration worker-read --dispatch <id> --source auto --limit 40 --json`，查看最新会话、可见工具调用和报错，必要时用游标或终端输出补查。同时在该工作树执行 `git status --short -uall`、`git diff --stat`、`git diff --cached --stat`，对照基线查新增文件、提交和实际差异。轨迹不可见时标明缺失，不凭静默推断已退出。

4. **分级处理。** 连续改白名单外文件、重复同一错误、编码任务长时间只读且无有效差异或其他进展、尝试无关重构，任一即判为绕路或卡住。纯只读任务按约定成果判断。
   - 轻度偏离时用 `orchestration send --to dispatch:<id> --subject '收敛范围' --body '只改指定文件，按最小路径实现，立即自检并交回未提交 diff'`，把示例替换为具体文件和路径。只催一次，核实回执；仅排队不算已纠偏。`--interrupt` 用于明确需要中断当前回合并递交新指令的情况，不能代替停工确认。
   - 重度循环、实际越界写入、催后仍无进展或无法中途纠偏时，核准归属后立即对该单执行 `orchestration worker-stop --dispatch <id> --json`。若返回 `stop_unknown` 或仅隔离派单，用 `worker-show` 复核并报告未决状态，禁止盲目重试或并发接管同一现场。
   - 确认停工后保存半成品和新增文件，按基线逐块审查。保留可用改动，只撤销确认属于该工人的污染，不覆盖用户或其他工人的修改。收窄白名单重派或由 Codex 接管，沿用原返工计数，达到上限由 Codex 兜底。

5. **手动查岗。** 收到“查岗”“看看谁卡住了”或“催一下”立即执行上述检查，按槽位简报所有 agy 的任务、耗时、已改文件、是否疑似绕路及依据、已采取的动作与回执。空闲或已完成的标明状态，不唤醒已结束工人。报告后继续原任务，除非用户要求停止。

## 验收命令

从仓库根目录运行 PowerShell。按影响面选用，先定向再集成。Windows 长任务用隐藏窗口并检查子进程退出码。相同 target 的 Cargo 任务串行。

- 差异与静态检查：git diff --check、git diff --cached --check、node --check src/main.js，变更的 JS/CJS/MJS 逐文件 node --check。仓库没有统一 npm lint。安装 Clippy 后可追加 cargo clippy --offline --locked --manifest-path src-tauri/Cargo.toml --all-targets，区分已有告警和新增告警。
- 桌面 Rust：cargo test --offline --locked --manifest-path src-tauri/Cargo.toml
- 服务 Rust：cargo test --offline --locked --manifest-path src-tauri/Cargo.toml --no-default-features --features server --lib
- 服务构建：cargo build --offline --locked --manifest-path src-tauri/Cargo.toml --no-default-features --features server --bin qgenie-server
- 服务冒烟：node tools/server-smoke.mjs src-tauri/target/debug/qgenie-server.exe（Linux 去掉 .exe，使用本机对应产物）。
- 前端回归需 Chrome 和可解析的 playwright-core。先跑受影响脚本，共享入口或集成时跑全套：

```powershell
Get-ChildItem tools/*-test.* -File | ForEach-Object {
  node $_.FullName
  if ($LASTEXITCODE) { throw $_.Name }
}
```

- 桌面仅编译：cargo build --offline --locked --manifest-path src-tauri/Cargo.toml --bin qgenie。实际交付时由 Codex 核对进程与备份后运行 .\tools\build-debug.ps1 -Offline（会同步根 EXE/PDB），再运行 node tools/plugin-e2e.mjs --runs 2。Helper 变更按 docs/开发.md 使用 -Helper，保留原签名。
- 覆盖所涉主流程，如启动、实例隔离与投屏、Agent 会话和取消、插件启停、WebUI 认证与重连。用独立 QGENIE_HOME 和模拟数据。缺少依赖、跳过或未实测必须明说，不把 Windows 服务测试算作 Linux 实机验证。

## 项目底线

日常插件改动限 plugins/<插件ID>/，正式发布再同步 src-tauri/templates/。不把业务塞入主 Agent 系统提示词。保留用户数据、工程、SDK、实例与签名材料，不停止模拟器或 QEMU。禁止把凭据、私钥、会话、虚拟磁盘或用户配置交给工人或提交。默认不跑 ignored、付费或真实设备测试。部署、公共入口和发布按用户明确范围执行。
