//! Labels stay on the original pixel grid. The clean screenshot remains the tap reference.
use super::*;
use image::{ImageFormat, Rgba, RgbaImage};
fn decode(bytes:&[u8])->Option<RgbaImage>{
    let (w,h)=png_size(bytes)?;
    if w==0 || h==0 || u64::from(w)*u64::from(h)>16_000_000 {return None;}
    image::load_from_memory_with_format(bytes,ImageFormat::Png).ok().map(|i|i.into_rgba8())
}
fn encode(img:&RgbaImage)->Option<Vec<u8>>{
    let mut out=std::io::Cursor::new(Vec::new());
    img.write_to(&mut out,ImageFormat::Png).ok()?;
    Some(out.into_inner())
}
// Captures live only in the current task. Keep thumbnails, never coordinate tickets.
#[derive(Default)]
pub(super) struct Board(std::collections::BTreeMap<String,RgbaImage>);
impl Board {
    pub fn validate(a:&serde_json::Value)->Result<(),String>{
        let valid=|s:&str|!s.trim().is_empty()&&s.chars().count()<=24&&!s.chars().any(char::is_control);
        if let Some(v)=a.get("save_as"){
            if !v.as_str().is_some_and(valid){return Err("截图名限 1–24 字".into());}
        }
        if let Some(v)=a.get("compare"){
            let names=serde_json::from_value::<Vec<String>>(v.clone()).map_err(|_|"compare 需要名称数组")?;
            if !(2..=6).contains(&names.len())||names.iter().any(|s|!valid(s))||
               names.iter().collect::<std::collections::HashSet<_>>().len()!=names.len()||
               ["image","grid","crop","marks","from","save_as"].iter().any(|k|a.get(k).is_some()){
                return Err("compare 单独使用，提供 2–6 个不同的已存截图名".into());
            }
        }
        Ok(())
    }
    pub fn save(&mut self,name:&str,raw:&[u8])->Result<(),String>{
        if self.0.len()>=8&&!self.0.contains_key(name){return Err("本任务最多暂存八张图，同名可替换".into());}
        let img=decode(raw).ok_or("截图不可解码")?;
        let thumb=image::DynamicImage::ImageRgba8(img).thumbnail(640,960).into_rgba8();
        self.0.insert(name.to_owned(),thumb);
        Ok(())
    }
    pub fn sheet(&self,v:&serde_json::Value)->Result<(Vec<u8>,String),String>{
        Self::validate(&serde_json::json!({"compare":v}))?;
        let names:Vec<String>=serde_json::from_value(v.clone()).map_err(|_|"对照列表无效")?;
        let cols=if names.len()==4||names.len()==2{2}else{3};
        let mut sheet=RgbaImage::from_pixel(cols*480,(names.len() as u32).div_ceil(cols)*792,Rgba([28,31,36,255]));
        for (i,name) in names.iter().enumerate(){
            let im=self.0.get(name).ok_or_else(||format!("截图「{name}」不存在，当前有 {:?}",self.0.keys()))?;
            let thumb=image::DynamicImage::ImageRgba8(im.clone()).thumbnail(464,744);
            let x=i as u32%cols*480+(480-thumb.width())/2;
            let y=i as u32/cols*792;
            label(&mut sheet,&(i+1).to_string(),x,y+4,4);
            image::imageops::overlay(&mut sheet,&thumb,x.into(),(y+38).into());
        }
        Ok((encode(&sheet).ok_or("对照图编码失败")?,format!("按行从左到右的历史截图 {:?}。仅供对照，操作前重新读屏。",names)))
    }
}
#[test]
fn task_board_isolated(){
    let mut b=Board::default();
    let img=encode(&RgbaImage::from_pixel(20,40,Rgba([90;4]))).unwrap();
    for n in ["首页","详情"]{b.save(n,&img).unwrap();}
    let names=serde_json::json!(["首页","详情"]);
    assert!(Board::default().sheet(&names).is_err());
    assert_eq!(png_size(&b.sheet(&names).unwrap().0),Some((960,792)));
    assert!(b.sheet(&serde_json::json!(["首页","首页"])).is_err());
}
pub fn assist(raw:Vec<u8>,a:&serde_json::Value,out:&mut String)->Vec<u8>{
    if a["grid"]!=true && a.get("crop").is_none(){return raw;}
    let Some(mut img)=decode(&raw) else{return raw};
    let (w,h)=img.dimensions();
    let mut hint=String::new();
    if a["grid"]==true {
        let step=if w.max(h)>2400 {200}else{100};
        for x in (0..w).step_by(step){
            for y in (0..h).step_by(2){img.put_pixel(x,y,Rgba([60,152,228,255]));}
        }
        for y in (0..h).step_by(step){
            for x in (0..w).step_by(2){img.put_pixel(x,y,Rgba([60,152,228,255]));}
        }
        for x in (0..w.saturating_sub(48)).step_by(step){
            for y in (0..h.saturating_sub(36)).step_by(step){
                if x==0||y==0||a.get("crop").is_some(){
                    if y==0 || x>0 {label(&mut img,&x.to_string(),x+2,y+2,2);}
                    if y>0 {label(&mut img,&y.to_string(),x+2,y+18,2);}
                }
            }
        }
        hint.push_str(&format!("\n蓝色网格间距 {step} 原图像素。"));
    }
    if let Some(c)=a.get("crop"){
        let Ok([x,y,cw,ch])=serde_json::from_value::<[u32;4]>(c.clone()) else{out.push_str(" 裁剪参数错误，返回原图。");return raw};
        if cw==0||ch==0||cw>w||ch>h||x>w-cw||y>h-ch {out.push_str(" 裁剪越界，返回原图。");return raw;}
        img=image::imageops::crop_imm(&img,x,y,cw,ch).to_image();
        let scale=if cw.max(ch)<=1024{2}else{1};
        if scale==2 {img=image::imageops::resize(&img,cw*2,ch*2,image::imageops::FilterType::Nearest);}
        hint.push_str(&format!("\n局部图原点 ({x},{y})，放大 {scale} 倍。坐标需除以倍率再加上原点。"));
    }
    if let Some(result)=encode(&img){out.push_str(&hint);result}else{raw}
}

pub fn difference(before:&[u8],after:&[u8],path:[i64;4],picture:bool)->Option<(u32,Option<Vec<u8>>,bool)>{
    let a=decode(before)?;
    let b=decode(after)?;
    let (w,h)=a.dimensions();
    if b.dimensions()!=(w,h){return None;}
    let [x,y,u,v]=path;
    let pad=(w.min(h)/8).clamp(48,128);
    let left=(x.min(u) as u32).saturating_sub(pad);
    let top=(y.min(v) as u32).saturating_sub(pad);
    let right=w.min((x.max(u) as u32).saturating_add(pad));
    let bottom=h.min((y.max(v) as u32).saturating_add(pad));
    if left>=right||top>=bottom{return None;}
    let percent=|l,r,t,d|{
        let (mut count,mut changed)=(0u32,0u32);
        for y in (t..d).step_by(4){
            for x in (l..r).step_by(4){
                count+=1;
                if (0..3).any(|i|a[(x,y)][i].abs_diff(b[(x,y)][i])>24){changed+=1;}
            }
        }
        (100*changed+count/2)/count.max(1)
    };
    let ratio=percent(left,right,top,bottom);
    let lower=percent(w/6,w-w/6,h*2/3,h-h/12);
    let hint=(2..=35).contains(&lower) && ratio<2 && bottom<h*2/3;
    let image=picture.then(||{
        let rect=if hint{(w/8,h*2/3,w-w/8*2,h-h*2/3)}else{(left,top,right-left,bottom-top)};
        let mut clip=image::imageops::crop_imm(&b,rect.0,rect.1,rect.2,rect.3).to_image();
        let edge=clip.width().max(clip.height());
        if edge>768 {
            clip=image::imageops::thumbnail(&clip,(clip.width()*768/edge).max(1),(clip.height()*768/edge).max(1));
        }
        encode(&clip)
    }).flatten();
    Some((ratio,image,hint))
}

const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 2, 2, 2],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];
fn label(img: &mut RgbaImage, id: &str, x: u32, y: u32, k: u32) {
    let w = (id.len() as u32 * 4 + 2) * k;
    for j in 0..8 * k {
        for i in 0..w {
            let edge = i == 0 || j == 0 || i == w - 1 || j == 8 * k - 1;
            img.put_pixel(
                x + i,
                y + j,
                if edge {
                    Rgba([218, 255, 244, 255])
                } else {
                    Rgba([0, 83, 76, 255])
                },
            );
        }
    }
    for (pos, d) in id.bytes().enumerate() {
        for (row, bits) in DIGITS[(d - b'0') as usize].iter().enumerate() {
            for col in 0..3 {
                if bits & (4 >> col) != 0 {
                    for i in 0..k {
                        for j in 0..k {
                            img.put_pixel(
                                x + (1 + pos as u32 * 4 + col) * k + i,
                                y + (1 + row as u32) * k + k / 2 + j,
                                Rgba([255; 4]),
                            );
                        }
                    }
                }
            }
        }
    }
}
pub fn draw(raw: &[u8], sc: &Screen, items: &[ScreenItem]) -> Option<(Vec<u8>, usize)> {
    let (w, h) = png_size(raw)?;
    if w as u64 * h as u64 > 16_000_000 {
        return None;
    }
    let k = (w.min(h) / 320).clamp(2, 5);
    let mut img = image::load_from_memory_with_format(raw, ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let mut used = vec![];
    for it in items {
        let n = &sc.nodes[it.ix];
        if it.password || n["dis"] == true || (it.role == "文本" && n["long"] != true) {
            continue;
        }
        let Some((l, t, r, b)) = click::raw_bounds(n) else {
            continue;
        };
        if l < 0 || t < 0 || r > w as i64 || b > h as i64 {
            continue;
        }
        let id = it.id.to_string();
        let dx = ((id.len() as u32 * 4 + 2) * k) as i64;
        let dy = (8 * k) as i64;
        for (x, y) in [
            (l, t - dy),
            (r - dx, t - dy),
            (l, t),
            (r - dx, t),
            (l, b - dy),
            (l, b),
        ] {
            if x < 0
                || y < 0
                || x + dx > w as i64
                || y + dy > h as i64
                || used
                    .iter()
                    .any(|&(a, c, d, e)| x < d && y < e && x + dx > a && y + dy > c)
            {
                continue;
            }
            label(&mut img, &id, x as u32, y as u32, k);
            used.push((x, y, x + dx, y + dy));
            break;
        }
        if used.len() >= 60 {
            break;
        }
    }
    if used.is_empty() {
        return None;
    }
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok()?;
    Some((out.into_inner(), used.len()))
}
#[test]
fn local_changes_and_visual_aids(){
    let mut img=RgbaImage::from_pixel(360,640,Rgba([0,0,0,255]));
    let raw=encode(&img).unwrap();
    let path=[64,64,110,90];
    assert_eq!(difference(&raw,&raw,path,false),Some((0,None,false)));
    for x in 120..240{for y in 480..510{img.put_pixel(x,y,Rgba([220;4]));}}
    let low=encode(&img).unwrap();
    assert_eq!(difference(&raw,&low,path,false),Some((0,None,true)));
    for x in 55..100{for y in 50..85{img.put_pixel(x,y,Rgba([200;4]));}}
    let (ratio,png,hint)=difference(&raw,&encode(&img).unwrap(),path,true).unwrap();
    assert!(ratio>0&&png.is_some()&&!hint);
    let mut out=String::new();
    let slice=assist(raw.clone(),&serde_json::json!({"grid":true,"crop":[20,40,160,220]}),&mut out);
    assert_eq!(png_size(&slice),Some((320,440)));
    assert!(out.contains("(20,40)"));
    assert_eq!(assist(raw.clone(),&serde_json::json!({"crop":[4294967295u32,0,40,60]}),&mut out),raw);
}
#[test]
fn labels_keep_original_grid_and_skip_passwords() {
    let mut buf = std::io::Cursor::new(Vec::new());
    RgbaImage::new(320, 240)
        .write_to(&mut buf, ImageFormat::Png)
        .unwrap();
    let sc = Screen {
        seq: 1,
        epoch: 0,
        cache_age_ms: None, truncated: false,
        stale: false,
        nodes: vec![
            serde_json::json!({"clk":true,"b":[2,30,100,90]}),
            serde_json::json!({"pwd":true,"edt":true,"b":[40,140,160,200]}),
        ],
    };
    let (img, n) = draw(buf.get_ref(), &sc, &format_screen(&sc.nodes).items).unwrap();
    assert_eq!(n, 1);
    assert_ne!(&img, buf.get_ref());
    assert_eq!(png_size(&img), Some((320, 240)));
}
