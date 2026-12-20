//! Delegated browsing shares the main agent's device and web primitives, but
//! receives no arbitrary URLs, file targets, key presses or raw touch authority.
use super::*;
use crate::runner::click;

#[derive(Default)]
pub(super) struct Results {
    links: Vec<reqwest::Url>,
    failed: std::collections::HashSet<String>,
    outages: u8,
}

pub(super) fn query(s:&str) -> Result<&str,String> {
    let q=s.trim();
    let tight=q.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    if tight.is_empty() || tight.chars().filter(|c|c.is_numeric()).count()>=6 ||
        ["密码","验证码","身份证","手机号","邮箱","住址","私信","账号","password","token","secret"].iter().any(|w|tight.contains(w)) ||
        !(1..=48).contains(&q.chars().count()) ||
        !q.chars().all(|c| c.is_alphanumeric() || " -·".contains(c)) ||
        is_sensitive_node_label(q) || private_label(q) {
        return Err("只用简短公开主题词，禁止个人资料、长号码或链接".into());
    }
    Ok(q)
}

impl Results {
    fn number(&mut self,hits:Vec<crate::websearch::SearchHit>)->Result<String,String> {
        let mut rows=Vec::new();
        for hit in hits {
            let Ok(url)=crate::http::address(&hit.url) else {continue};
            let Some(host)=crate::http::public_host(&url) else {continue};
            rows.push(format!("#{} {} · {} — {}",self.links.len()+1,host,
                hit.title.chars().take(90).collect::<String>(),hit.snippet.chars().take(220).collect::<String>()));
            self.links.push(url);
            if rows.len()==5 {break;}
        }
        if rows.is_empty(){return Err("没有可阅读的公开结果".into());}
        Ok(rows.join("\n"))
    }

    pub fn run(&mut self, name:&str, args:&Value, timeout:u64, cancel:&AtomicBool) -> Result<String, WebIssue> {
        if timeout==0 || cancel.load(Ordering::Relaxed) { return Err(WebIssue::Stopped); }
        if name=="search" {
            self.links.clear();
            let q=query(args["query"].as_str().unwrap_or("")).map_err(|_|WebIssue::Query)?;
            let key=q.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            if self.failed.contains(&key) { return Err(WebIssue::Repeat); }
            if self.outages>=2 { return Err(WebIssue::Paused); }
            let result=crate::websearch::search(q,timeout.min(12),cancel)
                .map_err(|e|WebIssue::classify(&e))
                .and_then(|page|self.number(page.hits).map_err(|_|WebIssue::Empty));
            if let Err(issue)=&result {
                self.failed.insert(key);
                if matches!(issue, WebIssue::Network|WebIssue::Timeout|WebIssue::Limited|WebIssue::Paused) {
                    self.outages+=1;
                }
            } else {self.outages=0;}
            return result;
        }
        let id=args["result"].as_u64().and_then(|v|v.checked_sub(1)).ok_or(WebIssue::Index)?;
        let url=self.links.get(id as usize).ok_or(WebIssue::Index)?;
        let key=url.to_string();
        if self.failed.contains(&key) {return Err(WebIssue::Repeat);}
        let text=crate::http::public_page(url.clone(),Duration::from_secs(timeout.min(10)),cancel)
            .map_err(|e|WebIssue::classify(&e))
            .and_then(|page|crate::host::files::article(page).map_err(|_|WebIssue::Empty));
        if text.is_err(){self.failed.insert(key);}
        text.map(|t|t.chars().take(2400).collect())
    }
}

// Keep diagnostics free of query terms, URLs and upstream messages.
#[derive(Debug,PartialEq)]
pub(super) enum WebIssue { Query, Index, Empty, Network, Timeout, Limited, Repeat, Paused, Stopped, Other }
impl WebIssue {
    fn classify(e:&str)->Self {
        let has=|words:&[&str]|words.iter().any(|w|e.contains(w));
        if has(&["已取消"]){Self::Stopped}
        else if has(&["超时","时限"]){Self::Timeout}
        else if has(&["要求验证","验证码","人机","429","403","限流"]){Self::Limited}
        else if has(&["连接失败","域名解析","TLS","响应中断","DNS"]){Self::Network}
        else if has(&["未找到","没有匹配结果","没有可","无结果","未提取"]){Self::Empty}
        else if has(&["暂停请求"]){Self::Paused}
        else {Self::Other}
    }
    pub fn detail(&self)->(&'static str,&'static str) {
        match self {
            Self::Query=>("query","关键词不符合要求，仅用简短公开主题词，去掉链接、标点和个人信息"),
            Self::Index=>("index","结果编号失效，只能读取最近一次搜索返回的编号"),
            Self::Empty=>("empty","无可读结果，换用更短的主题词或其他公开来源"),
            Self::Network=>("network","网络连接失败，改用应用内公开内容"),
            Self::Timeout=>("timeout_web","网页请求超时，改用应用内公开内容"),
            Self::Limited=>("limited","站点限制访问，请换公开来源"),
            Self::Repeat=>("duplicate","本次已失败，未重复请求，请换来源或结束"),
            Self::Paused=>("paused_web","搜索通道暂不可用，请在应用内浏览或结束"),
            Self::Stopped=>("cancelled","请求已中止"),
            Self::Other=>("web_error","网页请求失败，请换来源"),
        }
    }
}

pub(super) fn search_field(n:&Value)->bool {
    if !(n["edt"]==true || n["editable"]==true) || n["pwd"]==true || n["password"]==true ||
        n["dis"]==true || n["disabled"]==true || n["enabled"]==false || n["chk"].is_boolean() ||
        ["t","text"].iter().any(|k|n[*k].as_str().is_some_and(|s| !s.trim().is_empty())) {return false;}
    let id=n["id"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("");
    let fields=[id,n["d"].as_str().unwrap_or(""),n["desc"].as_str().unwrap_or(""),n["hint"].as_str().unwrap_or("")];
    let meta=fields.join(" ").to_lowercase();
    if private_label(&meta) || is_sensitive_node_label(&meta) ||
        ["chat","message","password","account","user","contact","phone","email","reply","发送","聊天","留言","联系人","密码","邮箱","手机号","验证码","好友","群聊","用户"].iter().any(|w|meta.contains(w)) {return false;}
    let key=id.to_ascii_lowercase().replace(['_', '-'],"");
    matches!(key.as_str(),"search"|"searchsrctext"|"searchinput"|"searchbox"|"searchedit"|"searchedittext"|"searchview"|"etsearch"|"searchfield"|"searchtext"|"searchbar"|"searchkeyword"|"inputsearch"|"editsearch"|"searchquery"|"searchinputtext") ||
        fields[1..].iter().any(|s|matches!(s.trim().to_lowercase().as_str(),
            "搜索"|"搜索框"|"搜索栏"|"搜索内容"|"请输入关键词"|"搜索关键词"|"搜索视频"|"搜索文章"|"search"|"search field"|"search box"|"search bar"|"search here"))
}

pub(super) fn recheck<'a>(node:&CompactNode, fresh:&'a [CompactNode])->Option<&'a CompactNode>{
    let mut matches=fresh.iter().filter(|n| n.rect==node.rect && n.label==node.label &&
        ["t","d","text","desc"].iter().all(|k|n.raw[*k]==node.raw[*k]) && click::same_control(&node.raw,&n.raw));
    let hit=matches.next()?;
    matches.next().is_none().then_some(hit)
}

pub(super) fn target<'a>(nodes:&'a [CompactNode],args:&Value,size:Option<(u32,u32)>)->Option<&'a CompactNode>{
    if let Some(id)=args["node"].as_u64(){return nodes.iter().find(|n|n.idx as u64==id);}
    let (w,h)=size?;
    let scale=|v:&Value,dim:u32| v.as_u64().filter(|n|*n<=1000).map(|n|(n*dim as u64/1000) as i32);
    let x=scale(&args["x"],w)?;
    let y=scale(&args["y"],h)?;
    // Slight misses may snap only to a single isolated, labelled control.
    let pad=(w.min(h)/100).min(16) as i32;
    let mut hits=nodes.iter().filter(|n|{
        let [l,t,r,b]=n.rect;
        (n.clickable || n.blocked) && (l.saturating_sub(pad)..r.saturating_add(pad)).contains(&x)
            && (t.saturating_sub(pad)..b.saturating_add(pad)).contains(&y)
    });
    let node=hits.next()?;
    let [l,t,r,b]=node.rect;
    let inside=(l..r).contains(&x) && (t..b).contains(&y);
    (node.clickable && !node.blocked && hits.next().is_none() &&
        (inside || (!node.label.starts_with('#') && l>=0 && t>=0 && r<=w as i32 && b<=h as i32)))
        .then_some(node)
}

#[test]
fn issues_and_duplicate_search_never_reach_network() {
    let mut results=Results::default();
    let cancel=AtomicBool::new(false);
    results.failed.insert("public topic".into());
    assert_eq!(results.run("search",&json!({"query":"Public  Topic"}),10,&cancel),Err(WebIssue::Repeat));
    results.outages=2;
    assert_eq!(results.run("search",&json!({"query":"鲸鱼"}),10,&cancel),Err(WebIssue::Paused));
    assert_eq!(results.run("search",&json!({"query":"验证码"}),10,&cancel),Err(WebIssue::Query));
    assert_eq!(WebIssue::classify("搜索引擎要求验证"),WebIssue::Limited);
    assert_eq!(WebIssue::classify("网络请求超时"),WebIssue::Timeout);
    assert_eq!(WebIssue::classify("域名解析失败"),WebIssue::Network);
    assert_eq!(WebIssue::classify("未找到相关条目"),WebIssue::Empty);
}

#[test]
fn public_search_recognition_is_conservative() {
    assert!(search_field(&json!({"editable":true,"id":"demo:id/searchField"})));
    assert!(search_field(&json!({"edt":true,"d":"搜索栏"})));
    for bad in [json!({"pwd":true}),json!({"text":"旧关键词"}),json!({"enabled":false}),
        json!({"d":"私信"}),json!({"hint":"搜索联系人"}),json!({"chk":false})] {
        let mut n=json!({"edt":true,"id":"demo:id/search_field"});
        n.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
        assert!(!search_field(&n));
    }
}

#[test]
fn search_results_stay_local_and_expire_even_on_failed_search(){
    let mut results=Results::default();
    let hits=["https://localhost/x","https://example.org/news","http://example.org/y"].map(|url|
        crate::websearch::SearchHit{url:url.into(),title:"鲸鱼".into(),snippet:"公开科普".into()});
    let text=results.number(hits.to_vec()).unwrap();
    assert!(text.starts_with("#1 example.org"));
    assert_eq!(results.links.len(),1);
    let cancel=AtomicBool::new(false);
    assert!(results.run("search",&json!({"query":"1 2 3 4 5 6"}),2,&cancel).is_err());
    assert!(results.links.is_empty());
    assert!(results.run("fetch",&json!({"result":1}),2,&cancel).is_err());
}
