//! Read-only local tunnel diagnostics; never accepts executable names or arguments from clients.
use super::{App,ApiResult,ErrCode,require_admin,internal,audit_event};
use std::sync::atomic::Ordering;
use axum::http::{header,StatusCode};
use serde::Deserialize;
use axum::{extract::State,http::HeaderMap,Json};
use serde_json::{Value,json};
use tokio::process::Command;
use std::time::Duration;
async fn run(program:&str,args:&[&str])->Option<Vec<u8>>{
    let mut c=Command::new(program);c.args(args).kill_on_drop(true);
    let output=tokio::time::timeout(Duration::from_secs(3),c.output()).await.ok()?.ok()?;
    if !output.status.success()||output.stdout.len()>1024*1024{return None}Some(output.stdout)
}
pub async fn status(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    require_admin(&app,&h)?;
    let (ts,cf)=tokio::join!(run("tailscale",&["status","--json"]),run("cloudflared",&["--version"]));
    let ts=ts.and_then(|b|serde_json::from_slice::<Value>(&b).ok());
    // Do not expose peer inventory, account names, tunnel credentials or raw command output.
    Ok(Json(json!({"origin":app.0.remote.as_ref().map(|(_,o)|o),"web_bind":app.0.host,"enabled":app.0.remote_enabled.load(Ordering::Acquire),"tailscale":{"status":ts.as_ref().and_then(|v|v.get("BackendState")).and_then(Value::as_str),"dns_name":ts.as_ref().and_then(|v|v.pointer("/Self/DNSName")).and_then(Value::as_str)},"cloudflared":{"available":cf.is_some(),"connection_verified":false}})))
}

#[derive(Deserialize)]pub struct Enabled{enabled:bool}
pub async fn enabled(State(app):State<App>,h:HeaderMap,Json(b):Json<Enabled>)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=require_admin(&app,&h)?;
    let local=h.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str());
    if b.enabled&&(!local||app.0.remote.is_none()){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    // Disable first, so requests fail closed even if persistence fails.
    if !b.enabled{app.0.remote_enabled.store(false,Ordering::Release);app.0.tokens.lock().map_err(internal)?.retain(|_,s|!s.remote);}
    {let db=app.0.db.lock().map_err(internal)?;db.execute("INSERT INTO settings(key,value) VALUES('remote_disabled',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[if b.enabled{"0"}else{"1"}]).map_err(internal)?;if !b.enabled{db.execute("DELETE FROM api_keys WHERE remote=1",[]).map_err(internal)?;}}
    if b.enabled{app.0.remote_enabled.store(true,Ordering::Release);}
    audit_event(&app,Some(u.id),if b.enabled{"remote_enabled"}else{"remote_disabled"});
    Ok(StatusCode::NO_CONTENT)
}
