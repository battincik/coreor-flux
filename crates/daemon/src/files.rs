//! Capability-scoped reads. All path components are opened without following symlinks.
use super::{App,ApiResult,ErrCode,authorize,invalid,internal,audit_event};
use rusqlite::{Connection,OptionalExtension,params};
use std::io::Read;
use axum::{extract::{State,Query},http::{HeaderMap,StatusCode,header},response::{IntoResponse,Response},body::Body,Json};
use cap_std::{fs::{Dir,OpenOptions},ambient_authority};
use cap_fs_ext::{DirExt,OpenOptionsFollowExt,OpenOptionsSyncExt,FollowSymlinks};
use serde::Deserialize;
use serde_json::{Value,json};
use std::path::Path;
use tokio::io::{AsyncReadExt,AsyncSeekExt};
use tokio_util::io::ReaderStream;

fn parts(path:&str)->anyhow::Result<Vec<&str>>{
    if path.is_empty(){return Ok(vec![])}
    anyhow::ensure!(path.len()<=4096&&!path.contains('\\')&&!path.contains(':')&&!path.chars().any(char::is_control),"invalid path");
    let p:Vec<_>=path.split('/').collect();
    anyhow::ensure!(p.len()<=64&&p.iter().all(|s|!s.is_empty()&&*s!="."&&*s!=".."),"invalid component");
    Ok(p)
}
fn root(app:&App,user:&super::accounts::User)->anyhow::Result<Dir>{
    let base=Dir::open_ambient_dir(&app.0.root,ambient_authority())?;
    if user.role=="admin"{return Ok(base)}
    let name=format!("user-{}",user.id);
    match base.open_dir_nofollow(&name){Ok(d)=>Ok(d),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{match base.create_dir(&name){Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.into())};Ok(base.open_dir_nofollow(&name)?)},Err(e)=>Err(e.into())}
}
fn walk(mut dir:Dir,parts:&[&str])->anyhow::Result<Dir>{for p in parts{dir=dir.open_dir_nofollow(p)?;}Ok(dir)}
fn open_file(dir:Dir,path:&str)->anyhow::Result<std::fs::File>{
    let p=parts(path)?;let(name,parents)=p.split_last().ok_or_else(||anyhow::anyhow!("empty file path"))?;
    let dir=walk(dir,parents)?;
    anyhow::ensure!(dir.symlink_metadata(name)?.is_file(),"not a regular file");
    let mut opts=OpenOptions::new();opts.read(true).follow(FollowSymlinks::No).nonblock(true);
    let file=dir.open_with(name,&opts)?;
    anyhow::ensure!(file.metadata()?.is_file(),"not a regular file");Ok(file.into_std())
}
#[derive(Deserialize)]pub struct FileQuery{#[serde(default)]path:String,#[serde(default)]inline:bool,#[serde(default)]subtitle:bool,#[serde(default)]transcode:bool,quality:Option<String>}
pub async fn list(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    let result=tokio::task::spawn_blocking(move||->anyhow::Result<Value>{
        let dir=walk(root(&app,&u)?,&parts(&q.path)?)?;let mut rows=Vec::new();let mut truncated=false;
        for (i,e) in dir.entries()?.enumerate(){
            if i>=5000{truncated=true;break}
            let e=e?;let ty=e.file_type()?;if !ty.is_file()&&!ty.is_dir(){continue}
            let Some(name)=e.file_name().to_str().map(str::to_owned)else{continue};
            if parts(&name).is_err(){continue}
            rows.push(json!({"name":name,"directory":ty.is_dir(),"size":if ty.is_file(){Some(e.metadata()?.len())}else{None}}));
        }
        rows.sort_by(|a,b|b["directory"].as_bool().cmp(&a["directory"].as_bool()).then(a["name"].as_str().cmp(&b["name"].as_str())));
        Ok(json!({"path":q.path,"entries":rows,"truncated":truncated}))
    }).await.map_err(internal)?.map_err(invalid)?;
    Ok(Json(result))
}
// Bounded, capability-scoped traversal: report logical file sizes, never follow links.
fn scan(dir:Dir,depth:usize,visited:&mut usize,bytes:&mut u64,files:&mut u64,folders:&mut u64,truncated:&mut bool)->anyhow::Result<()>{
    for entry in dir.entries()?{
        if *visited>=20000{*truncated=true;return Ok(())}
        *visited+=1;
        let entry=entry?;
        let ty=entry.file_type()?;
        let name=entry.file_name();
        if ty.is_file(){*files+=1;*bytes=bytes.saturating_add(entry.metadata()?.len());}
        else if ty.is_dir(){
            *folders+=1;
            if depth>=32{*truncated=true;continue}
            scan(dir.open_dir_nofollow(&name)?,depth+1,visited,bytes,files,folders,truncated)?;
        }
    }
    Ok(())
}
pub async fn usage(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    // Share the existing mutation gate to bound concurrent scans and copies.
    let _guard=app.0.mutations.try_lock().map_err(|_|ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))?;
    let app=app.clone();
    let result=tokio::task::spawn_blocking(move||->anyhow::Result<Value>{
        let dir=walk(root(&app,&u)?,&parts(&q.path)?)?;
        let(mut visited,mut bytes,mut files,mut folders,mut truncated)=(0,0,0,0,false);
        scan(dir,0,&mut visited,&mut bytes,&mut files,&mut folders,&mut truncated)?;
        Ok(json!({"path":q.path,"bytes":bytes,"files":files,"folders":folders,"truncated":truncated}))
    }).await.map_err(internal)?.map_err(invalid)?;
    Ok(Json(result))
}
#[derive(Deserialize)]pub struct Mkdir{path:String}
pub async fn mkdir(State(app):State<App>,h:HeaderMap,Json(q):Json<Mkdir>)->ApiResult<StatusCode>{
    let u=authorize(&app,&h)?;if u.role=="viewer"{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    tokio::task::spawn_blocking(move||->anyhow::Result<()>{let p=parts(&q.path)?;let(name,parents)=p.split_last().ok_or_else(||anyhow::anyhow!("empty directory"))?;walk(root(&app,&u)?,parents)?.create_dir(name)?;Ok(())}).await.map_err(internal)?.map_err(invalid)?;
    Ok(StatusCode::NO_CONTENT)
}
fn range(raw:Option<&str>,size:u64)->Option<(u64,u64,bool)>{
    if raw.is_none(){return Some((0,size,false))}
    let r=raw?.strip_prefix("bytes=")?;if size==0||r.contains(','){return None}
    let(a,b)=r.split_once('-')?;
    let(start,end)=if a.is_empty(){let n=b.parse::<u64>().ok()?;if n==0{return None}(size.saturating_sub(n),size-1)}else{let start=a.parse::<u64>().ok()?;let end=if b.is_empty(){size-1}else{b.parse::<u64>().ok()?.min(size-1)};(start,end)};
    if start>=size||end<start{return None}Some((start,end-start+1,true))
}
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS media_positions(user_id INTEGER NOT NULL REFERENCES users(id),path TEXT NOT NULL,seconds INTEGER NOT NULL,updated INTEGER NOT NULL DEFAULT(unixepoch()),PRIMARY KEY(user_id,path));")
}
fn overlaps(a:&std::path::Path,b:&std::path::Path)->bool{
    #[cfg(windows)]{let x=std::path::PathBuf::from(a.to_string_lossy().to_lowercase());let y=std::path::PathBuf::from(b.to_string_lossy().to_lowercase());return x.starts_with(&y)||y.starts_with(&x)}
    #[cfg(not(windows))]{a.starts_with(b)||b.starts_with(a)}
}
fn protected_path(app:&App,u:&super::accounts::User,path:&str)->anyhow::Result<std::path::PathBuf>{
    let p=parts(path)?;anyhow::ensure!(!p.is_empty(),"cannot modify root");
    if u.role=="admin"{anyhow::ensure!(!(p.len()==1&&p[0].starts_with("user-")&&p[0][5..].bytes().all(|b|b.is_ascii_digit())),"protected user root");}
    let base=if u.role=="admin"{app.0.root.clone()}else{app.0.root.join(format!("user-{}",u.id))};
    Ok(base.join(p.join("/")))
}
struct CopyBudget{bytes:u64,entries:usize}
fn copy_entry(src:&Dir,name:&str,dest:&Dir,new:&str,depth:usize,budget:&mut CopyBudget)->anyhow::Result<()>{
    anyhow::ensure!(depth<=32&&budget.entries<2000,"copy traversal limit");
    budget.entries+=1;
    let meta=src.symlink_metadata(name)?;
    if meta.is_file(){
        let mut opts=OpenOptions::new();opts.read(true).follow(FollowSymlinks::No).nonblock(true);
        let input=src.open_with(name,&opts)?;
        let meta=input.metadata()?;anyhow::ensure!(meta.is_file(),"not a regular file");
        let size=meta.len();anyhow::ensure!(size<=budget.bytes,"copy exceeds 1 GiB limit");
        budget.bytes-=size;
        let mut opts=OpenOptions::new();opts.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut output=dest.open_with(new,&opts)?;
        let result=(||->anyhow::Result<()>{
            let copied=std::io::copy(&mut input.take(size+1),&mut output)?;
            anyhow::ensure!(copied==size,"source changed during copy");
            output.sync_all()?;Ok(())
        })();
        drop(output);
        if let Err(e)=result{let _=dest.remove_file(new);return Err(e)}
    }else if meta.is_dir(){
        let source=src.open_dir_nofollow(name)?;
        dest.create_dir(new)?;
        let result=(||->anyhow::Result<()>{
            let target=dest.open_dir_nofollow(new)?;
            for entry in source.entries()?{
                let entry=entry?;
                let name=entry.file_name();let name=name.to_str().ok_or_else(||anyhow::anyhow!("non-UTF8 filename"))?;
                anyhow::ensure!(parts(name)?.len()==1,"invalid filename");
                copy_entry(&source,name,&target,name,depth+1,budget)?;
            }
            Ok(())
        })();
        if let Err(e)=result{let _=dest.remove_dir_all(new);return Err(e)}
    }else{anyhow::bail!("unsupported source entry")}
    Ok(())
}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]pub struct Mutate{path:String,action:String,new_name:Option<String>}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]pub struct Batch{operations:Vec<Mutate>}
pub async fn batch(State(app):State<App>,h:HeaderMap,Json(b):Json<Batch>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    if u.role=="viewer"{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    if b.operations.is_empty()||b.operations.len()>20{return Err(invalid(()))}
    // Sequential, independent outcomes; not a transaction. Never retry automatically.
    let mut results=Vec::with_capacity(b.operations.len());
    for operation in b.operations{
        let path=operation.path.clone();
        let status=match mutate(State(app.clone()),h.clone(),Json(operation)).await{Ok(code)=>code,Err(e)=>e.0};
        results.push(json!({"path":path,"status":status.as_u16(),"ok":status.is_success()}));
        if status==StatusCode::UNAUTHORIZED||status==StatusCode::FORBIDDEN{break}
    }
    Ok(Json(json!({"results":results})))
}
pub async fn mutate(State(app):State<App>,h:HeaderMap,Json(b):Json<Mutate>)->ApiResult<StatusCode>{
    let u=authorize(&app,&h)?;if u.role=="viewer"{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    let _guard=app.0.mutations.lock().await;
    let source=protected_path(&app,&u,&b.path).map_err(invalid)?;
    let target=if b.action=="rename"{let name=b.new_name.as_deref().ok_or_else(||invalid(()))?;if parts(name).map_err(invalid)?.len()!=1{return Err(invalid(()))}let mut path=b.path.split('/').collect::<Vec<_>>();path.pop();path.push(name);Some(protected_path(&app,&u,&path.join("/")).map_err(invalid)?)}else if matches!(b.action.as_str(),"move"|"copy"){let path=b.new_name.as_deref().ok_or_else(||invalid(()))?;let target=protected_path(&app,&u,path).map_err(invalid)?;if overlaps(&source,&target){return Err(invalid(()))}Some(target)}else if b.action=="delete"&&b.new_name.is_none(){None}else{return Err(invalid(()))};
    // Conservative: never move/delete a torrent's configured directory, its contents or an ancestor.
    if let Some(engine)=app.0.engine.lock().await.clone(){for t in engine.list(){let folder=t.folder;
        if overlaps(&source,&folder)||target.as_ref().is_some_and(|p|overlaps(p,&folder)){return Err(ErrCode(StatusCode::CONFLICT,"file_in_use"))}
    }}
    let actor=u.id;let app2=app.clone();let event=match b.action.as_str(){"copy"=>"file_copied","move"=>"file_moved","rename"=>"file_renamed",_=>"file_deleted"};
    tokio::task::spawn_blocking(move||->anyhow::Result<()>{
        let p=parts(&b.path)?;let(name,parents)=p.split_last().ok_or_else(||anyhow::anyhow!("empty source"))?;let dir=walk(root(&app2,&u)?,parents)?;
        let meta=dir.symlink_metadata(name)?;anyhow::ensure!(meta.is_file()||meta.is_dir(),"not regular file or directory");
        if matches!(b.action.as_str(),"move"|"copy"){
            let target=b.new_name.as_deref().ok_or_else(||anyhow::anyhow!("missing target"))?;
            let p=parts(target)?;let (new,parents)=p.split_last().ok_or_else(||anyhow::anyhow!("empty target"))?;
            let dest=walk(root(&app2,&u)?,parents)?;
            anyhow::ensure!(matches!(dest.symlink_metadata(new),Err(e) if e.kind()==std::io::ErrorKind::NotFound),"destination exists");
            if b.action=="copy"{
                let mut budget=CopyBudget{bytes:1024*1024*1024,entries:0};
                copy_entry(&dir,name,&dest,new,0,&mut budget)?;
            }else{dir.rename(name,&dest,new)?;}
        }else if let Some(new)=b.new_name{
            anyhow::ensure!(matches!(dir.symlink_metadata(&new),Err(e) if e.kind()==std::io::ErrorKind::NotFound),"destination exists");
            dir.rename(name,&dir,&new)?;
        }else if meta.is_file(){dir.remove_file(name)?;}else{dir.remove_dir(name)?;} // non-recursive only
        Ok(())
    }).await.map_err(internal)?.map_err(invalid)?;
    audit_event(&app,Some(actor),event);Ok(StatusCode::NO_CONTENT)
}
fn media_scan(dir:Dir,prefix:&str,depth:usize,visited:&mut usize,items:&mut Vec<Value>,truncated:&mut bool)->anyhow::Result<()>{
    for entry in dir.entries()?{
        if *visited>=20000||items.len()>=1000{*truncated=true;return Ok(())}
        *visited+=1;
        let entry=entry?;let ty=entry.file_type()?;
        let Some(name)=entry.file_name().to_str().map(str::to_owned)else{continue};
        let path=if prefix.is_empty(){name.clone()}else{format!("{prefix}/{name}")};
        if parts(&path).is_err(){continue}
        if ty.is_dir(){
            if depth>=32{*truncated=true;continue}
            media_scan(dir.open_dir_nofollow(&name)?,&path,depth+1,visited,items,truncated)?;
        }else if ty.is_file(){
            let kind=if let Some(m)=mime(&path){m.split('/').next().unwrap_or("")}
                else if matches!(Path::new(&path).extension().and_then(|v|v.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),"mkv"|"avi"|"ts"){"transcode"}else{continue};
            items.push(json!({"path":path,"kind":kind,"size":entry.metadata()?.len()}));
        }
    }
    Ok(())
}
pub async fn library(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    let _guard=app.0.mutations.try_lock().map_err(|_|ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))?;
    let app=app.clone();
    let result=tokio::task::spawn_blocking(move||->anyhow::Result<Value>{
        let dir=walk(root(&app,&u)?,&parts(&q.path)?)?;
        let(mut visited,mut items,mut truncated)=(0,Vec::new(),false);
        media_scan(dir,&q.path,0,&mut visited,&mut items,&mut truncated)?;
        items.sort_by(|a,b|a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(json!({"items":items,"truncated":truncated}))
    }).await.map_err(internal)?.map_err(invalid)?;
    Ok(Json(result))
}
fn is_media(path:&str)->bool{mime(path).is_some_and(|v|v.starts_with("audio/")||v.starts_with("video/"))}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]pub struct Position{path:String,seconds:u64}
pub async fn recent(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    let rows={
        let db=app.0.db.lock().map_err(internal)?;
        let mut stmt=db.prepare("SELECT path,seconds,updated FROM media_positions WHERE user_id=?1 AND seconds>0 ORDER BY updated DESC,path LIMIT 100").map_err(internal)?;
        let rows=stmt.query_map([u.id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,i64>(2)?))).map_err(internal)?.collect::<rusqlite::Result<Vec<_>>>().map_err(internal)?;
        rows
    };
    let items=tokio::task::spawn_blocking(move||->anyhow::Result<Vec<Value>>{
        let mut items=Vec::new();
        for (path,seconds,updated) in rows{
            if is_media(&path)&&open_file(root(&app,&u)?,&path).is_ok(){
                items.push(json!({"path":path,"seconds":seconds,"updated":updated}));
            }
        }
        Ok(items)
    }).await.map_err(internal)?.map_err(invalid)?;
    Ok(Json(json!({"items":items})))
}
pub async fn position(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;if !is_media(&q.path)||parts(&q.path).map_err(invalid)?.is_empty(){return Err(invalid(()))}
    let db=app.0.db.lock().map_err(internal)?;let seconds:Option<u64>=db.query_row("SELECT seconds FROM media_positions WHERE user_id=?1 AND path=?2",params![u.id,q.path],|r|r.get(0)).optional().map_err(internal)?;
    Ok(Json(json!({"seconds":seconds.unwrap_or(0)})))
}
pub async fn save_position(State(app):State<App>,h:HeaderMap,Json(b):Json<Position>)->ApiResult<StatusCode>{
    let u=authorize(&app,&h)?;if !is_media(&b.path)||b.seconds>604800{return Err(invalid(()))}
    let app2=app.clone();let path=b.path.clone();let id=u.id;
    tokio::task::spawn_blocking(move||open_file(root(&app2,&u)?,&path)).await.map_err(internal)?.map_err(invalid)?;
    let db=app.0.db.lock().map_err(internal)?;
    db.execute("INSERT INTO media_positions(user_id,path,seconds) VALUES(?1,?2,?3) ON CONFLICT(user_id,path) DO UPDATE SET seconds=excluded.seconds,updated=unixepoch()",params![id,b.path,b.seconds]).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
fn subtitle_text(path:&str,file:std::fs::File)->anyhow::Result<String>{
    let mut bytes=Vec::new();file.take(2*1024*1024+1).read_to_end(&mut bytes)?;anyhow::ensure!(bytes.len()<=2*1024*1024,"subtitle too large");
    let text=String::from_utf8(bytes)?;let text=text.trim_start_matches('\u{feff}').replace("\r\n","\n").replace('\r',"\n");
    let ext=Path::new(path).extension().and_then(|v|v.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext=="vtt"{anyhow::ensure!(text.starts_with("WEBVTT"),"invalid WebVTT");return Ok(text)}
    anyhow::ensure!(ext=="srt","unsupported subtitle");
    let mut out=String::from("WEBVTT\n\n");
    for block in text.split("\n\n").filter(|s|!s.trim().is_empty()){
        let mut lines=block.lines();let first=lines.next().unwrap_or("");let timing=if first.trim().bytes().all(|b|b.is_ascii_digit()){lines.next().unwrap_or("")}else{first};
        let (a,b)=timing.split_once(" --> ").ok_or_else(||anyhow::anyhow!("invalid timing"))?;
        for stamp in [a,b]{anyhow::ensure!(stamp.len()==12&&stamp.as_bytes().iter().enumerate().all(|(i,c)|if i==2||i==5{*c==b':'}else if i==8{*c==b','}else{c.is_ascii_digit()}),"invalid SRT timestamp")}
        out.push_str(&format!("{} --> {}\n",a.replace(',',"."),b.replace(',',".")));for line in lines{out.push_str(line);out.push('\n');}out.push('\n');
    }
    Ok(out)
}
fn mime(path:&str)->Option<&'static str>{match Path::new(path).extension()?.to_str()?.to_ascii_lowercase().as_str(){"mp4"|"m4v"=>Some("video/mp4"),"webm"=>Some("video/webm"),"mp3"=>Some("audio/mpeg"),"wav"=>Some("audio/wav"),"ogg"|"oga"=>Some("audio/ogg"),"m4a"=>Some("audio/mp4"),"flac"=>Some("audio/flac"),"png"=>Some("image/png"),"jpg"|"jpeg"=>Some("image/jpeg"),"webp"=>Some("image/webp"),"gif"=>Some("image/gif"),_=>None}}
fn disposition(path:&str,inline:bool)->String{
    let name=path.rsplit('/').next().unwrap_or("download");
    let mut encoded=String::new();
    for byte in name.bytes(){
        if byte.is_ascii_alphanumeric()||matches!(byte,b'-'|b'_'|b'.'|b'~'){encoded.push(char::from(byte));}
        else{encoded.push_str(&format!("%{byte:02X}"));}
    }
    format!("{}; filename=\"download\"; filename*=UTF-8''{}",if inline{"inline"}else{"attachment"},encoded)
}
pub async fn content(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Response>{
    let u=authorize(&app,&h)?;
    if q.transcode{if q.subtitle||!matches!(Path::new(&q.path).extension().and_then(|v|v.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),"mkv"|"webm"|"mp4"|"m4v"|"avi"|"ts"){return Err(invalid(()))}let app2=app.clone();let file=tokio::task::spawn_blocking(move||open_file(root(&app2,&u)?,&q.path)).await.map_err(internal)?.map_err(invalid)?;return super::transcode::stream(&app,file,q.quality.as_deref()).await}
    if q.subtitle{let path=q.path;let text=tokio::task::spawn_blocking(move||{let file=open_file(root(&app,&u)?,&path)?;subtitle_text(&path,file)}).await.map_err(internal)?.map_err(invalid)?;return Ok(([(header::CONTENT_TYPE,"text/vtt; charset=utf-8")],text).into_response())}
    let disposition=disposition(&q.path,q.inline);
    let content_type=if q.inline{mime(&q.path).ok_or_else(||invalid(()))?}else{"application/octet-stream"};
    let file=tokio::task::spawn_blocking(move||open_file(root(&app,&u)?,&q.path)).await.map_err(internal)?.map_err(invalid)?;
    let size=file.metadata().map_err(internal)?.len();
    let raw=h.get(header::RANGE).map(|v|v.to_str().map_err(invalid)).transpose()?;
    let Some((start,len,partial))=range(raw,size)else{return Ok((StatusCode::RANGE_NOT_SATISFIABLE,[(header::CONTENT_RANGE,format!("bytes */{size}"))]).into_response())};
    let mut file=tokio::fs::File::from_std(file);file.seek(std::io::SeekFrom::Start(start)).await.map_err(internal)?;
    let mut b=Response::builder().status(if partial{StatusCode::PARTIAL_CONTENT}else{StatusCode::OK}).header(header::CONTENT_TYPE,content_type).header(header::CONTENT_LENGTH,len.to_string()).header(header::ACCEPT_RANGES,"bytes").header(header::CONTENT_DISPOSITION,disposition);
    if partial{b=b.header(header::CONTENT_RANGE,format!("bytes {}-{}/{size}",start,start+len-1));}
    b.body(Body::from_stream(ReaderStream::new(file.take(len)))).map_err(internal)
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn srt_to_vtt(){let d=tempfile::tempdir().unwrap();let p=d.path().join("x.srt");std::fs::write(&p,"1\r\n00:00:01,000 --> 00:00:02,500\r\nhello\r\n").unwrap();assert_eq!(subtitle_text("x.srt",std::fs::File::open(p).unwrap()).unwrap(),"WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nhello\n\n");}
    #[test]fn safe_download_filename(){assert_eq!(disposition("folder/Film Türkçe.mp4",false),"attachment; filename=\"download\"; filename*=UTF-8''Film%20T%C3%BCrk%C3%A7e.mp4");assert!(!disposition("x\r\n\".bin",false).contains('\n'));}
    #[test]fn bounded_ranges(){assert_eq!(range(None,10),Some((0,10,false)));assert_eq!(range(Some("bytes=2-5"),10),Some((2,4,true)));assert_eq!(range(Some("bytes=-3"),10),Some((7,3,true)));assert_eq!(range(Some("bytes=9-"),10),Some((9,1,true)));assert_eq!(range(Some("bytes=10-"),10),None);assert_eq!(range(Some("bytes=0-1,3-4"),10),None);assert_eq!(range(Some("bytes=-0"),10),None);}
    #[test]fn rejects_unsafe_paths(){for p in ["../x","/x","a/../b","C:/x","a\\b","a//b"]{assert!(parts(p).is_err());}assert!(parts("a/b.mp4").is_ok());assert_eq!(mime("evil.svg"),None);}
    #[cfg(unix)]#[test]fn denies_symlink(){let d=tempfile::tempdir().unwrap();let outside=tempfile::tempdir().unwrap();std::fs::write(outside.path().join("x"),b"x").unwrap();std::os::unix::fs::symlink(outside.path(),d.path().join("link")).unwrap();let dir=Dir::open_ambient_dir(d.path(),ambient_authority()).unwrap();assert!(open_file(dir,"link/x").is_err());}
}
