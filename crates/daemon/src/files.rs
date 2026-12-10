//! Capability-scoped reads. All path components are opened without following symlinks.
use super::{App,ApiResult,ErrCode,authorize,invalid,internal};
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
#[derive(Deserialize)]pub struct FileQuery{#[serde(default)]path:String,#[serde(default)]inline:bool}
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
fn mime(path:&str)->Option<&'static str>{match Path::new(path).extension()?.to_str()?.to_ascii_lowercase().as_str(){"mp4"|"m4v"=>Some("video/mp4"),"webm"=>Some("video/webm"),"mp3"=>Some("audio/mpeg"),"wav"=>Some("audio/wav"),"ogg"|"oga"=>Some("audio/ogg"),"m4a"=>Some("audio/mp4"),"flac"=>Some("audio/flac"),"png"=>Some("image/png"),"jpg"|"jpeg"=>Some("image/jpeg"),"webp"=>Some("image/webp"),"gif"=>Some("image/gif"),_=>None}}
pub async fn content(State(app):State<App>,h:HeaderMap,Query(q):Query<FileQuery>)->ApiResult<Response>{
    let u=authorize(&app,&h)?;
    let content_type=if q.inline{mime(&q.path).ok_or_else(||invalid(()))?}else{"application/octet-stream"};
    let file=tokio::task::spawn_blocking(move||open_file(root(&app,&u)?,&q.path)).await.map_err(internal)?.map_err(invalid)?;
    let size=file.metadata().map_err(internal)?.len();
    let raw=h.get(header::RANGE).map(|v|v.to_str().map_err(invalid)).transpose()?;
    let Some((start,len,partial))=range(raw,size)else{return Ok((StatusCode::RANGE_NOT_SATISFIABLE,[(header::CONTENT_RANGE,format!("bytes */{size}"))]).into_response())};
    let mut file=tokio::fs::File::from_std(file);file.seek(std::io::SeekFrom::Start(start)).await.map_err(internal)?;
    let mut b=Response::builder().status(if partial{StatusCode::PARTIAL_CONTENT}else{StatusCode::OK}).header(header::CONTENT_TYPE,content_type).header(header::CONTENT_LENGTH,len.to_string()).header(header::ACCEPT_RANGES,"bytes").header(header::CONTENT_DISPOSITION,if q.inline{"inline"}else{"attachment"});
    if partial{b=b.header(header::CONTENT_RANGE,format!("bytes {}-{}/{size}",start,start+len-1));}
    b.body(Body::from_stream(ReaderStream::new(file.take(len)))).map_err(internal)
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn bounded_ranges(){assert_eq!(range(None,10),Some((0,10,false)));assert_eq!(range(Some("bytes=2-5"),10),Some((2,4,true)));assert_eq!(range(Some("bytes=-3"),10),Some((7,3,true)));assert_eq!(range(Some("bytes=9-"),10),Some((9,1,true)));assert_eq!(range(Some("bytes=10-"),10),None);assert_eq!(range(Some("bytes=0-1,3-4"),10),None);assert_eq!(range(Some("bytes=-0"),10),None);}
    #[test]fn rejects_unsafe_paths(){for p in ["../x","/x","a/../b","C:/x","a\\b","a//b"]{assert!(parts(p).is_err());}assert!(parts("a/b.mp4").is_ok());assert_eq!(mime("evil.svg"),None);}
    #[cfg(unix)]#[test]fn denies_symlink(){let d=tempfile::tempdir().unwrap();let outside=tempfile::tempdir().unwrap();std::fs::write(outside.path().join("x"),b"x").unwrap();std::os::unix::fs::symlink(outside.path(),d.path().join("link")).unwrap();let dir=Dir::open_ambient_dir(d.path(),ambient_authority()).unwrap();assert!(open_file(dir,"link/x").is_err());}
}
