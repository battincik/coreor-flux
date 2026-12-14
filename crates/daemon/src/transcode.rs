//! Opt-in bounded FFmpeg streaming via pipes. No filename, URL or filter is accepted by FFmpeg.
use super::{App,ApiResult,ErrCode,internal,invalid};
use axum::{body::{Body,Bytes},http::{StatusCode,header},response::Response};
use std::{process::Stdio,time::{Duration,Instant}};
use tokio::{io::AsyncReadExt,process::Command};
struct Feeder(tokio::task::JoinHandle<std::io::Result<u64>>);
impl Drop for Feeder{fn drop(&mut self){self.0.abort();}}
fn profile(quality:Option<&str>)->Option<(&'static str,&'static str,&'static str,&'static str)>{
    match quality.unwrap_or("standard"){
        "low"=>Some(("scale=w='min(640,iw)':h=-2","600k","800k","1600k")),
        "standard"=>Some(("scale=w='min(1280,iw)':h=-2","2000k","2500k","5000k")),
        "high"=>Some(("scale=w='min(1920,iw)':h=-2","4000k","5000k","10000k")),
        _=>None,
    }
}
pub async fn stream(app:&App,file:std::fs::File,quality:Option<&str>)->ApiResult<Response>{
    let (scale,bitrate,maxrate,buffer)=profile(quality).ok_or_else(||invalid(()))?;
    let executable=app.0.ffmpeg.as_ref().ok_or(ErrCode(StatusCode::SERVICE_UNAVAILABLE,"transcode_unavailable"))?;
    let permit=app.0.transcodes.clone().try_acquire_owned().map_err(|_|ErrCode(StatusCode::TOO_MANY_REQUESTS,"transcode_busy"))?;
    let mut command=Command::new(executable);
    command.kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    command.args(["-hide_banner","-loglevel","error","-nostats","-nostdin","-max_alloc","134217728","-protocol_whitelist","pipe","-format_whitelist","matroska,webm,mov,avi,mpegts","-probesize","10000000","-analyzeduration","5000000","-threads","2","-i","pipe:0","-map","0:v:0","-map","0:a:0?","-map_metadata","-1","-map_chapters","-1","-sn","-dn","-filter_threads","1","-vf",scale,"-c:v","libx264","-preset","veryfast","-pix_fmt","yuv420p","-threads","2","-b:v",bitrate,"-maxrate",maxrate,"-bufsize",buffer,"-c:a","aac","-b:a","128k","-t","14400","-movflags","+frag_keyframe+empty_moov+default_base_moof","-f","mp4","pipe:1"]);
    let mut child=command.spawn().map_err(internal)?;
    let mut stdout=child.stdout.take().ok_or_else(||internal(()))?;
    let mut stdin=child.stdin.take().ok_or_else(||internal(()))?;
    let mut file=tokio::fs::File::from_std(file);
    let feeder=Feeder(tokio::spawn(async move{let n=tokio::io::copy(&mut file,&mut stdin).await?;drop(stdin);Ok(n)}));
    let mut initial=vec![0u8;64*1024];
    let n=tokio::time::timeout(Duration::from_secs(20),stdout.read(&mut initial)).await.map_err(|_|ErrCode(StatusCode::GATEWAY_TIMEOUT,"transcode_timeout"))?.map_err(internal)?;
    if n==0{return Err(invalid(()))}initial.truncate(n);
    let stream=async_stream::stream!{
        let _permit=permit;let _feeder=feeder;let _child=child;
        let deadline=Instant::now()+Duration::from_secs(4*3600);
        yield Ok::<Bytes,std::io::Error>(Bytes::from(initial));
        let mut buf=vec![0;64*1024];
        loop{
            if Instant::now()>=deadline{break}
            match tokio::time::timeout(Duration::from_secs(30),stdout.read(&mut buf)).await{
                Ok(Ok(0))=>break,Ok(Ok(n))=>yield Ok(Bytes::copy_from_slice(&buf[..n])),Ok(Err(e))=>{yield Err(e);break},Err(_)=>{yield Err(std::io::Error::new(std::io::ErrorKind::TimedOut,"transcode stalled"));break}
            }
        }
    };
    Response::builder().header(header::CONTENT_TYPE,"video/mp4").header(header::ACCEPT_RANGES,"none").header(header::CONTENT_DISPOSITION,"inline").body(Body::from_stream(stream)).map_err(internal)
}

#[cfg(test)]mod tests{use super::*;#[test]fn bounded_profiles(){assert_eq!(profile(None),profile(Some("standard")));assert_ne!(profile(Some("low")),profile(Some("high")));assert!(profile(Some("arbitrary")).is_none());}}
