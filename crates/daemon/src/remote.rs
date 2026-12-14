//! Local tunnel diagnostics and owned foreground processes; never executes user-supplied commands.
use super::{App,ApiResult,ErrCode,require_admin,internal,invalid,audit_event};
use std::{path::Path,process::Stdio};
use tokio::process::Child;
use std::sync::atomic::Ordering;
use axum::http::{header,StatusCode};
use serde::Deserialize;
use axum::{extract::State,http::HeaderMap,Json};
use serde_json::{Value,json};
use tokio::process::Command;
use std::time::Duration;
async fn run(program:&Path,args:&[&str])->Option<Vec<u8>>{
    let mut c=Command::new(program);c.args(args).kill_on_drop(true);
    let output=tokio::time::timeout(Duration::from_secs(3),c.output()).await.ok()?.ok()?;
    if !output.status.success()||output.stdout.len()>1024*1024{return None}Some(output.stdout)
}
pub async fn status(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    require_admin(&app,&h)?;
    let (ts,cf)=tokio::join!(run(app.0.tailscale.as_deref().unwrap_or(Path::new("tailscale")),&["status","--json"]),run(app.0.cloudflared.as_deref().unwrap_or(Path::new("cloudflared")),&["--version"]));
    let managed={let mut slot=app.0.tunnel.lock().await;if slot.as_mut().is_some_and(|v|v.child.try_wait().ok().flatten().is_some()){*slot=None;}slot.as_ref().map(|v|v.provider)};
    let ts=ts.and_then(|b|serde_json::from_slice::<Value>(&b).ok());
    // Do not expose peer inventory, account names, tunnel credentials or raw command output.
    Ok(Json(json!({"origin":app.0.remote.as_ref().map(|(_,o)|o),"web_bind":app.0.host,"enabled":app.0.remote_enabled.load(Ordering::Acquire),"managed":managed,"tailscale_manage":app.0.tailscale.is_some(),"cloudflared_manage":app.0.cloudflared.is_some(),"tailscale":{"status":ts.as_ref().and_then(|v|v.get("BackendState")).and_then(Value::as_str),"dns_name":ts.as_ref().and_then(|v|v.pointer("/Self/DNSName")).and_then(Value::as_str)},"cloudflared":{"available":cf.is_some(),"connection_verified":false}})))
}

#[derive(Deserialize)]pub struct Enabled{enabled:bool}
pub async fn enabled(State(app):State<App>,h:HeaderMap,Json(b):Json<Enabled>)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=require_admin(&app,&h)?;
    let local=h.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str());
    if b.enabled&&(!local||app.0.remote.is_none()){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    // Disable first, so requests fail closed even if persistence fails.
    if !b.enabled{app.0.remote_enabled.store(false,Ordering::Release);app.0.tokens.lock().map_err(internal)?.retain(|_,s|!s.remote);stop_managed(&app).await;}
    {let db=app.0.db.lock().map_err(internal)?;db.execute("INSERT INTO settings(key,value) VALUES('remote_disabled',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[if b.enabled{"0"}else{"1"}]).map_err(internal)?;if !b.enabled{db.execute("DELETE FROM api_keys WHERE remote=1",[]).map_err(internal)?;}}
    if b.enabled{app.0.remote_enabled.store(true,Ordering::Release);}
    audit_event(&app,Some(u.id),if b.enabled{"remote_enabled"}else{"remote_disabled"});
    Ok(StatusCode::NO_CONTENT)
}

pub struct ManagedTunnel{provider:&'static str,child:Child}
fn is_local(app:&App,h:&HeaderMap)->bool{h.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str())}
fn no_existing_serve(v:&Value)->bool{v.is_null()||v.as_object().is_some_and(|o|o.values().all(|x|x.is_null()||x.as_object().is_some_and(|m|m.is_empty())||x.as_array().is_some_and(|a|a.is_empty())))}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]pub struct Start{provider:String,token:Option<String>,password:String,code:Option<String>}
pub async fn start(State(app):State<App>,h:HeaderMap,Json(b):Json<Start>)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=require_admin(&app,&h)?;
    if !is_local(&app,&h)||!app.0.remote_enabled.load(Ordering::Acquire){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    let (_,origin)=app.0.remote.as_ref().ok_or_else(||invalid(()))?;
    super::mfa::throttle(&app)?;super::mfa::password(&app,&u,b.password).await?;
    {let db=app.0.db.lock().map_err(internal)?;if !super::mfa::verify(&db,u.id,b.code.as_deref()).map_err(internal)?{return Err(ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))}}
    let mut slot=app.0.tunnel.lock().await;
    if slot.as_mut().is_some_and(|v|v.child.try_wait().ok().flatten().is_some()){*slot=None;}
    if slot.is_some(){return Err(ErrCode(StatusCode::CONFLICT,"tunnel_running"))}
    let (provider,mut c)=match b.provider.as_str(){
        "tailscale"=>{
            if b.token.is_some(){return Err(invalid(()))}
            let program=app.0.tailscale.as_deref().ok_or_else(||invalid(()))?;
            let ts=run(program,&["status","--json"]).await.and_then(|v|serde_json::from_slice::<Value>(&v).ok()).ok_or_else(||invalid(()))?;
            let dns=ts.pointer("/Self/DNSName").and_then(Value::as_str).ok_or_else(||invalid(()))?.trim_end_matches('.');
            if ts["BackendState"]!="Running"||format!("https://{dns}")!=*origin{return Err(ErrCode(StatusCode::BAD_REQUEST,"tunnel_origin_mismatch"))}
            let existing=run(program,&["serve","status","--json"]).await.and_then(|v|serde_json::from_slice::<Value>(&v).ok()).ok_or_else(||invalid(()))?;
            if !no_existing_serve(&existing){return Err(ErrCode(StatusCode::CONFLICT,"tunnel_existing_config"))}
            let mut c=Command::new(program);c.args(["serve","--https=443",&app.0.origin]);("tailscale",c)
        },
        "cloudflared"=>{
            let program=app.0.cloudflared.as_deref().ok_or_else(||invalid(()))?;
            let token=b.token.filter(|s|(32..=4096).contains(&s.len())&&s.bytes().all(|c|c.is_ascii_alphanumeric()||matches!(c,b'+'|b'/'|b'='|b'-'|b'_'))).ok_or_else(||invalid(()))?;
            let mut c=Command::new(program);c.args(["tunnel","--no-autoupdate","run"]).env("TUNNEL_TOKEN",token);("cloudflared",c)
        },
        _=>return Err(invalid(()))
    };
    c.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child=c.spawn().map_err(internal)?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    if child.try_wait().map_err(internal)?.is_some(){return Err(ErrCode(StatusCode::BAD_REQUEST,"tunnel_start_failed"))}
    *slot=Some(ManagedTunnel{provider,child});drop(slot);
    audit_event(&app,Some(u.id),"tunnel_started");Ok(StatusCode::NO_CONTENT)
}
pub async fn stop_managed(app:&App){
    if let Some(mut tunnel)=app.0.tunnel.lock().await.take(){let _=tokio::time::timeout(Duration::from_secs(5),tunnel.child.kill()).await;}
}
pub async fn stop(State(app):State<App>,h:HeaderMap)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=require_admin(&app,&h)?;if !is_local(&app,&h){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    stop_managed(&app).await;audit_event(&app,Some(u.id),"tunnel_stopped");Ok(StatusCode::NO_CONTENT)
}
#[cfg(test)]mod tests{use super::*;#[test]fn reject_existing_routes(){assert!(no_existing_serve(&json!({})));assert!(no_existing_serve(&json!(null)));assert!(no_existing_serve(&json!({"TCP":{},"Web":{}})));assert!(!no_existing_serve(&json!({"TCP":{"443":{"HTTPS":true}}})));assert!(!no_existing_serve(&json!({"AllowFunnel":{"host:443":true}})));}}
