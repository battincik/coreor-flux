//! Read-only local tunnel diagnostics; never accepts executable names or arguments from clients.
use super::{App,ApiResult,require_admin};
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
    Ok(Json(json!({"origin":app.0.remote.as_ref().map(|(_,o)|o),"web_bind":app.0.host,"tailscale":{"status":ts.as_ref().and_then(|v|v.get("BackendState")).and_then(Value::as_str),"dns_name":ts.as_ref().and_then(|v|v.pointer("/Self/DNSName")).and_then(Value::as_str)},"cloudflared":{"available":cf.is_some(),"connection_verified":false}})))
}
