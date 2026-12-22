//! Only public release assets. No credentials are sent.
use crate::http;
use std::time::Duration;

pub(crate) fn repo(input:&str)->Result<&str,String>{
    let name=input.trim().trim_start_matches("https://github.com/").trim_end_matches('/').trim_end_matches(".git");
    let valid=|s:&str| !s.is_empty() && s.len()<=100 && !matches!(s,"."|"..")
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || b"-._".contains(&b));
    name.split_once('/').filter(|(a,b)|valid(a)&&valid(b)).map(|_|name)
        .ok_or_else(||"请输入 GitHub 仓库地址或 作者/仓库名".into())
}

pub(crate) async fn get(url:String,limit:usize)->Result<Vec<u8>,String>{
    let mut response=http::component_client(http::web_route(),true)?.get(url)
        .header("User-Agent","Qgenie").timeout(Duration::from_secs(if limit>4*1024*1024 {90}else{12}))
        .send().await.map_err(|_|"无法连接 GitHub，请检查网络或代理")?;
    match response.status().as_u16(){
        200=>(),
        403|429=>return Err("GitHub 暂时限制访问，请稍后重试".into()),
        404=>return Err("未找到公开仓库、正式版本或所需文件".into()),
        n=>return Err(format!("GitHub 请求失败（{n}）")),
    }
    let mut data=Vec::new();
    while let Some(part)=response.chunk().await.map_err(|_|"GitHub 下载中断")?{
        if data.len()+part.len()>limit {return Err("GitHub 文件过大".into());}
        data.extend_from_slice(&part);
    }
    Ok(data)
}
