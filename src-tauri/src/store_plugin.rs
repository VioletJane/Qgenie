//! 插件的数据层：一个插件一个 KV，存在它自己的数据目录里。
//!
//! 为什么由宿主提供，而不是让插件直接开文件写：
//! 原子写、配额、损坏自愈这三件事，每个插件作者都会各写一遍，而且**都会写错**。
//! 尤其是原子写——直接 `write` 一个 JSON，写到一半断电就得到一个半截文件，
//! 下次启动读不出来，用户看到的是"我的日记全没了"。
//!
//! 存储形态刻意选了 JSON 而不是 SQLite：
//! 单个插件的量级是"几百条日记"，不是"百万行"；JSON 能被用户直接打开看、
//! 能直接 diff、导出就是拷贝。等到真有人需要索引再说，那时再加也不迟。
//!
//! 布局：
//! ```text
//! data/plugins/<id>\
//!   store.json           ← {"v":3,"data":{"键":值}}
//!   store.corrupt-<ts>.json  ← 读不出来时原样留下的一份
//!   log.txt
//!   （插件自己的其它文件）
//! ```

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 单个插件 store 的上限。2MB 大概能放几千条日记，
/// 再多就该考虑"这是不是该存到别处"了——而不是让一个 JSON 涨到几十兆、每次读写都全量序列化。
pub const STORE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 单个数据的上限，防止一条记录把整份文件撑爆
pub const VALUE_MAX_BYTES: usize = 256 * 1024;

const FILE: &str = "store.json";

fn store_path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Disk {
    /// 数据结构的版本号。插件自己解释它，宿主只负责存和取——
    /// 只有插件知道自己从 v1 到 v2 要改什么，宿主猜不了
    #[serde(default)]
    v: u64,
    #[serde(default)]
    data: BTreeMap<String, Value>,
}

/// 哪个插件的库自愈过。放全局而不是放到 Store 实例上：
/// Store 是每次调用新建的，而"这个插件的数据坏过"这件事要让
/// 插件列表（另一个线程、另一条调用链）也能看到。
static RECOVERED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 这个目录的库自愈过吗？插件列表用它显示一条提示。
pub fn recovered_note(dir: &Path) -> Option<String> {
    RECOVERED
        .lock()
        .ok()
        .and_then(|m| m.get(&dir.to_string_lossy().to_string()).cloned())
}

pub struct Store {
    dir: PathBuf,
}

/// 打过补丁的读取结果：`recovered` 为真表示原文件读不出来、已经另存了一份。
pub struct Snapshot {
    pub disk: Disk,
    pub recovered: Option<String>,
}

impl Store {
    pub fn new(dir: &Path) -> Store {
        Store { dir: dir.to_path_buf() }
    }

    fn read(&self) -> Result<Snapshot, String> {
        let p = store_path(&self.dir);
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(_) => return Ok(Snapshot { disk: Disk::default(), recovered: None }),
        };
        // 空文件当成"还没写过"，不当成损坏：有些编辑器/同步盘会留 0 字节文件
        if text.trim().is_empty() {
            return Ok(Snapshot { disk: Disk::default(), recovered: None });
        }
        match serde_json::from_str::<Disk>(&text) {
            Ok(d) => Ok(Snapshot { disk: d, recovered: None }),
            Err(e) => {
                /* 读不出来时**绝不能**当成空数据继续用：
                   那样下一次写入就会把原来的内容覆盖掉，用户的数据就真没了。
                   做法是把它改名留档，再从一个空库开始——用户至少还能翻回那份文件。 */
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let keep = self.dir.join(format!("store.corrupt-{ts}.json"));
                let note = match std::fs::rename(&p, &keep) {
                    Ok(_) => format!("数据文件读不出来（{e}），原文件已另存为 {}", keep.display()),
                    Err(err) => format!("数据文件读不出来（{e}），而且改不了名（{err}）"),
                };
                eprintln!("[store] {}", note);
                if let Ok(mut m) = RECOVERED.lock() {
                    m.insert(self.dir.to_string_lossy().to_string(), note.clone());
                }
                Ok(Snapshot { disk: Disk::default(), recovered: Some(note) })
            }
        }
    }

    fn write(&self, disk: &Disk) -> Result<usize, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("建目录失败：{e}"))?;
        let text = serde_json::to_string(disk).map_err(|e| format!("序列化失败：{e}"))?;
        if text.len() > STORE_MAX_BYTES {
            return Err(format!(
                "数据超过上限（{} KB / {} KB），先删掉一些",
                text.len() / 1024,
                STORE_MAX_BYTES / 1024
            ));
        }
        let p = store_path(&self.dir);
        let tmp = self.dir.join("store.tmp.json");
        // 先写临时文件再改名：中途失败时原来的 store.json 仍然是完整的
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| format!("写临时文件失败：{e}"))?;
            f.write_all(text.as_bytes())
                .and_then(|_| f.sync_all())
                .map_err(|e| format!("写入失败：{e}"))?;
        }
        std::fs::rename(&tmp, &p).map_err(|e| format!("替换数据文件失败：{e}"))?;
        Ok(text.len())
    }

    pub fn get(&self, key: &str) -> Result<Option<Value>, String> {
        let s = self.read()?;
        Ok(s.disk.data.get(key).cloned())
    }

    pub fn set(&self, key: &str, value: Value) -> Result<usize, String> {
        let mut s = self.read()?;
        let n = value.to_string().len();
        if n > VALUE_MAX_BYTES {
            return Err(format!("这一条太大（{} KB，上限 {} KB）", n / 1024, VALUE_MAX_BYTES / 1024));
        }
        s.disk.data.insert(key.to_string(), value);
        self.write(&s.disk)
    }

    pub fn del(&self, key: &str) -> Result<bool, String> {
        let mut s = self.read()?;
        let had = s.disk.data.remove(key).is_some();
        if had {
            self.write(&s.disk)?;
        }
        Ok(had)
    }

    /// 按前缀列键。列表只给键名，不给值——
    /// "我有 200 条日记"和"把 200 条日记的内容全传过来"是完全不同的量级。
    pub fn keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        let s = self.read()?;
        Ok(s.disk
            .data
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    /// 一次写多条。全成功或全不写——写到一半失败会留下一半的新数据，
    /// 而调用方以为整批都没生效。
    pub fn tx(&self, ops: &[Value]) -> Result<usize, String> {
        let mut s = self.read()?;
        for (i, op) in ops.iter().enumerate() {
            let arr = op.as_array().ok_or_else(|| format!("第 {i} 条操作不是数组"))?;
            let kind = arr.first().and_then(|x| x.as_str()).unwrap_or("");
            let key = arr
                .get(1)
                .and_then(|x| x.as_str())
                .ok_or_else(|| format!("第 {i} 条缺键名"))?;
            match kind {
                "set" => {
                    let v = arr.get(2).cloned().unwrap_or(Value::Null);
                    if v.to_string().len() > VALUE_MAX_BYTES {
                        return Err(format!("第 {i} 条太大"));
                    }
                    s.disk.data.insert(key.to_string(), v);
                }
                "del" => {
                    s.disk.data.remove(key);
                }
                other => return Err(format!("第 {i} 条的操作「{other}」不认识，只支持 set / del")),
            }
        }
        self.write(&s.disk)
    }

    pub fn version(&self) -> Result<u64, String> {
        Ok(self.read()?.disk.v)
    }

    /// 只升不降：降版本意味着"新数据格式回退"，那不是迁移，那是回滚，
    /// 得由用户显式做，不能由一个 setter 顺手干出来。
    pub fn set_version(&self, v: u64) -> Result<u64, String> {
        let mut s = self.read()?;
        if v < s.disk.v {
            return Err(format!("不能把版本从 {} 降到 {}", s.disk.v, v));
        }
        if v == s.disk.v {
            return Ok(v);
        }
        s.disk.v = v;
        self.write(&s.disk)?;
        Ok(v)
    }

    /// 整体快照，导出用。
    pub fn dump(&self) -> Result<Value, String> {
        let s = self.read()?;
        Ok(json!({ "v": s.disk.v, "data": s.disk.data }))
    }

    /// 这个库自愈过吗（进程内记忆）。
    pub fn last_recovery(&self) -> Option<String> {
        recovered_note(&self.dir)
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("qgenie-store-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn 存取删() {
        let d = tmp("basic");
        let s = Store::new(&d);
        assert_eq!(s.get("a").unwrap(), None);
        s.set("a", json!({"n": 1})).unwrap();
        assert_eq!(s.get("a").unwrap(), Some(json!({"n": 1})));
        assert!(s.del("a").unwrap());
        assert!(!s.del("a").unwrap(), "删不存在的键应当返回 false");
        assert_eq!(s.get("a").unwrap(), None);
    }

    #[test]
    fn 按前缀列键() {
        let d = tmp("keys");
        let s = Store::new(&d);
        s.set("note:1", json!(1)).unwrap();
        s.set("note:2", json!(2)).unwrap();
        s.set("other", json!(3)).unwrap();
        assert_eq!(s.keys("note:").unwrap(), vec!["note:1", "note:2"]);
        assert_eq!(s.keys("").unwrap().len(), 3);
    }

    #[test]
    fn 事务全成功或全不写() {
        let d = tmp("tx");
        let s = Store::new(&d);
        s.set("keep", json!("old")).unwrap();
        let r = s.tx(&[
            json!(["set", "a", 1]),
            json!(["set", "b", 2]),
            json!(["boom", "c", 3]),
        ]);
        assert!(r.is_err());
        // 前两条不能因为后面的错而生效
        assert_eq!(s.get("a").unwrap(), None, "失败的事务不该留下半批数据");
        assert_eq!(s.get("keep").unwrap(), Some(json!("old")));
    }

    #[test]
    fn 版本只升不降() {
        let d = tmp("ver");
        let s = Store::new(&d);
        assert_eq!(s.version().unwrap(), 0);
        s.set_version(2).unwrap();
        assert_eq!(s.version().unwrap(), 2);
        assert!(s.set_version(1).is_err());
    }

    /// 最要紧的一条：读不出来时不能当成空库继续用。
    /// 当成空库的话，下一次写入就把原数据覆盖了，用户的日记就真没了。
    #[test]
    fn 损坏时留档而不是清空() {
        let d = tmp("corrupt");
        let p = d.join(FILE);
        std::fs::write(&p, "{ 这不是 json").unwrap();
        let s = Store::new(&d);
        assert_eq!(s.get("a").unwrap(), None);
        assert!(s.last_recovery().is_some(), "要能说出发生过自愈");
        assert!(recovered_note(&d).is_some(), "别的调用方也要能看到");
        // 原文件被改名留档了
        let kept: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("store.corrupt-"))
            .collect();
        assert_eq!(kept.len(), 1, "原文件应当被留档");
        let content = std::fs::read_to_string(kept[0].path()).unwrap();
        assert!(content.contains("这不是 json"), "留档的必须是原始内容");
    }

    #[test]
    fn 空文件不算损坏() {
        let d = tmp("empty");
        std::fs::write(d.join(FILE), "").unwrap();
        let s = Store::new(&d);
        assert_eq!(s.get("a").unwrap(), None);
        assert!(s.last_recovery().is_none(), "0 字节应当当作还没写过");
    }

    #[test]
    fn 超过配额要拒绝并说明() {
        let d = tmp("quota");
        let s = Store::new(&d);
        let big = "x".repeat(VALUE_MAX_BYTES + 1);
        let e = s.set("big", json!(big)).unwrap_err();
        assert!(e.contains("太大"), "{e}");
    }
}
