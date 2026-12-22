//! GitHub only. Discovery metadata is display-only; installation rechecks GitHub and the signed package.
use super::*;
use serde_json::{json,Value};
use std::{fs,io::{Cursor,Read},time::{Duration,Instant}};
use crate::http;

const API:&str="https://api.github.com";
const LIMIT:usize=4*1024*1024;
const TOPIC:&str="qgenie-plugin";
type Files=BTreeMap<String,Vec<u8>>;

fn repo(input:&str)->Result<&str,String>{
    let name=input.trim().trim_start_matches("https://github.com/").trim_end_matches('/').trim_end_matches(".git");
    let valid=|s:&str| !s.is_empty() && s.len()<=100 && !matches!(s,"."|"..")
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || b"-._".contains(&b));
    name.split_once('/').filter(|(a,b)|valid(a)&&valid(b)).map(|_|name)
        .ok_or_else(||"请输入 GitHub 仓库地址或 作者/仓库名".into())
}

async fn get(url:String,limit:usize)->Result<Vec<u8>,String>{
    let mut response=http::component_client(http::web_route(),true)?.get(url)
        .header("User-Agent","Qgenie-Market").timeout(Duration::from_secs(if limit>LIMIT {90}else{12}))
        .send().await.map_err(|_|"无法连接 GitHub，请检查网络或代理")?;
    match response.status().as_u16(){
        200=>(),
        403|429=>return Err("GitHub 暂时限制访问，请稍后重试".into()),
        404=>return Err("未找到公开仓库、正式版本或所需文件".into()),
        n=>return Err(format!("GitHub 请求失败（{n}）")),
    }
    let mut data=Vec::new();
    while let Some(part)=response.chunk().await.map_err(|_|"GitHub 下载中断")?{
        if data.len()+part.len()>limit {return Err("市场文件过大".into());}
        data.extend_from_slice(&part);
    }
    Ok(data)
}

async fn json_get(url:String,limit:usize)->Result<Value,String>{
    serde_json::from_slice(&get(url,limit).await?).map_err(|_|"GitHub 返回格式异常".into())
}

#[derive(Serialize,Deserialize,Clone)]
struct Item {
    repo:String, repository:u64, stars:u64, updated:String,
    id:String, name:String, version:String, description:String,
    #[serde(default)] min_host:Option<String>,
    #[serde(default)] api:Option<u32>,
    #[serde(default)] platforms:Vec<String>,
}

impl Item {
    fn valid(&self)->bool {
        repo(&self.repo)==Ok(self.repo.as_str()) && self.repository>0 && id_ok(&self.id)
            && version_ok(&self.version) && !self.name.trim().is_empty() && self.name.chars().count()<=40
            && self.description.len()<=2048 && self.updated.len()<=40
    }
    fn display(&self)->Value {
        let mut row=json!(self);
        row["reason"]=json!(install::supports(self.api,self.min_host.as_deref(),&self.platforms).err());
        row
    }
}

async fn lookup(name:&str)->Result<Value,String>{
    let path=if let Ok(id)=name.parse::<u64>() {format!("repositories/{id}")} else {format!("repos/{}",repo(name)?)};
    let info=json_get(format!("{API}/{path}"),256*1024).await?;
    if info["archived"]!=false || info["private"]!=false || info["disabled"]==true
        || !info["topics"].as_array().is_some_and(|t|t.iter().any(|x|x==TOPIC)){
        return Err("仅支持带 qgenie-plugin 主题的公开、未归档仓库".into());
    }
    Ok(info)
}

async fn describe(info:Value)->Result<Item,String>{
    let name=repo(info["full_name"].as_str().unwrap_or(""))?;
    let m=json_get(format!("https://github.com/{name}/releases/latest/download/manifest.json"),256*1024).await?;
    let item: Item=serde_json::from_value(json!({
        "repo":name,"repository":info["id"],"stars":info["stargazers_count"],"updated":info["pushed_at"],
        "id":m["id"],"name":m["name"],"version":m["version"],"description":m["description"].as_str().unwrap_or(""),
        "min_host":m["minHost"],"api":m["api"],"platforms":m.get("platforms").cloned().unwrap_or(json!([]))
    })).map_err(|_|"发布清单格式错误")?;
    if !item.valid(){return Err("发布清单内容无效".into());}
    Ok(item)
}

async fn search(query:&str)->Result<(Vec<Item>,String),String>{
    if query.contains('/') { return Ok((vec![describe(lookup(query).await?).await?],"GitHub 仓库".into())); }
    let mut url=reqwest::Url::parse(&format!("{API}/search/repositories")).unwrap();
    let words=query.split_whitespace().filter(|s|!s.contains(':')).collect::<Vec<_>>().join(" ");
    url.query_pairs_mut().append_pair("q",&format!("topic:{TOPIC} archived:false {words}"))
        .append_pair("sort","stars").append_pair("per_page","20");
    let results=json_get(url.into(),LIMIT).await?;
    let repos=results["items"].as_array().ok_or("搜索结果格式异常")?;
    let mut set=tokio::task::JoinSet::new();
    let mut items=Vec::new();
    for info in repos.iter().take(20) {
        set.spawn(describe(info.clone()));
        if set.len()==5 {
            if let Some(Ok(Ok(item)))=set.join_next().await {items.push(item);}
        }
    }
    while let Some(out)=set.join_next().await {if let Ok(Ok(item))=out {items.push(item);}}
    items.sort_by_key(|x|std::cmp::Reverse(x.stars));
    if items.is_empty() && !repos.is_empty(){return Err("未能读取发布清单，请检查网络或仓库的正式 Release".into());}
    let skipped=repos.len()-items.len();
    let mut note="GitHub 实时搜索 · 前 20 个仓库".to_string();
    if skipped>0 {note.push_str(&format!(" · {skipped} 个清单不可用"));}
    Ok((items,note))
}

fn index(bytes:&[u8])->Result<Vec<Item>,String>{
    let items:Vec<Item>=serde_json::from_slice(bytes).map_err(|_|"市场索引格式错误")?;
    let mut ids=HashSet::new();
    if items.len()>1000 || !items.iter().all(|i|i.valid() && ids.insert(i.repository)){
        return Err("市场索引无效".into());
    }
    Ok(items)
}

// 未进入热门列表或已改名的插件，按安装时绑定的仓库编号补查。
async fn include_installed(items:&mut Vec<Item>,note:&mut String)->Result<(),String>{
    let mut jobs=tokio::task::JoinSet::new();
    let mut missing=0;
    for (id,source) in state()?.sources {
        let Some(repo)=source.strip_prefix("github:").and_then(|v|v.split(':').next()?.parse::<u64>().ok()) else {continue};
        if items.iter().any(|x|x.repository==repo) {continue;}
        missing+=1;
        jobs.spawn(async move {
            let item=describe(lookup(&repo.to_string()).await?).await?;
            if item.repository!=repo || item.id!=id {return Err("仓库身份已变化".to_string());}
            Ok(item)
        });
        if jobs.len()==4 {
            if let Some(Ok(Ok(item)))=jobs.join_next().await {items.push(item);missing-=1;}
        }
    }
    while let Some(out)=jobs.join_next().await {if let Ok(Ok(item))=out {items.push(item);missing-=1;}}
    if missing>0 {note.push_str(&format!(" · {missing} 个已安装插件未能检查"));}
    Ok(())
}

async fn discover()->Result<(Vec<Item>,String),String>{
    let source=std::env::var("QGENIE_MARKET_REPO").ok().or_else(||option_env!("QGENIE_MARKET_REPO").or(option_env!("GITHUB_REPOSITORY")).map(String::from));
    if let Some(source)=source {
        let name=repo(&source)?;
        let url=format!("https://raw.githubusercontent.com/{name}/market/market.json");
        if let Ok(items)=get(url,LIMIT).await.and_then(|b|index(&b)){
            return Ok((items,"GitHub 索引".into()));
        }
    }
    search("").await
}

pub(crate) async fn list(query:String,refresh:bool)->Result<Value,String>{
    static SINGLE:tokio::sync::Mutex<()>=tokio::sync::Mutex::const_new(());
    let _guard=SINGLE.try_lock().map_err(|_|"市场正在刷新")?;
    let query=query.trim();
    if query.len()>256{return Err("搜索内容过长".into());}
    let show=|items:Vec<Item>,note:String|json!({"items":items.iter().map(Item::display).collect::<Vec<_>>(),"note":note});
    if !query.is_empty(){let (rows,note)=search(query).await?;return Ok(show(rows,note));}
    let cache=crate::paths::cache().join("market.json");
    let cached=fs::metadata(&cache).ok().filter(|m|m.len()<=LIMIT as u64)
        .and_then(|_|fs::read(&cache).ok()).and_then(|b|index(&b).ok());
    if !refresh && cache.metadata().and_then(|m|m.modified()).ok().and_then(|t|t.elapsed().ok())
        .is_some_and(|age|age.as_secs()<21600) {
        if let Some(items)=cached {return Ok(show(items,"本地缓存".into()));}
    }
    match discover().await {
        Ok((mut items,mut note))=>{
            include_installed(&mut items,&mut note).await?;
            if let Ok(data)=serde_json::to_vec(&items){
                let tmp=cache.with_extension("next");
                let _=fs::create_dir_all(cache.parent().unwrap()).and_then(|_|fs::write(&tmp,data))
                    .and_then(|_|fs::rename(tmp,cache));
            }
            Ok(show(items,note))
        }
        Err(e)=>cached.map(|items|show(items,format!("{e} · 显示缓存"))).ok_or(e)
    }
}

fn reserved(name:&str)->bool{
    let stem=name.split('.').next().unwrap().trim_end().to_ascii_uppercase();
    matches!(stem.as_str(),"CON"|"PRN"|"AUX"|"NUL") ||
        matches!(stem.as_bytes(),[b'C',b'O',b'M',b'0'..=b'9']|[b'L',b'P',b'T',b'0'..=b'9'])
}

fn unpack(bytes:Vec<u8>)->Result<Files,String>{
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_|"插件 ZIP 无效")?;
    if zip.len()>COPY_MAX_FILES {return Err("插件条目过多".into());}
    let mut files=Files::new();
    let mut names=HashSet::new();
    let mut left=COPY_MAX_BYTES;
    for i in 0..zip.len(){
        let f=zip.by_index(i).map_err(|_|"无法读取压缩条目")?;
        let name=std::str::from_utf8(f.name_raw()).map_err(|_|"文件名必须是 UTF-8")?.trim_end_matches('/').to_owned();
        if name.len()>512 || !names.insert(name.to_lowercase()) || name.split('/').any(|s|
            s.is_empty() || s=="." || s.ends_with(['.',' ']) || s.contains(['\\',':','\0']) ||
            matches!(s,".git"|"target"|"node_modules") ||
            reserved(s))
            || f.unix_mode().is_some_and(|mode| !matches!(mode&0o170000,0|0o100000|0o040000)) {
            return Err("插件压缩包存在危险路径、链接或重名条目".into());
        }
        if f.is_dir(){continue;}
        let mut data=Vec::new();
        f.take(left+1).read_to_end(&mut data).map_err(|_|"压缩包损坏")?;
        left=left.checked_sub(data.len() as u64).ok_or("解压体积超过 32 MB")?;
        files.insert(name,data);
    }
    if !files.contains_key("qgenie.sig") || !files.contains_key(MANIFEST){return Err("发布包缺少签名或根清单".into());}
    Ok(files)
}

struct Pending { repo:String, repository:u64, token:String, files:Files, at:Instant }
static PENDING:std::sync::Mutex<Option<Pending>>=std::sync::Mutex::new(None);

pub(crate) async fn package(name:String,id:String,version:String,confirm:Option<String>,busy:bool)->Result<Value,String>{
    static SINGLE:tokio::sync::Mutex<()>=tokio::sync::Mutex::const_new(());
    let _guard=SINGLE.try_lock().map_err(|_|"正在处理另一个插件")?;
    let name=repo(&name)?.to_string();
    let (repository,files)=if let Some(token)=&confirm {
        let mut guard=PENDING.lock().unwrap();
        if !guard.as_ref().is_some_and(|p| p.token==*token && p.repo==name && p.at.elapsed().as_secs()<300){
            return Err("安装确认已过期，请重新预览".into());
        }
        let p=guard.take().unwrap();
        (p.repository,p.files)
    } else {
        let info=lookup(&name).await?;
        let repository=info["id"].as_u64().ok_or("缺少仓库编号")?;
        let release=json_get(format!("{API}/repos/{name}/releases/latest"),LIMIT).await?;
        let raw_tag=release["tag_name"].as_str().unwrap_or("");
        let tag=raw_tag.strip_prefix('v').unwrap_or(raw_tag);
        if !version_ok(tag) || tag!=version || release["draft"]!=false || release["prerelease"]!=false ||
            !release["assets"].as_array().is_some_and(|a|a.iter().any(|v|v["name"]=="plugin.zip")){
            return Err("正式 Release 版本或安装包不匹配，请刷新市场".into());
        }
        let data=get(format!("https://github.com/{name}/releases/download/{raw_tag}/plugin.zip"),COPY_MAX_BYTES as usize).await?;
        let files=crate::bridge::async_runtime::spawn_blocking(move ||unpack(data)).await.map_err(|e|e.to_string())??;
        (repository,files)
    };
    let m=Manifest::parse(std::str::from_utf8(&files[MANIFEST]).map_err(|_|"清单编码错误")?)?;
    if m.id!=id || m.version!=version{return Err("签名包身份与市场条目不一致".into());}
    crate::bridge::async_runtime::spawn_blocking(move || {
        let result=install::install(&files,Path::new(""),Some(repository),confirm.clone(),busy)?;
        if confirm.is_none(){
            let token=result["token"].as_str().unwrap().to_owned();
            *PENDING.lock().unwrap()=Some(Pending{repo:name,repository,token,files,at:Instant::now()});
            crate::bridge::spawn(async {
                tokio::time::sleep(Duration::from_secs(300)).await;
                let mut p=PENDING.lock().unwrap();
                if p.as_ref().is_some_and(|x|x.at.elapsed().as_secs()>=300){*p=None;}
            });
        }
        Ok(result)
    }).await.map_err(|e|e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn archive(entries:&[(&str,&[u8])])->Vec<u8>{
        let mut w=zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name,bytes) in entries {
            w.start_file(*name,zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap().into_inner()
    }
    #[test]
    fn github_only_and_untrusted_metadata(){
        assert_eq!(repo("https://github.com/org/demo.git").unwrap(),"org/demo");
        for name in ["org/..","https://evil.test/a/b","a/b#other","a/%2e","a/b/c","a/b?x"] {
            assert!(repo(name).is_err());
        }
        let row=json!({"repo":"org/demo","repository":1,"stars":0,"updated":"","id":"example.plugin",
            "name":"Demo","version":"1","description":"","platforms":["unsupported"]});
        let result=index(json!([row]).to_string().as_bytes()).unwrap();
        assert!(result[0].display()["reason"].is_string());
        assert!(index(json!([row,row]).to_string().as_bytes()).is_err());
    }

    #[test]
    fn reject_unsafe_zip_before_writing(){
        for bad in ["../x","/abs","d/../../file","d\\file","x:ads","COM4.txt","aux","MANIFEST.json"]{
            assert!(unpack(archive(&[(MANIFEST,b"{}"),("qgenie.sig",b"{}"),(bad,b"x")])).is_err());
        }
        assert!(unpack(archive(&[(MANIFEST,b"{}")])).is_err());
    }

    #[test]
    fn signed_zip_binds_github_repository(){
        use ring::signature::{Ed25519KeyPair,KeyPair};
        use base64::{Engine,engine::general_purpose::STANDARD};
        use sha2::{Digest,Sha256};
        let key=Ed25519KeyPair::from_seed_unchecked(&[42;32]).unwrap();
        let m=br#"{"id":"org.example.market","version":"1","name":"Demo","surfaces":{"panel":{"entry":"ui.html"}}}"#;
        let mut h=Sha256::new();
        for (name,data) in [(MANIFEST,m.as_slice()),("ui.html",b"hello")]{
            h.update(name.as_bytes());h.update([0]);h.update(Sha256::digest(data));
        }
        let hash:String=h.finalize().iter().map(|v|format!("{v:02x}")).collect();
        let sig=key.sign(format!("qgenie-plugin-v1\n123\n{hash}").as_bytes());
        let proof=json!({"repository":123,"key":STANDARD.encode(key.public_key()),"signature":STANDARD.encode(sig)}).to_string();
        let mut files=unpack(archive(&[(MANIFEST,m),("ui.html",b"hello"),("qgenie.sig",proof.as_bytes())])).unwrap();
        let preview=|repo|install::install(&files,Path::new(""),Some(repo),None,false);
        assert!(preview(123).unwrap()["token"].is_string());
        assert!(preview(124).is_err());
        files.insert("ui.html".into(),vec![1]);
        assert!(install::install(&files,Path::new(""),Some(123),None,false).is_err());
    }
}
