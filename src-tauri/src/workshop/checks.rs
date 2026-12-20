//! Optional local-emulator acceptance profiles. Journal before changing any setting.
use super::*;
use std::io::Write;
use serde::{Deserialize,Serialize};
#[derive(Clone,Copy,Serialize,Deserialize,Debug,PartialEq)]
#[serde(rename_all="snake_case")]
pub enum Profile{Dark,Font,Landscape,Density,Keyboard,Offline,Restart}
impl Profile{
    fn label(self)->&'static str{match self{Self::Dark=>"深色",Self::Font=>"大字体",Self::Landscape=>"横屏",Self::Density=>"密度",Self::Keyboard=>"软键盘",Self::Offline=>"飞行模式",Self::Restart=>"冷启动"}}
}
#[derive(Serialize,Deserialize,Clone,Copy,PartialEq)]
enum Setting{Night,Font,Rotate,Angle,Dpi,Ime,Air}
use Setting::*;
impl Setting{
 fn key(self)->(&'static str,&'static str){match self{Font=>("system","font_scale"),Rotate=>("system","accelerometer_rotation"),Angle=>("system","user_rotation"),Ime=>("secure","show_ime_with_hard_keyboard"),Air=>("global","airplane_mode_on"),_=>unreachable!()}}
 fn valid(self,v:&str)->bool{
    match self{
        Night=>matches!(v,"yes"|"no"|"auto"),
        Dpi=>v=="reset"||v.parse::<u32>().is_ok_and(|n|(72..=1500).contains(&n)),
        Air=>matches!(v,"0"|"1"),
        Font=>v=="null"||v.parse::<f32>().is_ok_and(|n|n>0.0&&n<=10.0)&&v.bytes().all(|c|c.is_ascii_digit()||c==b'.'),
        Angle=>matches!(v,"0"|"1"|"2"|"3"|"null"),
        _=>matches!(v,"0"|"1"|"null")
    }
 }
}
#[derive(Serialize,Deserialize)]
struct Change{key:Setting,old:String,set:String}
// Retain a failed journal for retry. Never revert a value a user has since changed.
fn rollback(changes:&[Change],read:impl Fn(Setting)->Result<String,String>,apply:impl Fn(Setting,&str)->Result<(),String>)->Result<(),String>{
    let mut failed=false;
    for c in changes.iter().rev(){
        let result=read(c.key).and_then(|now|if now==c.set{apply(c.key,&c.old)}else{Ok(())});
        failed|=result.is_err();
    }
    if failed{Err("部分设置未能恢复，请重连原实例后点「恢复环境」".into())}else{Ok(())}
}
pub(super) struct Device<'a>{pub state:&'a crate::AppState,pub avd:&'a str,pub serial:&'a str}
impl Device<'_>{
 fn shell(&self,args:&[&str])->Result<String,String>{
    let (sdk,local)=crate::checked_connection(self.state,self.avd,self.serial)?;
    if !local{return Err("环境与升级验收仅支持本地模拟器".into())}
    let mut cmd=crate::host::background(&sdk.adb);
    cmd.args(["-s",self.serial,"shell"]).args(args);
    crate::ui::Budget::default().output(&mut cmd).map(|v|String::from_utf8_lossy(&v).trim().to_string())
 }
 fn read(&self,k:Setting)->Result<String,String>{
    let value=match k{
        Night=>self.shell(&["cmd","uimode","night"])?.split_whitespace().last().unwrap_or("").to_lowercase(),
        Dpi=>{
            let out=self.shell(&["wm","density"])?;
            if !out.contains("Physical density:"){return Err("无法识别显示密度".into())}
            out.lines().find_map(|l|l.strip_prefix("Override density: ")).unwrap_or("reset").to_string()
        }
        _=>{let (area,key)=k.key();self.shell(&["settings","get",area,key])?}
    };
    if !k.valid(&value){return Err("无法安全读取当前环境，已跳过变更".into())}
    Ok(value)
 }
 fn set(&self,k:Setting,v:&str)->Result<(),String>{
    if !k.valid(v){return Err("环境值无效".into())}
    match k{
        Night=>self.shell(&["cmd","uimode","night",v])?,
        Dpi=>self.shell(&["wm","density",v])?,
        Air=>self.shell(&["cmd","connectivity","airplane-mode",if v=="1"{"enable"}else{"disable"}])?,
        _=>{let (area,key)=k.key();if v=="null"{self.shell(&["settings","delete",area,key])?}else{self.shell(&["settings","put",area,key,v])?}}
    };
    if self.read(k)?!=v{return Err("设备未应用设置".into())}
    Ok(())
 }
 fn journal(&self)->PathBuf{
    let key:String=digest(self.avd.as_bytes()).iter().map(|v|format!("{v:02x}")).collect();
    crate::paths::data().join(format!("acceptance-{key}.json"))
 }
 pub fn restore(&self)->Result<(),String>{
    let path=self.journal();
    if !path.try_exists().map_err(|e|e.to_string())?{return Ok(())}
    let changes:Vec<Change>=serde_json::from_slice(&fs::read(&path).map_err(|e|e.to_string())?).map_err(|_|"环境恢复记录损坏")?;
    rollback(&changes,|k|self.read(k),|k,v|self.set(k,v))?;
    fs::remove_file(path).map_err(|e|e.to_string())
 }
 pub fn profiles(&self,profiles:&[Profile],pkg:&str)->Result<String,String>{
    let grant=crate::providers::Grant::get(crate::plugin::WORKSHOP);
    let mut done=Vec::new();
    for &p in profiles{
        if !grant.valid()||!crate::plugin::workshop_enabled(){return Err("工坊已停用".into())}
        let pairs:&[(Setting,&str)]=match p{
            Profile::Dark=>&[(Night,"yes")],Profile::Font=>&[(Font,"1.3")],
            Profile::Landscape=>&[(Rotate,"0"),(Angle,"1")],Profile::Density=>&[(Dpi,"320")],
            Profile::Keyboard=>&[(Ime,"1")],Profile::Offline=>&[(Air,"1")],Profile::Restart=>&[]
        };
        let mut changes=vec![];
        for &(key,set) in pairs{
            let old=self.read(key)?;
            if old!=set{changes.push(Change{key,old,set:set.into()})}
        }
        if !changes.is_empty(){
            let path=self.journal();
            let mut f=fs::File::create_new(&path).map_err(|_|"请先恢复上一轮环境")?;
            f.write_all(&serde_json::to_vec(&changes).unwrap()).and_then(|_|f.sync_all()).map_err(|e|e.to_string())?;
        }
        let result=(||->Result<(),String>{
            for c in changes {
                if !grant.valid(){return Err("工坊已停用".into())}
                if self.read(c.key)?!=c.old{return Err("设置已被手动更改".into())}
                self.set(c.key,&c.set)?;
            }
            if p==Profile::Restart{self.shell(&["am","force-stop",pkg])?;}
            std::thread::sleep(std::time::Duration::from_millis(450));
            if !grant.valid(){return Err("工坊已停用".into())}
            verify(self.state,self.avd,self.serial,pkg,&std::sync::atomic::AtomicBool::new(false),None)
        })();
        self.restore()?;
        result.map_err(|e|format!("{} · {e}",p.label()))?;
        done.push(p.label());
    }
    Ok(done.join("、"))
 }
 pub fn upgrade(&self,item:&Entry,install:impl FnOnce()->Result<(),String>)->Result<String,String>{
    let pkg=&item.package;
    let adb=crate::checked_device(self.state,self.avd,self.serial)?.adb;
    let before=crate::debug::installed_build(&adb,self.serial,pkg)?;
    let from=before["artifact"]["code"].as_u64().ok_or("未识别本机旧版本，未安装")?;
    let to=item.version.as_ref().and_then(|v|v["code"].as_u64()).ok_or("请先重新构建新版本")?;
    if from>=to{return Err("升级目标必须高于已安装版本".into())}
    let marker=format!("qg-probe-{}",crate::store::new_turn_id());
    self.shell(&["run-as",pkg,"mkdir",&marker]).map_err(|_|"无法写入独立数据标记，未安装")?;
    let result=(||{
        if crate::debug::installed_build(&adb,self.serial,pkg)?!=before{return Err("旧版本发生变化".into())}
        install()
    })();
    let removed=self.shell(&["run-as",pkg,"rmdir",&marker]);
    result?;
    removed.map_err(|_|"升级后未确认数据标记或清理失败，需检查应用数据")?;
    Ok(format!("vCode {from} → {to} · 私有目录标记保留"))
 }
}
#[test]
fn rollback_preserves_manual_edits_and_retries_disconnects(){
    let state=std::cell::RefCell::new(vec![]);
    let changes=[Change{key:Font,old:"1.0".into(),set:"1.3".into()},Change{key:Dpi,old:"reset".into(),set:"320".into()}];
    let write=|k,v:&str|{state.borrow_mut().push((k,v.to_owned()));Ok(())};
    assert!(rollback(&changes,|k|if k==Dpi{Err("offline".into())}else{Ok("1.3".into())},write).is_err());
    assert!(*state.borrow()==[(Font,"1.0".into())]);
    rollback(&changes,|k|Ok(if k==Dpi{"320"}else{"1.5"}.into()),write).unwrap();
    assert!(*state.borrow()==[(Font,"1.0".into()),(Dpi,"reset".into())]);
}
#[test]
fn recovery_whitelist(){
    assert!(Font.valid("1.0")&&Night.valid("auto")&&Dpi.valid("reset"));
    for k in [Night,Font,Rotate,Angle,Dpi,Ime,Air]{for v in ["0;exit","-1","NaN","1\n","123456"]{assert!(!k.valid(v))}}
}
