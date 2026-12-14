//! RFC 6238 TOTP (SHA-1, 6 digits, 30 seconds), replay protection and hashed recovery codes.
use super::{App,ApiResult,ErrCode,authorize,internal,invalid,digest,secret,token_hash};
use axum::{extract::State,http::{HeaderMap,StatusCode},Json};
use argon2::{Argon2,PasswordHash,PasswordVerifier};
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac,Mac};
use rand::{rngs::OsRng,RngCore};
use rusqlite::{Connection,OptionalExtension,params};
use serde::Deserialize;
use serde_json::{Value,json};
use sha1::Sha1;
use subtle::ConstantTimeEq;
use std::time::{SystemTime,UNIX_EPOCH};

fn now()->u64{SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()}
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS mfa(user_id INTEGER PRIMARY KEY REFERENCES users(id),secret BLOB NOT NULL,last_step INTEGER NOT NULL);CREATE TABLE IF NOT EXISTS mfa_pending(user_id INTEGER PRIMARY KEY REFERENCES users(id),secret BLOB NOT NULL,expires INTEGER NOT NULL,session_hash BLOB NOT NULL);CREATE TABLE IF NOT EXISTS mfa_recovery(user_id INTEGER NOT NULL REFERENCES users(id),code_hash BLOB NOT NULL,PRIMARY KEY(user_id,code_hash));")
}
fn otp(key:&[u8],step:u64,digits:u32)->u32{
    let mut mac=Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");mac.update(&step.to_be_bytes());let bytes=mac.finalize().into_bytes();
    let i=(bytes[19]&15) as usize;let n=u32::from_be_bytes(bytes[i..i+4].try_into().unwrap())&0x7fff_ffff;n%10u32.pow(digits)
}
fn match_step(key:&[u8],code:&str,time:u64,last:i64)->Option<i64>{
    if code.len()!=6||!code.bytes().all(|b|b.is_ascii_digit()){return None}
    let step=time/30;
    [step,step.saturating_sub(1),step.saturating_add(1)].into_iter().map(|v|v as i64).filter(|v|*v>last).find(|v|bool::from(format!("{:06}",otp(key,*v as u64,6)).as_bytes().ct_eq(code.as_bytes())))
}
pub fn enabled(db:&Connection,id:i64)->rusqlite::Result<bool>{db.query_row("SELECT EXISTS(SELECT 1 FROM mfa WHERE user_id=?1)",[id],|r|r.get(0))}
/// Returns false for incorrect or already-used codes. Caller serializes authentication operations.
pub fn verify(db:&Connection,id:i64,code:Option<&str>)->rusqlite::Result<bool>{
    let row:Option<(Vec<u8>,i64)>=db.query_row("SELECT secret,last_step FROM mfa WHERE user_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((key,last))=row else{return Ok(true)};
    let Some(code)=code else{return Ok(false)};
    if let Some(step)=match_step(&key,code,now(),last){return Ok(db.execute("UPDATE mfa SET last_step=?1 WHERE user_id=?2 AND last_step<?1",params![step,id])?==1)}
    if code.len()==24&&code.bytes().all(|b|b.is_ascii_hexdigit()){return Ok(db.execute("DELETE FROM mfa_recovery WHERE user_id=?1 AND code_hash=?2",params![id,digest(&code.to_ascii_lowercase()).as_slice()])?==1)}
    Ok(false)
}
pub(super) async fn password(app:&App,u:&super::accounts::User,raw:String)->ApiResult<()>{
    if raw.len()>128{return Err(invalid(()))}
    let hash={let db=app.0.db.lock().map_err(internal)?;super::accounts::credential(&db,&u.username).map_err(internal)?.ok_or_else(||invalid(()))?.1};
    let valid=tokio::task::spawn_blocking(move||PasswordHash::new(&hash).ok().is_some_and(|h|Argon2::default().verify_password(raw.as_bytes(),&h).is_ok())).await.map_err(internal)?;
    if !valid{return Err(ErrCode(StatusCode::BAD_REQUEST,"password_invalid"))}Ok(())
}
pub(super) fn throttle(app:&App)->ApiResult<()>{let mut a=app.0.mfa_attempts.lock().map_err(internal)?;if a.0.elapsed().as_secs()>=60{*a=(std::time::Instant::now(),0)}if a.1>=8{return Err(ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))}a.1+=1;Ok(())}
fn revoke_others(app:&App,id:i64,current:[u8;32])->ApiResult<()>{app.0.tokens.lock().map_err(internal)?.retain(|k,s|s.user_id!=id||*k==current);Ok(())}
pub async fn status(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{let u=authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;let count:i64=db.query_row("SELECT COUNT(*) FROM mfa_recovery WHERE user_id=?1",[u.id],|r|r.get(0)).map_err(internal)?;Ok(Json(json!({"enabled":enabled(&db,u.id).map_err(internal)?,"recovery_remaining":count})))}
#[derive(Deserialize)]pub struct Start{password:String}
pub async fn start(State(app):State<App>,h:HeaderMap,Json(b):Json<Start>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;let current=token_hash(&h)?;let _g=app.0.login_gate.lock().await;throttle(&app)?;password(&app,&u,b.password).await?;
    let mut key=[0u8;20];OsRng.fill_bytes(&mut key);
    let db=app.0.db.lock().map_err(internal)?;if enabled(&db,u.id).map_err(internal)?{return Err(invalid(()))}
    db.execute("INSERT INTO mfa_pending VALUES(?1,?2,?3,?4) ON CONFLICT(user_id) DO UPDATE SET secret=excluded.secret,expires=excluded.expires,session_hash=excluded.session_hash",params![u.id,key.as_slice(),now()+600,current.as_slice()]).map_err(internal)?;
    let encoded=BASE32_NOPAD.encode(&key);let label=format!("Coreor Flux:{}",u.username);let uri=format!("otpauth://totp/{}?secret={encoded}&issuer=Coreor%20Flux&algorithm=SHA1&digits=6&period=30",url::form_urlencoded::byte_serialize(label.as_bytes()).collect::<String>());
    let qr=qrcode::QrCode::new(uri.as_bytes()).map_err(internal)?.render::<qrcode::render::svg::Color>().min_dimensions(256,256).build();
    let qr=base64::Engine::encode(&base64::engine::general_purpose::STANDARD,qr.as_bytes());
    Ok(Json(json!({"secret":encoded,"uri":uri,"qr_svg_base64":qr,"expires_in":600})))
}
#[derive(Deserialize)]pub struct Confirm{code:String}
pub async fn confirm(State(app):State<App>,h:HeaderMap,Json(b):Json<Confirm>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;let current=token_hash(&h)?;let _g=app.0.login_gate.lock().await;throttle(&app)?;
    let codes:Vec<String>=(0..10).map(|_|secret()[..24].to_owned()).collect();
    {let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;
    if enabled(&tx,u.id).map_err(internal)?{return Err(invalid(()))}
    let key:Vec<u8>=tx.query_row("SELECT secret FROM mfa_pending WHERE user_id=?1 AND expires>?2 AND session_hash=?3",params![u.id,now(),current.as_slice()],|r|r.get(0)).optional().map_err(internal)?.ok_or_else(||ErrCode(StatusCode::BAD_REQUEST,"mfa_expired"))?;
    let step=match_step(&key,&b.code,now(),-1).ok_or_else(||ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))?;
    tx.execute("INSERT INTO mfa VALUES(?1,?2,?3)",params![u.id,key,step]).map_err(internal)?;
    for code in &codes{tx.execute("INSERT INTO mfa_recovery VALUES(?1,?2)",params![u.id,digest(code).as_slice()]).map_err(internal)?;}
    tx.execute("DELETE FROM mfa_pending WHERE user_id=?1",[u.id]).map_err(internal)?;tx.execute("DELETE FROM api_keys WHERE user_id=?1",[u.id]).map_err(internal)?;tx.commit().map_err(internal)?;}
    revoke_others(&app,u.id,current)?;Ok(Json(json!({"recovery_codes":codes})))
}
#[derive(Deserialize)]pub struct Disable{password:String,code:String}
pub async fn disable(State(app):State<App>,h:HeaderMap,Json(b):Json<Disable>)->ApiResult<StatusCode>{
    let u=authorize(&app,&h)?;let current=token_hash(&h)?;let _g=app.0.login_gate.lock().await;throttle(&app)?;password(&app,&u,b.password).await?;
    {let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;
    if !enabled(&tx,u.id).map_err(internal)?||!verify(&tx,u.id,Some(&b.code)).map_err(internal)?{return Err(ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))}
    for sql in ["DELETE FROM mfa WHERE user_id=?1","DELETE FROM mfa_pending WHERE user_id=?1","DELETE FROM mfa_recovery WHERE user_id=?1","DELETE FROM api_keys WHERE user_id=?1"]{tx.execute(sql,[u.id]).map_err(internal)?;}tx.commit().map_err(internal)?;}
    revoke_others(&app,u.id,current)?;Ok(StatusCode::NO_CONTENT)
}
#[cfg(test)]mod tests{use super::*;#[test]fn rfc_vectors_and_replay(){let key=b"12345678901234567890";assert_eq!(otp(key,59/30,8),94287082);assert_eq!(otp(key,1111111109/30,8),7081804);assert_eq!(match_step(key,"287082",59,-1),Some(1));assert_eq!(match_step(key,"287082",59,1),None);}
#[test]fn recovery_once(){let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE users(id INTEGER PRIMARY KEY); INSERT INTO users VALUES(1);").unwrap();migrate(&db).unwrap();db.execute("INSERT INTO mfa VALUES(1,?1,-1)",[b"12345678901234567890".as_slice()]).unwrap();let code="0123456789abcdef01234567";db.execute("INSERT INTO mfa_recovery VALUES(1,?1)",[digest(code).as_slice()]).unwrap();assert!(verify(&db,1,Some(code)).unwrap());assert!(!verify(&db,1,Some(code)).unwrap());assert!(!verify(&db,1,None).unwrap());}}
