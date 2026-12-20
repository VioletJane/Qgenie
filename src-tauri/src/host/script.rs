//! Per-invocation copies, no inherited secrets, no direct path to project mounts.
use super::*;
use serde_json::Value;
use std::fs;
pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn create() -> Result<Self,String> {
        let root = crate::paths::agent().join(format!("script-{}",crate::store::new_turn_id()));
        fs::create_dir(&root).map_err(|e|e.to_string())?;
        Ok(Self(root))
    }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn paths<'a>(options:&'a Value, key:&str)->Result<Vec<&'a str>,String>{
    let Some(value)=options.get(key) else {return Ok(vec![])};
    value.as_array().filter(|a|a.len()<=16).ok_or("每次最多 16 个输入或输出文件")?
        .iter().map(|v|v.as_str().filter(|p|!p.is_empty() && p.len()<=180
            && !p.starts_with('-') && !crate::providers::private_path(Path::new(p)))
            .ok_or_else(||"需要普通工作区文件名".into())).collect()
}

pub(super) fn execute(program:&Path, args:&[String], options:&Value, timeout:u64, cancel:&AtomicBool)->Result<String,String>{
    let work = work_dir()?;
    let mut inputs = paths(options,"inputs")?;
    let outputs = paths(options,"outputs")?;
    let temp = Temp::create()?;
    let root = &temp.0;
    let generated;
    let args = if let Some(source) = options["script"].as_str() {
        let file = format!("main-{}.cjs",crate::store::new_turn_id());
        fs::write(root.join(&file),source).map_err(|e|e.to_string())?;
        generated = [file];
        &generated[..]
    } else {
        match args {
            [flag] if matches!(flag.as_str(),"-v"|"--version") => (),
            [flag,_] if flag=="-e" => (),
            [file,..] if !file.starts_with('-') && [".js",".cjs",".mjs"].iter().any(|ext|file.ends_with(ext)) => {
                if crate::providers::private_path(Path::new(file)) {return Err("脚本必须来自普通工作区".into());}
                if !inputs.contains(&file.as_str()) {inputs.push(file);}
            }
            _=>return Err("请使用 node 文件.js 或 node -e，或传 language 和 script".into())
        }
        args
    };
    let mut budget=64*1024*1024u64;
    let size = |file:&Path, left:&mut u64|->Result<(),String>{
        let info=fs::metadata(file).map_err(|e|e.to_string())?;
        if !info.is_file() || info.len()>32*1024*1024 || info.len()>*left {return Err("文件限 32 MiB，单次合计限 64 MiB".into());}
        *left-=info.len();
        Ok(())
    };
    for name in inputs {
        let src=files::checked(&work,name)?;
        size(&src,&mut budget).map_err(|e|format!("输入 {name}：{e}"))?;
        let dst=files::checked(&root,name)?;
        fs::create_dir_all(dst.parent().unwrap()).and_then(|_|fs::copy(src,dst)).map_err(|e|e.to_string())?;
    }
    for name in &outputs {
        if files::checked(&work,name)?.try_exists().map_err(|e|e.to_string())? {return Err(format!("输出 {name} 已存在，请换名"));}
        fs::create_dir_all(files::checked(&root,name)?.parent().unwrap()).map_err(|e|e.to_string())?;
    }
    let preload = format!("guard-{}.cjs",crate::store::new_turn_id());
    fs::write(root.join(&preload),include_bytes!("offline.cjs")).map_err(|e|e.to_string())?;
    let mut cmd=background(program);
    cmd.env_clear();
    // Windows crypto initialization needs the OS directory even with an empty user environment.
    if let Some(system) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot",&system).env("WINDIR",system);
    }
    cmd.current_dir(&root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .args(["--permission","--max-old-space-size=192"])
        .arg(format!("--allow-fs-read={}",root.display()))
        .arg(format!("--allow-fs-write={}",root.display()))
        .arg(format!("--require=./{preload}")).args(args);
    let mut result = execute_command(cmd,"node",Duration::from_secs(timeout.clamp(1,120)),cancel)?;
    let mut published=vec![];
    let publish=(|| -> Result<(),String>{
        let mut remaining=64*1024*1024;
        for name in outputs {
            if cancel.load(Ordering::Relaxed) {return Err("命令被取消".into());}
            let src=files::checked(&root,name)?;
            size(&src,&mut remaining).map_err(|e|format!("输出 {name}：{e}"))?;
            let dst=files::checked(&work,name)?;
            fs::create_dir_all(dst.parent().unwrap()).map_err(|e|e.to_string())?;
            let mut out=fs::File::create_new(&dst).map_err(|e|e.to_string())?;
            published.push(dst);
            let mut input=fs::File::open(src).map_err(|e|e.to_string())?;
            std::io::copy(&mut input,&mut out).map_err(|e|e.to_string())?;
            result.push_str(&format!("\n输出文件 {name}"));
        }
        Ok(())
    })();
    if let Err(e)=publish {
        for f in published {let _=fs::remove_file(f);}
        return Err(e);
    }
    Ok(result)
}

#[test]
fn node_outputs_are_explicit_and_private(){
    let cancel=AtomicBool::new(false);
    let name=format!("tone-{}.wav",crate::store::new_turn_id());
    let node=installed("node").unwrap();
    let op=|code:&str, opts:Value|execute(&node,&["-e".into(),code.into()],&opts,10,&cancel);
    let opts=serde_json::json!({"outputs":[name]});
    let code=format!("require('fs').writeFileSync('{name}',Buffer.from('RIFF'))");
    op(&code,opts.clone()).unwrap();
    let path=work_dir().unwrap().join(&name);
    assert_eq!(fs::read(&path).unwrap(),b"RIFF");
    assert!(op(&code,opts).is_err());
    assert!(op("require('fs').readFileSync(process.argv[0])",Value::Null).unwrap_err().contains("ERR_ACCESS_DENIED"));
    assert!(op("require('child_process').execSync('node -v')",Value::Null).unwrap_err().contains("ERR_ACCESS_DENIED"));
    assert!(op("require('node:https')",Value::Null).is_err());
    assert!(op("process.exit(0)",serde_json::json!({"outputs":["@android/x"]})).is_err());
    fs::remove_file(path).unwrap();
}
