//! Explicit read-only API credentials. Never valid for sessions, media or writes.
use super::{App,ApiResult,ErrCode,authorize,internal,invalid,denied,digest,secret,audit_event};
use axum::{extract::{State,Path},http::{HeaderMap,StatusCode,header},Json};
use rusqlite::{Connection,OptionalExtension,params};
use serde::Deserialize;
use serde_json::{Value,json};
use std::sync::atomic::Ordering;
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS api_keys(id INTEGER PRIMARY KEY AUTOINCREMENT,user_id INTEGER NOT NULL REFERENCES users(id),label TEXT NOT NULL,key_hash BLOB NOT NULL UNIQUE,remote INTEGER NOT NULL,expires INTEGER NOT NULL);")
}
pub fn token(h:&HeaderMap)->Option<&str>{h.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?.strip_prefix("fluxk_")}
pub fn allows(path:&str,is_write:bool)->bool{
    if is_write{return false}
    path=="/api/torrents"||path=="/api/session/stats"||path.strip_prefix("/api/torrents/").is_some_and(|s|!s.is_empty()&&s.bytes().all(|b|b.is_ascii_digit()))
}
pub fn authenticate(app:&App,h:&HeaderMap,raw:&str)->ApiResult<super::accounts::User>{
    if raw.len()!=64||!raw.bytes().all(|b|b.is_ascii_hexdigit()){return Err(denied())}
    let remote=h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str());
    if remote&&!app.0.remote_enabled.load(Ordering::Acquire){return Err(denied())}
    let db=app.0.db.lock().map_err(internal)?;
    let user:Option<i64>=db.query_row("SELECT user_id FROM api_keys WHERE key_hash=?1 AND remote=?2 AND expires>unixepoch()",params![digest(raw).as_slice(),remote],|r|r.get(0)).optional().map_err(internal)?;
    super::accounts::by_id(&db,user.ok_or_else(denied)?).map_err(internal)?.filter(|u|u.enabled).ok_or_else(denied)
}
pub async fn list(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;
    let mut q=db.prepare("SELECT id,label,remote,expires FROM api_keys WHERE user_id=?1 AND expires>unixepoch() ORDER BY id DESC").map_err(internal)?;
    let items=q.query_map([u.id],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"label":r.get::<_,String>(1)?,"remote":r.get::<_,bool>(2)?,"expires":r.get::<_,i64>(3)?}))).map_err(internal)?.collect::<rusqlite::Result<Vec<_>>>().map_err(internal)?;
    Ok(Json(json!({"keys":items})))
}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]pub struct Create{label:String,days:u32,remote:bool,password:String,code:Option<String>}
pub async fn create(State(app):State<App>,h:HeaderMap,Json(b):Json<Create>)->ApiResult<Json<Value>>{
    let _g=app.0.login_gate.lock().await;let u=authorize(&app,&h)?;
    let label=b.label.trim();if label.is_empty()||label.len()>80||label.chars().any(char::is_control)||!(1..=365).contains(&b.days){return Err(invalid(()))}
    if b.remote&&!app.0.remote_enabled.load(Ordering::Acquire){return Err(invalid(()))}
    if !b.remote&&h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str()){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    super::mfa::throttle(&app)?;super::mfa::password(&app,&u,b.password).await?;
    let raw=secret();
    let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;
    if !super::mfa::verify(&tx,u.id,b.code.as_deref()).map_err(internal)?{return Err(ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))}
    tx.execute("DELETE FROM api_keys WHERE user_id=?1 AND expires<=unixepoch()",[u.id]).map_err(internal)?;
    let count:i64=tx.query_row("SELECT COUNT(*) FROM api_keys WHERE user_id=?1",[u.id],|r|r.get(0)).map_err(internal)?;
    if count>=10{return Err(invalid(()))}
    tx.execute("INSERT INTO api_keys(user_id,label,key_hash,remote,expires) VALUES(?1,?2,?3,?4,unixepoch()+?5)",params![u.id,label,digest(&raw).as_slice(),b.remote,i64::from(b.days)*86400]).map_err(internal)?;
    super::audit::record(&tx,Some(u.id),"api_key_created").map_err(internal)?;tx.commit().map_err(internal)?;
    Ok(Json(json!({"key":format!("fluxk_{raw}")})))
}
pub async fn revoke(State(app):State<App>,h:HeaderMap,Path(id):Path<i64>)->ApiResult<StatusCode>{
    let u=authorize(&app,&h)?;{let db=app.0.db.lock().map_err(internal)?;if db.execute("DELETE FROM api_keys WHERE id=?1 AND user_id=?2",params![id,u.id]).map_err(internal)?!=1{return Err(ErrCode(StatusCode::NOT_FOUND,"not_found"))}}
    audit_event(&app,Some(u.id),"api_key_revoked");Ok(StatusCode::NO_CONTENT)
}
#[cfg(test)]mod tests{use super::*;#[test]fn exact_read_scope(){assert!(allows("/api/torrents",false));assert!(allows("/api/torrents/123",false));assert!(!allows("/api/torrents/123/pause",false));assert!(!allows("/api/torrents",true));assert!(!allows("/api/files/content",false));assert!(!allows("/api/events",false));assert!(!allows("/api/account/password",false));}}
