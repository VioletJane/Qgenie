//! 工具与能力的**单一事实源**。
//!
//! 以前「有哪些工具」分散在三处，各写各的：
//!   1. `runner::tool_specs()` 的 JSON（发给模型）
//!   2. `runner::run()` 里那个 1500 行的 match（真正执行）
//!   3. 未知工具那句「可用的是：…」（手写字符串）
//! 第三处早就漏了一半工具——`fetch` / `run` / `install_apk` / `logs` 一个都没列。
//! 模型打错一个字，拿到的是错的可用清单，只能瞎猜。
//!
//! 这个模块只做**描述**，不做执行：执行仍然在 `runner` 的 match 里。
//! 这样做是有意的——把 25 个工具的函数体搬出来要动 1500 行热路径，
//! 而插件化真正缺的是「一个地方能查到某个工具属于哪条能力」，
//! 否则等函数体搬完，还得照着重写一遍能力归属。
//!
//! 顺序即 `tool_specs()` 的顺序，**不要随意调整**：它进的是系统提示，
//! 换个顺序等于换提示词，模型行为会飘。

/// 能力的风险层级。决定默认授权策略，也决定授权页怎么分组。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 只读，不改变任何状态
    Read,
    /// 改宿主侧文件或向外发请求
    Write,
    /// 改设备（实例、应用、设置、输入）
    Device,
    /// 改宿主系统状态或执行宿主命令
    Host,
}

impl Tier {
    pub fn id(self) -> &'static str {
        match self {
            Tier::Read => "read",
            Tier::Write => "write",
            Tier::Device => "device",
            Tier::Host => "host",
        }
    }
}

/// 授权时机。只有三档，别做成布尔值：
/// 「一次都不问」和「每次问」之间还有「这个会话里问过一次就够了」。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Never,
    Session,
    PerCall,
}

impl Approval {
    pub fn id(self) -> &'static str {
        match self {
            Approval::Never => "never",
            Approval::Session => "session",
            Approval::PerCall => "per_call",
        }
    }
}

/// 一条能力 = 「对什么对象」+「能做什么」。
/// 刻意不含作用域：作用域是**授权时**才确定的（哪个实例、哪个目录、哪些域名），
/// 写死在能力定义里会让人以为授权一次就覆盖全部对象。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cap {
    DeviceRead,
    DeviceInput,
    DeviceApp,
    DeviceShell,
    DeviceSettings,
    AvdRead,
    AvdLifecycle,
    AvdDestroy,
    FsRead,
    FsWrite,
    FsExecute,
    NetEgress,
    AgentInvoke,
    /// 改界面配色。只能改 token，不能注入 CSS——见 plugin.rs 的注释。
    Theme,
}

/// 一条能力的全部元数据。
///
/// 原来是 id / title / tier / approval 四个独立的 match，加一条能力要改五处，
/// 漏一处要么编译不过（算好）要么 id 和 title 对不上（很难发现）。
/// 现在改成一表驱动：加能力 = 枚举加一个变体 + 在 ALL 里登记 + 在这张表加一行，
/// 后两步由 `每个能力都有元数据` 那条测试钉死。
pub struct CapDef {
    pub cap: Cap,
    pub id: &'static str,
    /// 给用户看的一句话。授权页直接显示它——写 `device.shell` 这种 id，
    /// 用户根本不知道自己同意了什么，最后一律点同意，清单就白列了。
    pub title: &'static str,
    pub tier: Tier,
    pub approval: Approval,
}

pub const CAPS: &[CapDef] = &[
    CapDef { cap: Cap::DeviceRead, id: "device.read", title: "读取设备信息", tier: Tier::Read, approval: Approval::Never },
    CapDef { cap: Cap::DeviceInput, id: "device.input", title: "模拟触摸与按键", tier: Tier::Device, approval: Approval::Session },
    CapDef { cap: Cap::DeviceApp, id: "device.app", title: "启动、安装、结束应用", tier: Tier::Device, approval: Approval::PerCall },
    CapDef { cap: Cap::DeviceShell, id: "device.shell", title: "在设备里执行命令", tier: Tier::Device, approval: Approval::PerCall },
    CapDef { cap: Cap::DeviceSettings, id: "device.settings", title: "读写系统设置", tier: Tier::Device, approval: Approval::PerCall },
    CapDef { cap: Cap::AvdRead, id: "avd.read", title: "查看实例列表与状态", tier: Tier::Read, approval: Approval::Never },
    CapDef { cap: Cap::AvdLifecycle, id: "avd.lifecycle", title: "启动或停止实例", tier: Tier::Device, approval: Approval::Session },
    CapDef { cap: Cap::AvdDestroy, id: "avd.destroy", title: "创建或删除实例", tier: Tier::Device, approval: Approval::PerCall },
    CapDef { cap: Cap::FsRead, id: "fs.read", title: "读取工作区文件", tier: Tier::Read, approval: Approval::Never },
    CapDef { cap: Cap::FsWrite, id: "fs.write", title: "写入工作区文件", tier: Tier::Write, approval: Approval::Session },
    CapDef { cap: Cap::FsExecute, id: "fs.execute", title: "在电脑上执行命令", tier: Tier::Host, approval: Approval::PerCall },
    CapDef { cap: Cap::NetEgress, id: "net.egress", title: "访问网络", tier: Tier::Write, approval: Approval::PerCall },
    CapDef { cap: Cap::AgentInvoke, id: "agent.invoke", title: "调用模型", tier: Tier::Host, approval: Approval::PerCall },
    CapDef { cap: Cap::Theme, id: "host.theme", title: "改界面配色", tier: Tier::Write, approval: Approval::Never },
];

impl Cap {
    /// 能力全集。**故意手写**而不是从 CAPS 推出来：
    /// 有了这份独立清单，"表里漏了一行"才是可测的。
    pub const ALL: &'static [Cap] = &[
        Cap::DeviceRead,
        Cap::DeviceInput,
        Cap::DeviceApp,
        Cap::DeviceShell,
        Cap::DeviceSettings,
        Cap::AvdRead,
        Cap::AvdLifecycle,
        Cap::AvdDestroy,
        Cap::FsRead,
        Cap::FsWrite,
        Cap::FsExecute,
        Cap::NetEgress,
        Cap::AgentInvoke,
        Cap::Theme,
    ];

    fn def(self) -> &'static CapDef {
        CAPS.iter()
            .find(|d| d.cap == self)
            .unwrap_or_else(|| panic!("能力 {:?} 在 CAPS 里没有元数据——去 tool.rs 补一行", self))
    }

    pub fn id(self) -> &'static str {
        self.def().id
    }

    pub fn title(self) -> &'static str {
        self.def().title
    }

    pub fn tier(self) -> Tier {
        self.def().tier
    }

    pub fn approval(self) -> Approval {
        self.def().approval
    }

    /// 按 id 找。插件清单里写的就是 id，校验时用这个。
    pub fn by_id(id: &str) -> Option<Cap> {
        CAPS.iter().find(|d| d.id == id).map(|d| d.cap)
    }
}

/// 一个工具的声明。`caps` 为空表示「不碰任何资源」——比如纯等待和结束。
pub struct ToolDef {
    pub name: &'static str,
    pub caps: &'static [Cap],
    /// 为什么需要这条能力。插件将来要在授权页展示申请理由，内置工具先立好规矩。
    pub why: &'static str,
}

use Cap::*;

/// 顺序 = 工具在提示里的顺序。改动会改变模型行为，别轻易动。
pub const TOOLS: &'static [ToolDef] = &[
    ToolDef { name: "screen", caps: &[DeviceRead], why: "读取屏幕元素表，按需附图" },
    ToolDef { name: "gesture", caps: &[DeviceInput], why: "按目标执行长按、拖动、滑动、缩放或调整滑块" },
    ToolDef { name: "tap_xy", caps: &[DeviceInput], why: "按截图像素坐标点一下" },
    ToolDef { name: "tap", caps: &[DeviceInput], why: "按编号或唯一匹配的目标点击" },
    ToolDef { name: "type", caps: &[DeviceInput], why: "往输入框里打字" },
    ToolDef { name: "scroll", caps: &[DeviceInput], why: "滑动屏幕" },
    ToolDef { name: "key", caps: &[DeviceInput], why: "按系统按键（返回/主页等）" },
    ToolDef { name: "device_flow", caps: &[DeviceRead,DeviceInput], why: "逐步执行并核验短设备操作序列" },
    ToolDef { name: "wait_for", caps: &[DeviceRead], why: "等界面进入某个状态" },
    ToolDef { name: "wait", caps: &[], why: "只是等一会儿，不碰任何东西" },
    ToolDef { name: "open", caps: &[DeviceApp], why: "用包名或链接唤起应用" },
    ToolDef { name: "check", caps: &[DeviceRead], why: "查设备里装了什么、有什么" },
    ToolDef { name: "install_apk", caps: &[DeviceApp, FsRead], why: "把工作区的安装包装进设备" },
    ToolDef { name: "inspect_apk", caps: &[FsRead, DeviceRead], why: "检查工作区 APK 的包信息、签名、权限与架构兼容性" },
    ToolDef { name: "fetch", caps: &[NetEgress, FsWrite], why: "把网上的文件下到工作区" },
    ToolDef { name: "read", caps: &[FsRead], why: "读工作区里的文本文件" },
    ToolDef { name: "list_files", caps: &[FsRead], why: "列出工作区文件" },
    ToolDef { name: "search_files", caps: &[FsRead], why: "搜索工作区文本" },
    ToolDef { name: "write_file", caps: &[FsWrite], why: "新建工作区文本文件" },
    ToolDef { name: "edit_file", caps: &[FsRead, FsWrite], why: "局部替换工作区文本" },
    ToolDef { name: "unpack", caps: &[FsRead, FsWrite], why: "解开工作区里的压缩包" },
    ToolDef { name: "run", caps: &[FsExecute], why: "在电脑上跑一条白名单命令（含 Google android CLI）" },
    ToolDef { name: "app_info", caps: &[DeviceRead], why: "查应用能被怎么唤起" },
    ToolDef { name: "logs", caps: &[DeviceRead], why: "只读设备日志" },
    ToolDef { name: "crash", caps: &[DeviceRead], why: "汇总最近的 Java 崩溃、原生 Tombstone 墓碑与 ANR 堆栈" },
    ToolDef { name: "device_fs", caps: &[DeviceRead, FsRead, FsWrite], why: "管理设备文件（列目录/读写文本/建目录/重命名/删除/拉取/推送）" },
    ToolDef { name: "device_shell", caps: &[DeviceShell, DeviceSettings, DeviceApp], why: "智能分级 ADB Shell 执行器（自动区分只读/可逆改动/高危破坏，支持可选 root）" },
    ToolDef { name: "emu_ctl", caps: &[DeviceSettings], why: "本地 Android 模拟器控制台（改电量/GPS/弱网/短信/来电/传感器）" },
    ToolDef { name: "update_plan", caps: &[], why: "替换当前任务计划与进展" },
    ToolDef { name: "load_tools", caps: &[], why: "按需加载已启用的扩展工具" },
    ToolDef { name: "read_skill", caps: &[], why: "按需读取系统操控、排障或专属应用的 SKILL.md 操作手册" },
    ToolDef { name: "search", caps: &[NetEgress], why: "联网搜索" },
    ToolDef { name: "collect", caps: &[DeviceRead, DeviceInput], why: "滚动收集可见条目并报告停止原因" },
    ToolDef { name: "handoff", caps: &[], why: "把下一步交回给用户" },
    ToolDef { name: "done", caps: &[], why: "任务结束，交最终结论" },
];

/// 按名字查工具。第 1 步只有测试在用；第 4 步做权限判定时它是入口
/// （每次调用先查它拿能力，再决定放不放行）。
#[allow(dead_code)]
pub fn def(name: &str) -> Option<&'static ToolDef> {
    TOOLS.iter().find(|t| t.name == name)
}

/// 未知工具时给模型看的可用清单。以前这是手写的字符串，漏了十几个工具；
/// 现在从表里生成，加工具就自动出现，再也不会脱节。
pub fn names_inline() -> String {
    TOOLS
        .iter()
        .map(|t| t.name)
        .collect::<Vec<_>>()
        .join(" / ")
}

/// 导出给前端（授权页 / 插件清单校验）和将来的插件宿主用。
/// 注意这里**只描述**：真正的权限判定还没接，接的时候从这里读单一事实源。
pub fn capabilities_json() -> serde_json::Value {
    let caps: Vec<serde_json::Value> = Cap::ALL
        .iter()
        .map(|&c| {
            let used_by: Vec<&str> = TOOLS
                .iter()
                .filter(|t| t.caps.contains(&c))
                .map(|t| t.name)
                .collect();
            serde_json::json!({
                "id": c.id(),
                "title": c.title(),
                "tier": c.tier().id(),
                "approval": c.approval().id(),
                "tools": used_by,
            })
        })
        .collect();

    let tools: Vec<serde_json::Value> = TOOLS
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "capabilities": t.caps.iter().map(|c| c.id()).collect::<Vec<_>>(),
                "why": t.why,
            })
        })
        .collect();

    serde_json::json!({ "capabilities": caps, "tools": tools })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn 工具名不重复() {
        let mut seen = HashSet::new();
        for t in TOOLS {
            assert!(seen.insert(t.name), "工具名重复：{}", t.name);
        }
    }

    #[test]
    fn 能力id唯一且都是点分小写() {
        let mut seen = HashSet::new();
        for c in Cap::ALL {
            let id = c.id();
            assert!(seen.insert(id), "能力 id 重复：{id}");
            let (ns, verb) = id.split_once('.').unwrap_or_else(|| panic!("要写成 ns.verb：{id}"));
            assert!(!ns.is_empty() && !verb.is_empty(), "要写成 ns.verb：{id}");
            assert!(
                id.chars().all(|ch| ch.is_ascii_lowercase() || ch == '.' || ch == '_'),
                "id 只允许小写、点和下划线：{id}"
            );
        }
    }

    #[test]
    fn 每条能力都有说明和策略() {
        for c in Cap::ALL {
            assert!(!c.title().is_empty(), "{} 缺说明", c.id());
            // 三档只能落一档，这里主要是防止将来加了变体忘记补 match
            let a = c.approval();
            assert!(matches!(a, Approval::Never | Approval::Session | Approval::PerCall));
            assert!(!c.tier().id().is_empty());
        }
    }

    #[test]
    fn 每个工具都有申请理由() {
        for t in TOOLS {
            assert!(!t.why.trim().is_empty(), "{} 缺 why，授权页没法向用户解释", t.name);
        }
    }

    #[test]
    fn 会改状态的工具不能只申请只读能力() {
        /* 反过来的写法才对：只读工具确实只申请只读能力（screen / logs 就是），
           所以不能按「全部是 Read 就报错」来判。要钉死的是**已知会改状态的那些工具**
           不能把能力降级成纯只读——那等于用只读能力干了写的事，权限表就成了摆设。 */
        let mutating = [
            "tap", "tap_xy", "type", "scroll", "key",
            "open", "install_apk", "fetch",
            "unpack", "run", "collect",
            "device_fs", "device_shell", "emu_ctl",
        ];
        for name in mutating {
            let t = def(name).unwrap_or_else(|| panic!("缺工具 {name}"));
            assert!(
                t.caps.iter().any(|c| c.tier() != Tier::Read),
                "{name} 会改状态，却只申请了只读能力：{:?}",
                t.caps.iter().map(|c| c.id()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn 可用清单是从表里生成的() {
        let line = names_inline();
        for name in ["screen", "fetch", "run", "install_apk", "logs", "done"] {
            assert!(line.contains(name), "清单里漏了 {name}: {line}");
        }
        assert_eq!(line.matches(" / ").count(), TOOLS.len() - 1);
    }

    #[test]
    fn 导出的json能对上表() {
        let v = capabilities_json();
        assert_eq!(v["tools"].as_array().unwrap().len(), TOOLS.len());
        assert_eq!(v["capabilities"].as_array().unwrap().len(), Cap::ALL.len());
        let shell = v["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "device.shell")
            .expect("没有 device.shell");
        // device.shell 现已通过受控调试工具 device_shell 开放（仅调试排障模式 + 每调用人工确认）
        let shell_tools: Vec<&str> = shell["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert_eq!(shell_tools, vec!["device_shell"]);
        // 能力表仍可走在工具前面：尚未开放的能力（如 avd.destroy）tools 为空
        let destroy = v["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "avd.destroy")
            .expect("没有 avd.destroy");
        assert_eq!(destroy["tools"].as_array().unwrap().len(), 0);
        let run = v["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "run")
            .expect("没有 run");
        assert_eq!(run["capabilities"][0], "fs.execute");
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    /// 表驱动最怕的就是"加了枚举忘了加行"。这条测试是那张表的锁。
    #[test]
    fn 每个能力都有元数据() {
        for c in Cap::ALL {
            assert!(
                CAPS.iter().any(|d| d.cap == *c),
                "{c:?} 在 CAPS 里没有元数据——补一行，否则它一被用到就 panic"
            );
        }
    }

    #[test]
    fn 能力表没有多余行也不重复() {
        for d in CAPS {
            assert!(Cap::ALL.contains(&d.cap), "CAPS 里有 {:?} 但 ALL 里没有", d.cap);
        }
        assert_eq!(CAPS.len(), Cap::ALL.len(), "CAPS 与 ALL 条数不一致");
        let mut ids = std::collections::HashSet::new();
        for d in CAPS {
            assert!(ids.insert(d.id), "能力 id 重复：{}", d.id);
        }
    }

    #[test]
    fn id反查能拿到能力() {
        assert_eq!(Cap::by_id("device.read"), Some(Cap::DeviceRead));
        assert_eq!(Cap::by_id("host.theme"), Some(Cap::Theme));
        assert_eq!(Cap::by_id("device.teleport"), None);
    }

    /// 工具声明的能力必须都在表里。这条防的是"工具写了个不存在的能力"——
    /// 那种错误不会崩，只会让闸门永远拒掉那个工具。
    #[test]
    fn 内置工具声明的能力都存在() {
        for t in TOOLS {
            for c in t.caps {
                assert!(Cap::ALL.contains(c), "工具 {} 声明了不存在的 {:?}", t.name, c);
            }
        }
    }
}

/// 作者指南里的能力表由 CAPS 生成。
///
/// 手写第二份的结局是可预期的：代码加了一条能力，文档还停在旧表，
/// 作者照着文档写，授权页永远少一项——而且没人会发现，因为两边都不报错。
#[cfg(test)]
mod doc_tests {
    use super::*;

    fn tier_cn(t: Tier) -> &'static str {
        match t {
            Tier::Read => "读取",
            Tier::Write => "写入",
            Tier::Device => "设备",
            Tier::Host => "宿主",
        }
    }

    fn approval_cn(a: Approval) -> &'static str {
        match a {
            Approval::Never => "不需要",
            Approval::Session => "按会话",
            Approval::PerCall => "每次询问",
        }
    }

    fn caps_table() -> String {
        let mut s = String::from("| id | 用户看到的 | 等级 | agent 工具审批 |\n|---|---|---|---|\n");
        for d in CAPS {
            s.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                d.id,
                d.title,
                tier_cn(d.tier),
                approval_cn(d.approval)
            ));
        }
        s
    }

    fn between(text: &str, start: &str, end: &str) -> String {
        let a = text.find(start).expect("文档里缺少起始标记") + start.len();
        let b = a + text[a..].find(end).expect("文档里缺少结束标记");
        text[a..b].to_string()
    }

    #[test]
    fn 作者指南的能力表和_CAPS_一致() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docs/插件作者指南.md");
        let text = std::fs::read_to_string(&path).expect("读不到作者指南");
        let start = "<!-- CAPS:START -->";
        let end = "<!-- CAPS:END -->";
        let table = caps_table();
        if std::env::var("QGENIE_UPDATE_DOCS").as_deref() == Ok("1") {
            let a = text.find(start).expect("文档里缺少起始标记");
            let b = text.find(end).expect("文档里缺少结束标记") + end.len();
            let updated = format!("{}{}\n{}\n{}{}", &text[..a], start, table, end, &text[b..]);
            std::fs::write(&path, updated).expect("写回作者指南失败");
            return;
        }
        /* 换行统一成 LF 再比：文档在 Windows 上可能被编辑器/脚本存成 CRLF，
           那是格式差异，不是内容过期。为这个报错会让人以为能力表真的错了。 */
        let got = between(&text, start, end).replace("\r\n", "\n");
        let want = table.replace("\r\n", "\n");
        assert_eq!(
            got.trim(),
            want.trim(),
            "作者指南的能力表过期了：QGENIE_UPDATE_DOCS=1 cargo test 作者指南 可重生成"
        );
    }
}
