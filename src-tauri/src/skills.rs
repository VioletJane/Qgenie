//! 按需技能系统（兼容开放 Agent Skills `SKILL.md` 标准）。
//!
//! 设计思路（与 Google Android CLI / Claude Code / Antigravity 的 Skills 体系同源）：
//!   1. 常驻上下文只挂一份十几行的技能目录（`id: 一句话触发条件`），零常驻 Token 膨胀；
//!   2. Agent 遇到对应场景（如改电量/改时间、排障、或操作某个专属 App）时，
//!      通过只读工具 `read_skill(name)` 按需加载完整命令模板与避坑指南；
//!   3. 内置 7 份高频技能，同时自动扫描 `data/config/skills\<id>\SKILL.md`：
//!      用户可直接放入自定义 App Skill 或 Google 官方 `android-skills`，同名自动覆盖内置版。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

struct BuiltinSkill {
    id: &'static str,
    raw_md: &'static str,
}

const BUILTIN_SKILLS: &[BuiltinSkill] = &[
    BuiltinSkill {
        id: "android-system-sim",
        raw_md: r#"---
name: android-system-sim
description: 修改/模拟设备系统状态：电量与充电状态、系统时间与时区、GPS 定位、分辨率/DPI、弱网、短信/来电、暗黑模式与动画速度
---
# Android 系统状态修改与仿真速查

> **禁改红线**：严禁修改无障碍（`enabled_accessibility_services` / `accessibility_*`）、默认输入法（`default_input_method`）、ADB 开关（`adb_enabled`）或锁屏密码。

## 1. 修改电量与充电状态
- **通用方式（所有设备 / 云机 / 本地模拟器）**——用 `device_shell`：
  - 设置电量百分比（例如 25%）：`dumpsys battery set level 25`
  - 模拟未充电 / 充电中：`dumpsys battery unplug` 或 `dumpsys battery set status 2`（2=充电中, 3=放电中, 5=充满）
  - 模拟电池温度（单位 0.1℃，如 42℃）：`dumpsys battery set temp 420`
  - **恢复真实电量（必告知用户可随时还原）**：`dumpsys battery reset`
- **本地 AVD 硬件级模拟**——用 `emu_ctl`（`emulator-*` 可用）：
  - `power capacity 25`、`power ac off` / `power ac on`、`power status charging|discharging|full`、`power display`

## 2. 修改系统时间与时区
- 修改系统时钟需要 **root 权限**（`device_shell` 传 `as_root: true`）：
  1. 先关自动对时：`settings put global auto_time 0`
  2. 设时间（格式 `MMDDhhmmYYYY.ss`，例 2026-12-08 09:30:00）：`date 120809302026.00`（`as_root: true`）
  3. 同步通知系统时间变更：`am broadcast -a android.intent.action.TIME_SET`
  - 恢复自动对时：`settings put global auto_time 1`
- 修改时区（`as_root: true`）：
  - `settings put global auto_time_zone 0 && setprop persist.sys.timezone Asia/Shanghai`（或 `America/New_York` / `Asia/Tokyo`）

## 3. 修改 GPS 定位 / 弱网 / 短信 / 来电（仅本地 AVD，用 `emu_ctl`）
- 定位（注意顺序是 **经度 纬度**）：`geo fix 116.3974 39.9093`（北京天安门）
- 弱网限速/延迟：`network speed edge` / `network delay gprs`，恢复：`network speed full` + `network delay none`
- 模拟短信：`sms send 10086 "验证码 123456"`
- 模拟来电 / 挂断：`gsm call 13800138000` / `gsm cancel 13800138000`

## 4. 分辨率 / DPI / 亮屏 / 暗黑模式 / 动画（`device_shell`）
- 分辨率与密度：`wm size 1080x2400`、`wm density 420`，还原：`wm size reset`、`wm density reset`
- 暗黑模式：`cmd uimode night yes` / `no` / `auto`
- 屏幕亮度（0–255）：`settings put system screen_brightness_mode 0 && settings put system screen_brightness 180`
- 飞行模式：`cmd connectivity airplane-mode enable` / `disable`
- 关闭过渡动画提速：`settings put global window_animation_scale 0 && settings put global transition_animation_scale 0 && settings put global animator_duration_scale 0`
"#,
    },
    BuiltinSkill {
        id: "android-app-ops",
        raw_md: r#"---
name: android-app-ops
description: 应用生命周期控制（强杀/清数据/卸载/启禁用/授撤权限）、构造自定义 Intent/广播、设备内新建/改名/删文件与拉取 App 数据
---
# Android 应用控制、Intent 与文件操作速查

## 1. 设备文件操作（优先用 `device_fs`，避免 shell 引号和中文转义出错）
- 浏览目录：`device_fs(action="ls", path="/sdcard/Download")`
- 新建/覆盖文本文件：`device_fs(action="write", path="/sdcard/demo/note.txt", content="内容")`
- 新建目录：`device_fs(action="mkdir", path="/sdcard/demo")`
- 移动/重命名：`device_fs(action="mv", path="/sdcard/old.txt", dest_path="/sdcard/new.txt")`
- 删除文件/目录：`device_fs(action="rm", path="/sdcard/demo/note.txt")`（必经人工确认）
- 拉取到电脑工作区 / 推送到设备：`device_fs(action="pull"|"push", path="/sdcard/...", workspace_path="...")`
- 读取应用私有目录（`/data/data/<pkg>/...`）需 root：先用 `device_shell(cmd="cp /data/data/<pkg>/databases/app.db /data/local/tmp/app.db && chmod 644 /data/local/tmp/app.db", as_root=true)`，再用 `device_fs(action="pull", path="/data/local/tmp/app.db", workspace_path="app.db")`。

## 2. 应用生命周期与运行时权限（`device_shell`）
- 强制停止：`am force-stop <pkg>`
- 清空数据（高危，必确认）：`pm clear <pkg>`
- 卸载（高危，必确认）：`pm uninstall <pkg>`
- 禁用 / 启用：`pm disable-user --user 0 <pkg>` / `pm enable <pkg>`
- 查运行时权限：`dumpsys package <pkg> | sed -n '/runtime permissions:/,/User /p' | head -n 60`
- 授予 / 撤销权限：`pm grant <pkg> android.permission.CAMERA`、`pm revoke <pkg> android.permission.CAMERA`
- 查包详情（版本/ABI/路径）：`dumpsys package <pkg> | grep -E 'versionName|versionCode|minSdk|targetSdk|primaryCpuAbi|codePath|dataDir' | head -n 20`

## 3. 构造并发送自定义 Intent（`device_shell`）
- 启动 Activity：`am start -n <pkg>/<Activity> -a android.intent.action.VIEW -d "<uri>" --es key "val" --ei num 1 --ez flag true`
- 发送广播：`am broadcast -a <ACTION> --es msg "hello"`
- 启动服务：`am startservice -n <pkg>/<Service>`
"#,
    },
    BuiltinSkill {
        id: "android-crash-debug",
        raw_md: r#"---
name: android-crash-debug
description: 排查应用闪退、JNI/SO 原生崩溃、ANR 无响应、黑屏卡死、焦点错乱、架构不兼容与键盘弹不出
---
# Android 崩溃、ANR 与界面卡死排障 SOP

## 1. 闪退 / 启动即退 / ANR（先拿证据，别盲点重试）
1. 查综合崩溃：`crash(kind="all")`（同时汇总 Java 异常、`/data/tombstones` 原生墓碑与 `/data/anr`）。
2. 抓包名错误日志：`logs(pkg="<pkg>", level="E", limit=200)`；若混杂旧日志，先 `logs(clear=true)` → `device_shell("am force-stop <pkg>")` → `open(app="<pkg>")` 触发 → `logs(pkg="<pkg>", level="W")`。
3. 疑似架构不兼容（`UnsatisfiedLinkError` / `INSTALL_FAILED_NO_MATCHING_ABIS`）：
   - 查设备 ABI：`device_shell("getprop ro.product.cpu.abilist")`
   - 查工作区 APK 架构与 Manifest：`inspect_apk(file="xxx.apk")`
   - 查已装包主 ABI：`device_shell("dumpsys package <pkg> | grep -E 'primaryCpuAbi|secondaryCpuAbi'")`

## 2. 黑屏 / 卡死 / 焦点错乱 / 键盘异常（用 `device_shell` 精炼透视）
- 任务栈与当前前台：`dumpsys activity activities | grep -E 'topResumedActivity|mResumedActivity|Task\\{|Hist #' | head -n 40`
- 窗口焦点与浮层遮挡：`dumpsys window displays | grep -E 'mCurrentFocus|mFocusedApp|SurfaceView|Window\\{' | head -n 45`
- 输入法状态：`ime list -s; settings get secure default_input_method; dumpsys input_method | grep -E 'mCurMethodId|mInputShown' | head -n 10`
- 显示参数：`wm size; wm density`

## 3. 输出规范
- 超大输出落盘在 `spill/`，用 `read` 精读关键帧，结论按 `### 现象` → `### 根因`（附堆栈/日志代码块与 `[日志](file:///spill/...)` 链接）→ `### 修复建议` 输出。
"#,
    },
    BuiltinSkill {
        id: "android-net-diag",
        raw_md: r#"---
name: android-net-diag
description: 排查设备连不上网、全局代理不生效、DNS 解析失败、路由异常或配置/清除抓包代理
---
# Android 网络、代理与抓包诊断速查

## 1. 一键采集设备网络画像（`device_shell`，只读免审批）
```bash
echo "airplane=$(settings get global airplane_mode_on)"
echo "http_proxy=$(settings get global http_proxy)"
echo "dns1=$(getprop net.dns1) dns2=$(getprop net.dns2)"
ip -4 addr show 2>/dev/null | grep -E 'inet |^[0-9]+:' | head -n 16
ip route 2>/dev/null | head -n 10
```
- 查默认网络能力与校验状态：
  `dumpsys connectivity | grep -E 'Active default network|LinkAddresses|DnsAddresses|HttpProxy|VALIDATED' | head -n 35`
- 测目标连通性：`ping -c 2 -W 2 <host>`

## 2. 配置或清除设备 HTTP 代理（`device_shell`）
- 设置代理（模拟器访问宿主机常用 `10.0.2.2:<端口>`）：
  `settings put global http_proxy 10.0.2.2:7890`
- 清除代理：
  `settings put global http_proxy :0`
"#,
    },
    BuiltinSkill {
        id: "android-perf-probe",
        raw_md: r#"---
name: android-perf-probe
description: 测量应用冷启动耗时、内存 PSS 分布、渲染掉帧率（gfxinfo）与高 CPU 占用进程
---
# Android 性能、内存与启动测速速查

## 1. 测量冷启动耗时（`device_shell`）
1. 查桌面启动入口：`cmd package resolve-activity --brief -c android.intent.category.LAUNCHER <pkg> | tail -n 1`
2. 强杀后冷启动测速：`am force-stop <pkg> && sleep 0.5 && am start -W -n <pkg>/<Activity>`
   - 关注输出中的 `ThisTime`、`TotalTime`、`WaitTime`（毫秒）。

## 2. 内存占用（`device_shell`，只读）
`dumpsys meminfo <pkg> | grep -E 'TOTAL PSS:|TOTAL:|Native Heap|Dalvik Heap|Graphics|Views:|Activities:' | head -n 16`

## 3. 渲染帧率与掉帧率（`device_shell`，只读）
`dumpsys gfxinfo <pkg> | grep -E 'Total frames rendered|Janky frames|50th percentile|90th percentile|95th percentile|99th percentile' | head -n 12`

## 4. 进程与 CPU 排查（`device_shell`，只读）
`ps -A -o PID,USER,%CPU,RSS,NAME 2>/dev/null | head -n 50` 或 `top -b -n 1 -m 15 2>/dev/null || top -n 1 | head -n 25`
"#,
    },
    BuiltinSkill {
        id: "android-cli-dev",
        raw_md: r#"---
name: android-cli-dev
description: 仅查官方 Android 文档或管理 SDK 组件，不提供应用开发、打包工具
---
# Google Android CLI 协同用法（通过宿主机 `run` 调用）

仅在用户需要通过 Google Android CLI 查询文档或管理 SDK 时使用。
- 查官方 Android 知识库：`run(cmd="android docs <关键词>")`（如 Jetpack Compose、Android 16 权限变更）
- 查/装 SDK 组件：`run(cmd="android sdk list")`、`run(cmd="android sdk install <pkg>")`

若提示未安装 `android`，告知用户可从 https://developer.android.com/tools/agents/quickstart 安装，或改用 `search` / `device_shell`。
"#,
    },
    BuiltinSkill {
        id: "app-bilibili",
        raw_md: r#"---
name: app-bilibili
description: 哔哩哔哩（tv.danmaku.bili）专属操作指南：深链直达搜索/视频/空间、排序筛选、弹窗与悬浮气泡避坑
---
# 哔哩哔哩（`tv.danmaku.bili`）操作技能

## 1. 深链直达（优先用 `open`，一步跳过多层点击）
- 搜关键词：`open(app="bilibili://search?keyword=<关键词>")`
- 直开视频：`open(app="bilibili://video/<BV号>")`
- UP 主空间：`open(app="bilibili://space/<uid>")`
- 若直接打开首页：`open(app="tv.danmaku.bili")` → `wait_for(condition="loaded:tv.danmaku.bili", timeout=20)`

## 2. 搜索结果页与筛选技巧
- 刚进入搜索页时，顶部常弹出仅 1 个节点的悬浮引导气泡（如「可以分享UP…」）：若 `screen` 只看到 1 个节点，直接 `wait_for(condition="change", timeout=8)` 等其消失即可，别反复点或误判为空页。
- 按播放量/时间筛选：搜索页上方有「综合」「最多播放」「最新发布」等排序按钮，优先直接点对应文字标签，无需盲翻 8 屏。
- 视频卡片点击：直接点视频标题文本节点即可进入播放页；封面区域有时是无文字 `ImageView`，点文字标题更稳。

## 3. 视频播放页就绪判定与弹窗处理
- 进入播放页后用 `wait_for(condition="text:简介|评论", timeout=15)` 等待页面就绪。
- 遇到开屏广告/青少年模式/登录诱导弹窗：优先点「跳过」「我知道了」「暂不」或按 `KEYCODE_BACK` 关闭；真需要登录账号时立刻 `handoff`。
"#,
    },
];

#[derive(Serialize, Deserialize, Default)]
struct SkillsState {
    #[serde(default)]
    disabled: Vec<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SkillView {
    pub id: String,
    pub name: String,
    pub description: String,
    /// `"builtin"` | `"custom"` | `"override"`
    pub source: String,
    pub enabled: bool,
    pub path: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SkillsListResp {
    pub skills_dir: String,
    pub skills: Vec<SkillView>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SkillDetail {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub enabled: bool,
    pub raw_md: String,
    pub body: String,
}

pub fn skills_dir() -> PathBuf {
    crate::paths::data().join("skills")
}

fn state_path() -> PathBuf {
    crate::paths::config().join("skills_state.json")
}

fn load_disabled() -> HashSet<String> {
    let Ok(raw) = std::fs::read_to_string(state_path()) else {
        return HashSet::new();
    };
    let st: SkillsState = serde_json::from_str(&raw).unwrap_or_default();
    st.disabled.into_iter().collect()
}

fn save_disabled(disabled: &HashSet<String>) -> Result<(), String> {
    let p = state_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let mut list: Vec<String> = disabled.iter().cloned().collect();
    list.sort();
    let body = serde_json::to_string_pretty(&SkillsState { disabled: list })
        .map_err(|e| format!("序列化技能状态失败: {e}"))?;
    std::fs::write(&p, body).map_err(|e| format!("写入技能状态失败: {e}"))
}

fn valid_skill_id(raw: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if matches!(ch, '-' | '_' | ' ') {
            if !out.is_empty() && !prev_sep {
                out.push('-');
                prev_sep = true;
            }
        }
    }
    let id = out.trim_matches('-').to_string();
    if id.is_empty() || id.len() > 64 {
        return Err("技能 ID 需由 1–64 个英文字母、数字或连字符组成（如 app-wechat）".into());
    }
    Ok(id)
}

/// 解析 `SKILL.md` 的 YAML frontmatter（`--- ... ---`），返回 `(name, description, body)`。
pub fn parse_skill_md(fallback_id: &str, raw: &str) -> (String, String, String) {
    let norm = raw.replace("\r\n", "\n");
    let mut name = String::new();
    let mut desc = String::new();
    let mut body = norm.as_str();

    if let Some(rest) = norm.strip_prefix("---\n") {
        if let Some((fm, after)) = rest.split_once("\n---\n") {
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v
                        .trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .trim()
                        .to_string();
                    if key == "name" && !val.is_empty() {
                        name = val;
                    } else if key == "description" && !val.is_empty() {
                        desc = val;
                    }
                }
            }
            body = after;
        }
    }

    if name.is_empty() {
        name = fallback_id.to_string();
    }
    if desc.is_empty() {
        // 没有 frontmatter 时取正文第一行标题或首句作为摘要
        desc = body
            .lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or("自定义技能")
            .chars()
            .take(100)
            .collect();
    }
    (name, desc, body.trim().to_string())
}

struct LoadedSkill {
    id: String,
    name: String,
    description: String,
    source: String,
    enabled: bool,
    path: Option<PathBuf>,
    raw_md: String,
    body: String,
}

fn load_all_skills() -> Vec<LoadedSkill> {
    let disabled = load_disabled();
    let mut map: BTreeMap<String, LoadedSkill> = BTreeMap::new();

    for b in BUILTIN_SKILLS {
        let (name, desc, body) = parse_skill_md(b.id, b.raw_md);
        map.insert(
            b.id.to_string(),
            LoadedSkill {
                id: b.id.to_string(),
                name,
                description: desc,
                source: "builtin".into(),
                enabled: !disabled.contains(b.id),
                path: None,
                raw_md: b.raw_md.to_string(),
                body,
            },
        );
    }

    let dir = skills_dir();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let md_path = p.join("SKILL.md");
            if !md_path.is_file() {
                continue;
            }
            let Some(folder) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(id) = valid_skill_id(folder) else {
                continue;
            };
            let Ok(raw_md) = std::fs::read_to_string(&md_path) else {
                continue;
            };
            let (name, desc, body) = parse_skill_md(&id, &raw_md);
            let source = if map.contains_key(&id) {
                "override".into()
            } else {
                "custom".into()
            };
            map.insert(
                id.clone(),
                LoadedSkill {
                    id: id.clone(),
                    name,
                    description: desc,
                    source,
                    enabled: !disabled.contains(&id),
                    path: Some(md_path),
                    raw_md,
                    body,
                },
            );
        }
    }

    map.into_values().collect()
}

pub fn list_skills() -> SkillsListResp {
    let dir = skills_dir();
    let skills = load_all_skills()
        .into_iter()
        .map(|s| SkillView {
            id: s.id,
            name: s.name,
            description: s.description,
            source: s.source,
            enabled: s.enabled,
            path: s.path.map(|p| p.to_string_lossy().to_string()),
        })
        .collect();
    SkillsListResp {
        skills_dir: dir.to_string_lossy().to_string(),
        skills,
    }
}

pub fn read_skill_detail(id: &str) -> Result<SkillDetail, String> {
    let key = id.trim().to_ascii_lowercase();
    load_all_skills()
        .into_iter()
        .find(|s| s.id.eq_ignore_ascii_case(&key) || s.name.eq_ignore_ascii_case(&key))
        .map(|s| SkillDetail {
            id: s.id,
            name: s.name,
            description: s.description,
            source: s.source,
            enabled: s.enabled,
            raw_md: s.raw_md,
            body: s.body,
        })
        .ok_or_else(|| format!("找不到技能：{id}"))
}

/// 供 Agent `read_skill(name)` 按需读取已启用技能的完整 Markdown 内容。
pub fn read_skill_for_agent(name: &str) -> Result<String, String> {
    let key = name.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err("read_skill 需要 name（技能 ID）".into());
    }
    let all = load_all_skills();
    if let Some(s) = all
        .iter()
        .find(|s| s.enabled && (s.id.eq_ignore_ascii_case(&key) || s.name.eq_ignore_ascii_case(&key)))
    {
        return Ok(format!("# Skill: {}\n\n{}", s.id, s.body));
    }
    let avail: Vec<&str> = all.iter().filter(|s| s.enabled).map(|s| s.id.as_str()).collect();
    Err(format!(
        "没有已启用的技能「{name}」。当前可用：{}",
        if avail.is_empty() { "（无）".into() } else { avail.join(" / ") }
    ))
}

/// 供 `build_context_note` 注入的超精简技能目录（仅列已启用技能的 `id: description`）。
pub fn context_index() -> String {
    let enabled: Vec<LoadedSkill> = load_all_skills()
        .into_iter()
        .filter(|s| s.enabled)
        .collect();
    if enabled.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "【可用技能目录】\n",
    );
    for s in enabled {
        let brief=s.description.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("- `{}`：{}\n", s.id, brief.chars().take(200).collect::<String>()));
    }
    out
}

/// 新建或编辑覆盖技能（保存为标准 `<skills_dir>/<id>/SKILL.md`）。
pub fn save_skill(id_raw: &str, name: &str, description: &str, body: &str) -> Result<SkillView, String> {
    let id = valid_skill_id(id_raw)?;
    let body_trimmed = body.trim();
    if body_trimmed.is_empty() {
        return Err("技能正文不能为空".into());
    }
    let display_name = if name.trim().is_empty() {
        id.as_str()
    } else {
        name.trim()
    };
    let desc = if description.trim().is_empty() {
        "自定义技能"
    } else {
        description.trim()
    };
    let clean_desc = desc.replace(['\r', '\n'], " ");
    let clean_name = display_name.replace(['\r', '\n'], " ");
    let content = format!(
        "---\nname: {clean_name}\ndescription: {clean_desc}\n---\n{body_trimmed}\n"
    );

    let dir = skills_dir().join(&id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建技能目录失败: {e}"))?;
    let md_path = dir.join("SKILL.md");
    std::fs::write(&md_path, content).map_err(|e| format!("写入 SKILL.md 失败: {e}"))?;

    // 保存时自动启用该技能
    let mut disabled = load_disabled();
    if disabled.remove(&id) {
        let _ = save_disabled(&disabled);
    }

    let detail = list_skills()
        .skills
        .into_iter()
        .find(|s| s.id == id)
        .ok_or("保存后读取技能失败")?;
    Ok(detail)
}

/// 删除自定义技能（如果是覆盖内置技能，则自动恢复为内置版本）。
pub fn delete_skill(id: &str) -> Result<(), String> {
    let id = valid_skill_id(id)?;
    let dir = skills_dir().join(&id);
    if !dir.exists() {
        return Err("内置默认技能不可删除，可通过开关停用".into());
    }
    std::fs::remove_dir_all(&dir).map_err(|e| format!("删除技能目录失败: {e}"))?;
    Ok(())
}

pub fn set_enabled(id: &str, enabled: bool) -> Result<SkillView, String> {
    let key = id.trim().to_ascii_lowercase();
    let mut disabled = load_disabled();
    if enabled {
        disabled.remove(&key);
    } else {
        disabled.insert(key.clone());
    }
    save_disabled(&disabled)?;
    list_skills()
        .skills
        .into_iter()
        .find(|s| s.id == key)
        .ok_or_else(|| format!("找不到技能：{id}"))
}

pub fn ensure_dir() -> PathBuf {
    let d = skills_dir();
    let _ = std::fs::create_dir_all(&d);
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 解析skill_md前置元信息() {
        let raw = "---\nname: app-demo\ndescription: \"测试应用技能\"\n---\n# 标题\n正文内容\n";
        let (n, d, b) = parse_skill_md("fallback", raw);
        assert_eq!(n, "app-demo");
        assert_eq!(d, "测试应用技能");
        assert!(b.starts_with("# 标题"));
        assert!(b.contains("正文内容"));

        // 无 frontmatter 时也能正常回退
        let (n2, d2, b2) = parse_skill_md("my-app", "# 我的应用\n第一步打开首页");
        assert_eq!(n2, "my-app");
        assert_eq!(d2, "我的应用");
        assert!(b2.contains("第一步打开首页"));
    }

    #[test]
    fn 内置技能全部合法且可按需读取() {
        assert!(BUILTIN_SKILLS.len() >= 7);
        for b in BUILTIN_SKILLS {
            let (n, d, body) = parse_skill_md(b.id, b.raw_md);
            assert!(!n.is_empty());
            assert!(!d.is_empty());
            assert!(body.len() > 80, "内置技能 {} 内容过短", b.id);
        }
        let idx = context_index();
        assert!(idx.contains("android-system-sim"));
        assert!(idx.contains("app-bilibili"));
        let sim = read_skill_for_agent("android-system-sim").unwrap();
        assert!(sim.contains("dumpsys battery set level"));
        assert!(sim.contains("geo fix"));
    }

    #[test]
    fn 技能id归一化与校验() {
        assert_eq!(valid_skill_id("App WeChat").unwrap(), "app-wechat");
        assert_eq!(valid_skill_id("android_system_sim").unwrap(), "android-system-sim");
        assert!(valid_skill_id("   ").is_err());
    }
}
