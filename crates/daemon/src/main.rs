mod catalog;
mod queue;
mod schedule;
mod accounts;
mod files;
mod remote;
mod mfa;
mod audit;
mod url_source;
mod api_keys;
mod transcode;
use anyhow::{Context, Result, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use axum::{Router, Json, extract::{State, Path, Query, DefaultBodyLimit}, http::{HeaderMap, StatusCode, header, HeaderValue}, middleware::{self, Next}, response::{IntoResponse, Response}, routing::{get, post}};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::Parser;
use flux_engine::{Engine, SpeedLimits, NetworkOptions};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use std::{collections::HashMap, path::PathBuf, sync::{Arc, Mutex}, time::{Instant, Duration}};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value="9091")] port: u16,
    #[arg(long, default_value="data")] data: PathBuf,
    #[arg(long)] downloads: PathBuf,
    /// Offline recovery of the primary administrator; requires the local data lock and terminal.
    #[arg(long)] recover_admin:bool,
    /// Offline one-way migration of paused librqbit transfers to native; no payload deletion.
    #[arg(long,conflicts_with="recover_admin")] migrate_to_native:bool,
    #[arg(long, default_value="apps/web/dist")] web: PathBuf,
    /// Incoming peer port; 0 disables the listener. Does not change web binding.
    #[arg(long, default_value_t=0)] peer_port:u16,
    /// Explicit HTTPS origin for a local reverse proxy; setup stays local.
    #[arg(long)] remote_origin:Option<String>,
    /// Managed desktop child: stop on private stdin EOF, unless the desktop sends DETACH.
    #[arg(long)] shutdown_on_stdin_eof:bool,
    /// Optional explicit installed FFmpeg executable for bounded media conversion.
    #[arg(long)] ffmpeg:Option<PathBuf>,
    /// Explicit installed client paths enable experimental local tunnel management.
    #[arg(long)] tailscale:Option<PathBuf>,
    #[arg(long)] cloudflared:Option<PathBuf>,
    #[arg(long)] disable_dht:bool,
    #[arg(long)] disable_trackers:bool,
    #[arg(long)] enable_lsd:bool,
    #[arg(long)] ipv4_only:bool,
    #[arg(long,value_parser=clap::value_parser!(u16).range(1..=10000))] peer_limit:Option<u16>,
}
#[derive(Clone)]
struct App(Arc<Inner>);
struct Inner {
    db: Mutex<Connection>, engine: AsyncMutex<Option<Arc<Engine>>>,
    root: PathBuf, state: PathBuf, origin: String, host: String, network:NetworkOptions, remote:Option<(String,String)>, remote_enabled:std::sync::atomic::AtomicBool, ffmpeg:Option<PathBuf>, transcodes:Arc<tokio::sync::Semaphore>, tailscale:Option<PathBuf>,cloudflared:Option<PathBuf>,tunnel:AsyncMutex<Option<remote::ManagedTunnel>>,
    bootstrap: Mutex<Option<[u8;32]>>, tokens: Mutex<HashMap<[u8;32], SessionToken>>,
    attempts: Mutex<(Instant,u32)>, mfa_attempts:Mutex<(Instant,u32)>, login_gate: AsyncMutex<()>, mutations: AsyncMutex<()>, creation: AsyncMutex<()>, sockets:Arc<tokio::sync::Semaphore>, downloads:Arc<tokio::sync::Semaphore>,
}
#[derive(Clone)]struct SessionToken{user_id:i64,expires:Instant,id:String,remote:bool}
type ApiResult<T> = std::result::Result<T, ErrCode>;
struct ErrCode(StatusCode, &'static str);
impl IntoResponse for ErrCode { fn into_response(self) -> Response { (self.0, Json(json!({"error":self.1}))).into_response() } }
fn internal<T>(_: T) -> ErrCode { ErrCode(StatusCode::INTERNAL_SERVER_ERROR,"internal") }
fn invalid<T>(_: T) -> ErrCode { ErrCode(StatusCode::BAD_REQUEST,"invalid_request") }
fn denied() -> ErrCode { ErrCode(StatusCode::UNAUTHORIZED,"unauthorized") }
fn digest(s: &str) -> [u8;32] { Sha256::digest(s.as_bytes()).into() }
fn secret() -> String { let mut b=[0u8;32]; OsRng.fill_bytes(&mut b); b.iter().map(|x|format!("{x:02x}")).collect::<Vec<_>>().join("") }
fn get_setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> { db.query_row("SELECT value FROM settings WHERE key=?1",[key],|r|r.get(0)).optional() }
fn read_limits(db:&Connection)->Result<SpeedLimits>{
    let limits:SpeedLimits=match get_setting(db,"speed_limits")?{Some(v)=>serde_json::from_str(&v)?,None=>SpeedLimits::default()};
    limits.config()?;Ok(limits)
}
fn read_schedule(db:&Connection)->Result<schedule::SpeedSchedule>{
    let s:schedule::SpeedSchedule=match get_setting(db,"speed_schedule")?{Some(v)=>serde_json::from_str(&v)?,None=>Default::default()};
    s.validate()?;Ok(s)
}
fn effective_limits(db:&Connection)->Result<SpeedLimits>{Ok(read_schedule(db)?.effective(read_limits(db)?))}
async fn get_schedule(State(app):State<App>,h:HeaderMap)->ApiResult<Json<schedule::SpeedSchedule>>{
    authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(read_schedule(&db).map_err(internal)?))
}
async fn set_schedule(State(app):State<App>,h:HeaderMap,Json(s):Json<schedule::SpeedSchedule>)->ApiResult<Json<schedule::SpeedSchedule>>{
    authorize(&app,&h)?;s.validate().map_err(invalid)?;let _g=app.0.mutations.lock().await;
    let e=app.0.engine.lock().await.clone();
    let effective={let db=app.0.db.lock().map_err(internal)?;
        let base=read_limits(&db).map_err(internal)?;
        db.execute("INSERT INTO settings(key,value) VALUES('speed_schedule',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[serde_json::to_string(&s).map_err(internal)?]).map_err(internal)?;s.effective(base)};
    if let Some(e)=e{e.set_limits(effective).map_err(internal)?;}Ok(Json(s))
}
async fn get_limits(State(app):State<App>,h:HeaderMap)->ApiResult<Json<SpeedLimits>>{
    authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(read_limits(&db).map_err(internal)?))
}
async fn set_limits(State(app):State<App>,h:HeaderMap,Json(limits):Json<SpeedLimits>)->ApiResult<Json<SpeedLimits>>{
    authorize(&app,&h)?;limits.config().map_err(invalid)?;
    let _g=app.0.mutations.lock().await;
    let e=app.0.engine.lock().await.clone();
    let effective={
        let db=app.0.db.lock().map_err(internal)?;
        let schedule=read_schedule(&db).map_err(internal)?;
        db.execute("INSERT INTO settings(key,value) VALUES('speed_limits',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[serde_json::to_string(&limits).map_err(internal)?]).map_err(internal)?;
        schedule.effective(limits)
    };
    if let Some(e)=e {e.set_limits(effective).map_err(internal)?;}
    Ok(Json(limits))
}
async fn session_stats(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;Ok(Json(engine(&app).await?.session_stats().map_err(internal)?))
}
fn token_hash(headers:&HeaderMap)->ApiResult<[u8;32]>{
    let t=if let Some(v)=headers.get(header::AUTHORIZATION){v.to_str().ok().and_then(|v|v.strip_prefix("Bearer "))}else{headers.get("sec-websocket-protocol").and_then(|v|v.to_str().ok()).and_then(|v|v.split(',').find_map(|p|p.trim().strip_prefix("auth."))).or_else(||headers.get(header::COOKIE).and_then(|v|v.to_str().ok()).and_then(|v|v.split(';').find_map(|c|c.trim().strip_prefix("flux_media="))))}.ok_or_else(denied)?;
    if t.len()!=64{return Err(denied())}Ok(digest(t))
}
fn authorize(app:&App,headers:&HeaderMap)->ApiResult<accounts::User>{
    if let Some(raw)=api_keys::token(headers){return api_keys::authenticate(app,headers,raw)}
    let hash=token_hash(headers)?;
    let id={let mut tokens=app.0.tokens.lock().map_err(internal)?;tokens.retain(|_,s|s.expires>Instant::now());let s=tokens.get(&hash).ok_or_else(denied)?;let local=headers.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str());if s.remote==local||s.remote&&!app.0.remote_enabled.load(std::sync::atomic::Ordering::Acquire){return Err(denied())}s.user_id};
    let db=app.0.db.lock().map_err(internal)?;
    accounts::by_id(&db,id).map_err(internal)?.filter(|u|u.enabled).ok_or_else(denied)
}
fn require_admin(app:&App,h:&HeaderMap)->ApiResult<accounts::User>{let u=authorize(app,h)?;if u.role!="admin"{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}Ok(u)}
fn allowed_torrent(app:&App,h:&HeaderMap,e:&Engine,id:usize)->ApiResult<accounts::User>{
    let u=authorize(app,h)?;if u.role=="admin"{return Ok(u)}
    let t=e.list().into_iter().find(|t|t.id==id).ok_or_else(||ErrCode(StatusCode::NOT_FOUND,"not_found"))?;
    let db=app.0.db.lock().map_err(internal)?;
    if accounts::owner(&db,&t.hash).map_err(internal)?!=Some(u.id){return Err(ErrCode(StatusCode::NOT_FOUND,"not_found"))}Ok(u)
}
fn remote_origin(raw:&str)->Result<(String,String)>{
    let u=url::Url::parse(raw)?;
    ensure!(u.scheme()=="https"&&u.host_str().is_some()&&u.username().is_empty()&&u.password().is_none()&&u.path()=="/"&&u.query().is_none()&&u.fragment().is_none(),"expected an HTTPS origin");
    let host=u.host_str().unwrap();ensure!(matches!(u.host(),Some(url::Host::Domain(_)))&&!host.eq_ignore_ascii_case("localhost"),"expected a DNS hostname");
    let authority=match u.port(){Some(p)=>format!("{host}:{p}"),None=>host.to_owned()};
    Ok((authority,u.origin().ascii_serialization()))
}
fn throttle(app: &App) -> ApiResult<()> {
    let mut a=app.0.attempts.lock().map_err(internal)?;
    if a.0.elapsed()>=Duration::from_secs(60) { *a=(Instant::now(),0); }
    if a.1>=5 {return Err(ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))} a.1+=1; Ok(())
}
async fn guard(State(app):State<App>, req: axum::extract::Request, next: Next) -> Response {
    let h=req.headers();
    let host=h.get(header::HOST).and_then(|v|v.to_str().ok());
    let origin=h.get(header::ORIGIN).and_then(|v|v.to_str().ok());
    let local=host==Some(app.0.host.as_str());
    let remote=app.0.remote.as_ref().filter(|(authority,_)|app.0.remote_enabled.load(std::sync::atomic::Ordering::Acquire)&&host==Some(authority.as_str()));
    let allowed_origin=if local{Some(app.0.origin.as_str())}else{remote.map(|(_,o)|o.as_str())};
    let path=req.uri().path();
    let is_write=!matches!(*req.method(),axum::http::Method::GET|axum::http::Method::HEAD);
    if allowed_origin.is_none()||(path=="/api/events"&&origin!=allowed_origin)||origin.is_some_and(|x|Some(x)!=allowed_origin)||(is_write&&(!local||h.contains_key(header::COOKIE)&&!h.contains_key(header::AUTHORIZATION))&&origin!=allowed_origin)||(!local&&path=="/api/setup")||(local&&["x-forwarded-for","forwarded","cf-connecting-ip","x-forwarded-host"].iter().any(|x|h.contains_key(*x))){
        return (StatusCode::FORBIDDEN,"origin_denied").into_response();
    }
    if api_keys::token(h).is_some()&&!api_keys::allows(path,is_write){return ErrCode(StatusCode::FORBIDDEN,"forbidden").into_response()}
    // Central deny-by-default authorization for every management endpoint.
    if path.starts_with("/api/")&&!matches!(path,"/api/status"|"/api/setup"|"/api/login"){
        if !h.contains_key(header::AUTHORIZATION){if path=="/api/events"{if !h.contains_key("sec-websocket-protocol"){return denied().into_response()}}else if path=="/api/files/content"{if h.contains_key("sec-websocket-protocol")||!h.contains_key(header::COOKIE){return denied().into_response()}}else{return denied().into_response()}}
        let u=match authorize(&app,h){Ok(u)=>u,Err(e)=>return e.into_response()};
        if u.role!="admin"{
            let allowed=matches!(path,"/api/me"|"/api/logout"|"/api/sessions"|"/api/sessions/revoke"|"/api/events"|"/api/mfa"|"/api/mfa/start"|"/api/mfa/confirm"|"/api/mfa/disable"|"/api/account/password"|"/api/keys")|| (path.starts_with("/api/keys/")&&is_write)||
                (path=="/api/torrents"&&(!is_write||u.role=="operator"))||
                (matches!(path,"/api/files/list"|"/api/files/content"|"/api/files/usage")&&!is_write)||(matches!(path,"/api/files/mkdir"|"/api/files/mutate"|"/api/files/batch")&&u.role=="operator")||path=="/api/media/position"||(matches!(path,"/api/media/recent"|"/api/media/library")&&!is_write)||
                (path.starts_with("/api/torrents/")&&(!is_write||u.role=="operator"&&path.ends_with("/pause")||u.role=="operator"&&path.ends_with("/files")||u.role=="operator"&&path.ends_with("/labels")));
            if !allowed{return ErrCode(StatusCode::FORBIDDEN,"forbidden").into_response()}
        }
    }
    // Limit long-lived media/download requests independently of WebSockets and FFmpeg.
    let transfer=if path=="/api/files/content"&&req.method()==axum::http::Method::GET {
        match app.0.downloads.clone().try_acquire_owned(){Ok(permit)=>Some((h.clone(),permit)),Err(_)=>return ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited").into_response()}
    }else{None};
    let mut r=next.run(req).await;
    if let Some((headers,permit))=transfer {
        if r.status().is_success(){
            if let Err(e)=authorize(&app,&headers){return e.into_response()}
            let (parts,body)=r.into_parts();
            r=Response::from_parts(parts,revocable_body(app,headers,body,permit));
        }
    }
    for (k,v) in [("cache-control","no-store"),("x-content-type-options","nosniff"),("x-frame-options","DENY"),("referrer-policy","no-referrer"),("content-security-policy","default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")] { r.headers_mut().insert(k,HeaderValue::from_static(v)); }
    r
}
// Revalidate while polling the response, including when the producer is idle.
// Bytes already buffered by the OS or reverse proxy cannot be recalled.
fn revocable_body(app:App,headers:HeaderMap,body:axum::body::Body,permit:tokio::sync::OwnedSemaphorePermit)->axum::body::Body{
    use futures_util::StreamExt;
    let stream=async_stream::stream!{
        let _permit=permit;
        let mut data=body.into_data_stream();
        let mut tick=tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop{
            tokio::select!{biased;
                _=tick.tick()=>{
                    if authorize(&app,&headers).is_err(){
                        yield Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,"transfer authorization revoked"));break
                    }
                },
                item=data.next()=>match item{
                    Some(Ok(bytes))=>yield Ok(bytes),
                    Some(Err(e))=>{yield Err(std::io::Error::other(e));break},
                    None=>break,
                }
            }
        }
    };
    axum::body::Body::from_stream(stream)
}
async fn status(State(app):State<App>) -> ApiResult<Json<Value>> {
    let db=app.0.db.lock().map_err(internal)?;
    Ok(Json(json!({"product":"coreor-flux","initialized":get_setting(&db,"password").map_err(internal)?.is_some(),"version":"0.1.0","engine":if cfg!(feature="native-engine"){"libtorrent"}else{"librqbit"},"max_speed_kib":SpeedLimits::MAX_KIB,"transcode_available":app.0.ffmpeg.is_some()})))
}
#[derive(Deserialize)] struct Setup { code:String, password:String, policy:String }
async fn setup(State(app):State<App>, Json(body):Json<Setup>) -> ApiResult<Json<Value>> {
    let _gate=app.0.login_gate.lock().await;
    throttle(&app)?;
    let valid=app.0.bootstrap.lock().map_err(internal)?.as_ref().is_some_and(|x|bool::from(x.ct_eq(&digest(&body.code))));
    if !valid {return Err(denied())}
    if !(12..=128).contains(&body.password.len()) || !matches!(body.policy.as_str(),"direct"|"vpn_required") {return Err(invalid(()))}
    let password=body.password;
    let hash=tokio::task::spawn_blocking(move || Argon2::default().hash_password(password.as_bytes(),&SaltString::generate(&mut OsRng)).map(|h|h.to_string()).map_err(|_|())).await.map_err(internal)?.map_err(internal)?;
    let new_engine=if body.policy=="direct"{Some(Arc::new(Engine::open(app.0.root.clone(),app.0.state.clone(),SpeedLimits::default(),app.0.network).await.map_err(internal)?))}else{None};
    {
        let mut db=app.0.db.lock().map_err(internal)?;
        let tx=db.transaction().map_err(internal)?;
        if get_setting(&tx,"password").map_err(internal)?.is_some(){return Err(ErrCode(StatusCode::CONFLICT,"already_initialized"))}
        tx.execute("INSERT INTO settings VALUES ('password',?1),('policy',?2)",params![hash,body.policy]).map_err(internal)?;
        accounts::create(&tx,"admin",&hash,"admin").map_err(internal)?;
        tx.commit().map_err(internal)?;
    }
    #[cfg(feature="native-engine")] if let Some(ref e)=new_engine{let db=app.0.db.lock().map_err(internal)?;e.performance(read_performance(&db).map_err(internal)?).map_err(internal)?;}
    *app.0.engine.lock().await=new_engine;
    *app.0.bootstrap.lock().map_err(internal)?=None;
    Ok(Json(json!({"initialized":true})))
}
fn default_username()->String{"admin".into()}
#[derive(Deserialize)] struct Login { #[serde(default="default_username")] username:String,password:String,code:Option<String> }
fn audit_event(app:&App,actor:Option<i64>,event:&str){if let Ok(db)=app.0.db.lock(){if audit::record(&db,actor,event).is_err(){eprintln!("Security event persistence failed");}}}
async fn login(State(app):State<App>,h:HeaderMap,Json(body):Json<Login>)->ApiResult<Response> {
    let _gate=app.0.login_gate.lock().await;
    throttle(&app)?;
    if body.password.len()>128 {return Err(denied())}
    let credential={let db=app.0.db.lock().map_err(internal)?;accounts::credential(&db,&body.username).map_err(internal)?.filter(|(u,_)|u.enabled)};
    let Some((user,hash))=credential else{audit_event(&app,None,"login_failed");return Err(denied())};
    let valid=tokio::task::spawn_blocking(move||PasswordHash::new(&hash).ok().is_some_and(|h|Argon2::default().verify_password(body.password.as_bytes(),&h).is_ok())).await.map_err(internal)?;
    if !valid{audit_event(&app,Some(user.id),"login_failed");return Err(denied())}
    {let db=app.0.db.lock().map_err(internal)?;if mfa::enabled(&db,user.id).map_err(internal)?{if body.code.is_none(){return Err(ErrCode(StatusCode::UNAUTHORIZED,"mfa_required"))}if !mfa::verify(&db,user.id,body.code.as_deref()).map_err(internal)?{audit::record(&db,Some(user.id),"mfa_failed").map_err(internal)?;return Err(ErrCode(StatusCode::UNAUTHORIZED,"mfa_invalid"))}}}
    let token=secret();let mut ts=app.0.tokens.lock().map_err(internal)?;
    ts.retain(|_,v|v.expires>Instant::now());if ts.len()>=128{return Err(ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))}
    ts.insert(digest(&token),SessionToken{user_id:user.id,expires:Instant::now()+Duration::from_secs(3600),id:secret(),remote:h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str())});drop(ts);audit_event(&app,Some(user.id),"login_success");
    let secure=if h.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str()){""}else{"; Secure"};
    let cookie=format!("flux_media={token}; HttpOnly; SameSite=Strict; Path=/api/files/content; Max-Age=3600{secure}");
    let mut response=Json(json!({"token":token,"user":user})).into_response();response.headers_mut().insert(header::SET_COOKIE,HeaderValue::from_str(&cookie).map_err(internal)?);Ok(response)
}
async fn logout(State(app):State<App>,h:HeaderMap)->ApiResult<Response>{let u=authorize(&app,&h)?;let key=token_hash(&h)?;app.0.tokens.lock().map_err(internal)?.remove(&key);audit_event(&app,Some(u.id),"logout_event");let secure=if h.get(header::HOST).and_then(|v|v.to_str().ok())==Some(app.0.host.as_str()){""}else{"; Secure"};let mut response=StatusCode::NO_CONTENT.into_response();response.headers_mut().insert(header::SET_COOKIE,HeaderValue::from_str(&format!("flux_media=; HttpOnly; SameSite=Strict; Path=/api/files/content; Max-Age=0{secure}")).map_err(internal)?);Ok(response)}
#[derive(Deserialize)]struct PasswordChange{current:String,new_password:String,code:Option<String>}
async fn change_password(State(app):State<App>,h:HeaderMap,Json(b):Json<PasswordChange>)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=authorize(&app,&h)?;let current=token_hash(&h)?;
    throttle(&app)?;
    if b.current.len()>128||!(12..=128).contains(&b.new_password.len())||b.current==b.new_password{return Err(invalid(()))}
    let hash={let db=app.0.db.lock().map_err(internal)?;accounts::credential(&db,&u.username).map_err(internal)?.ok_or_else(denied)?.1};
    let next=tokio::task::spawn_blocking(move||->Result<Option<String>>{
        if !PasswordHash::new(&hash).ok().is_some_and(|h|Argon2::default().verify_password(b.current.as_bytes(),&h).is_ok()){return Ok(None)}
        Ok(Some(Argon2::default().hash_password(b.new_password.as_bytes(),&SaltString::generate(&mut OsRng)).map_err(|_|anyhow::anyhow!("password hashing failed"))?.to_string()))
    }).await.map_err(internal)?.map_err(internal)?;
    let Some(next)=next else{audit_event(&app,Some(u.id),"password_change_failed");return Err(ErrCode(StatusCode::BAD_REQUEST,"password_invalid"))};
    {let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;
        if !mfa::verify(&tx,u.id,b.code.as_deref()).map_err(internal)?{return Err(ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))}
        tx.execute("UPDATE users SET password=?1 WHERE id=?2",params![next,u.id]).map_err(internal)?;
        if u.username=="admin"{tx.execute("UPDATE settings SET value=?1 WHERE key='password'",[&next]).map_err(internal)?;}
        tx.execute("DELETE FROM mfa_pending WHERE user_id=?1",[u.id]).map_err(internal)?;
        tx.execute("DELETE FROM api_keys WHERE user_id=?1",[u.id]).map_err(internal)?;
        audit::record(&tx,Some(u.id),"password_changed").map_err(internal)?;tx.commit().map_err(internal)?;
    }
    app.0.tokens.lock().map_err(internal)?.retain(|k,s|s.user_id!=u.id||*k==current);Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]struct AuditQuery{before:Option<i64>}
async fn security_events(State(app):State<App>,h:HeaderMap,Query(q):Query<AuditQuery>)->ApiResult<Json<Value>>{require_admin(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(json!({"events":audit::list(&db,q.before.unwrap_or(i64::MAX)).map_err(internal)?})))}
async fn me(State(app):State<App>,h:HeaderMap)->ApiResult<Json<accounts::User>>{Ok(Json(authorize(&app,&h)?))}
async fn users(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{require_admin(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(json!({"users":accounts::list(&db).map_err(internal)?}))) }
#[derive(Deserialize)]struct NewUser{username:String,password:String,role:String}
async fn create_user(State(app):State<App>,h:HeaderMap,Json(b):Json<NewUser>)->ApiResult<Json<Value>>{
    require_admin(&app,&h)?;if !accounts::valid_name(&b.username)||!accounts::role_valid(&b.role)||!(12..=128).contains(&b.password.len()){return Err(invalid(()))}
    let _g=app.0.login_gate.lock().await;
    let hash=tokio::task::spawn_blocking(move||Argon2::default().hash_password(b.password.as_bytes(),&SaltString::generate(&mut OsRng)).map(|h|h.to_string()).map_err(|_|())).await.map_err(internal)?.map_err(internal)?;
    let db=app.0.db.lock().map_err(internal)?;let id=accounts::create(&db,&b.username,&hash,&b.role).map_err(invalid)?;audit::record(&db,None,"user_created").map_err(internal)?;Ok(Json(json!({"id":id})))
}
async fn disable_user(State(app):State<App>,h:HeaderMap,Path(id):Path<i64>)->ApiResult<StatusCode>{let u=require_admin(&app,&h)?;if u.id==id{return Err(invalid(()))}let _g=app.0.login_gate.lock().await;{let db=app.0.db.lock().map_err(internal)?;if !accounts::disable(&db,id).map_err(internal)?{return Err(invalid(()))}}app.0.tokens.lock().map_err(internal)?.retain(|_,s|s.user_id!=id);audit_event(&app,Some(u.id),"user_disabled");Ok(StatusCode::NO_CONTENT)}
#[derive(Deserialize)]#[serde(deny_unknown_fields)]struct UserUpdate{role:String,enabled:bool,password:String,code:Option<String>,new_password:Option<String>,reset_mfa:Option<bool>}
async fn update_user(State(app):State<App>,h:HeaderMap,Path(id):Path<i64>,Json(b):Json<UserUpdate>)->ApiResult<StatusCode>{
    let _g=app.0.login_gate.lock().await;let u=require_admin(&app,&h)?;
    if h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str())||id==u.id{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    if !accounts::role_valid(&b.role)||b.new_password.as_ref().is_some_and(|p|!(12..=128).contains(&p.len()))||b.reset_mfa==Some(true)&&b.new_password.is_none(){return Err(invalid(()))}
    let target={let db=app.0.db.lock().map_err(internal)?;accounts::by_id(&db,id).map_err(internal)?.ok_or_else(||ErrCode(StatusCode::NOT_FOUND,"not_found"))?};
    if target.username=="admin"||u.username!="admin"&&(target.role=="admin"||b.role=="admin"){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
    mfa::throttle(&app)?;mfa::password(&app,&u,b.password).await?;
    let recovering=b.new_password.is_some();
    let hash=if let Some(password)=b.new_password{Some(tokio::task::spawn_blocking(move||Argon2::default().hash_password(password.as_bytes(),&SaltString::generate(&mut OsRng)).map(|h|h.to_string()).map_err(|_|())).await.map_err(internal)?.map_err(internal)?)}else{None};
    {let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;
        if !mfa::verify(&tx,u.id,b.code.as_deref()).map_err(internal)?{return Err(ErrCode(StatusCode::BAD_REQUEST,"mfa_invalid"))}
        tx.execute("UPDATE users SET role=?1,enabled=?2,password=coalesce(?3,password) WHERE id=?4",params![b.role,b.enabled,hash,id]).map_err(internal)?;
        tx.execute("DELETE FROM api_keys WHERE user_id=?1",[id]).map_err(internal)?;
        tx.execute("DELETE FROM mfa_pending WHERE user_id=?1",[id]).map_err(internal)?;
        if b.reset_mfa==Some(true){for sql in ["DELETE FROM mfa WHERE user_id=?1","DELETE FROM mfa_recovery WHERE user_id=?1"]{tx.execute(sql,[id]).map_err(internal)?;}}
        audit::record(&tx,Some(u.id),if recovering{"account_recovered"}else{"user_updated"}).map_err(internal)?;tx.commit().map_err(internal)?;
    }
    app.0.tokens.lock().map_err(internal)?.retain(|_,s|s.user_id!=id);
    Ok(StatusCode::NO_CONTENT)
}
async fn sessions(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{let u=authorize(&app,&h)?;let current=token_hash(&h)?;let ts=app.0.tokens.lock().map_err(internal)?;let now=Instant::now();Ok(Json(json!({"sessions":ts.iter().filter(|(_,s)|s.user_id==u.id&&s.expires>now).map(|(key,s)|json!({"id":s.id,"current":*key==current,"expires_in":s.expires.saturating_duration_since(now).as_secs()})).collect::<Vec<_>>()})))}
#[derive(Deserialize)]struct Revoke{id:String}
async fn revoke(State(app):State<App>,h:HeaderMap,Json(b):Json<Revoke>)->ApiResult<StatusCode>{let u=authorize(&app,&h)?;app.0.tokens.lock().map_err(internal)?.retain(|_,s|s.user_id!=u.id||s.id!=b.id);Ok(StatusCode::NO_CONTENT)}
async fn events(State(app):State<App>,h:HeaderMap,ws:axum::extract::ws::WebSocketUpgrade)->ApiResult<Response>{
    authorize(&app,&h)?;
    let permit=app.0.sockets.clone().try_acquire_owned().map_err(|_|ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))?;
    Ok(ws.protocols(["flux.v1"]).max_message_size(1024).max_frame_size(1024).on_upgrade(move|mut socket|async move{
        use axum::extract::ws::Message;
        let _permit=permit;
        let mut tick=tokio::time::interval(Duration::from_secs(2));tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop{
            tokio::select!{
                _=tick.tick()=>{
                    let Ok(u)=authorize(&app,&h)else{break};
                    let payload=match list(State(app.clone()),h.clone()).await{
                        Ok(Json(rows))=>{
                            let stats=if u.role=="admin"{match engine(&app).await{Ok(e)=>e.session_stats().ok(),Err(_)=>None}}else{None};
                            json!({"type":"snapshot","torrents":rows["torrents"],"session":stats})
                        },
                        Err(e)=>json!({"type":"error","error":e.1}),
                    };
                    match tokio::time::timeout(Duration::from_secs(5),socket.send(Message::Text(payload.to_string().into()))).await{Ok(Ok(()))=>{},_=>break}
                },
                incoming=socket.recv()=>{match incoming{Some(Ok(Message::Ping(_)|Message::Pong(_)))=>{},_=>break}}
            }
        }
        let _=socket.send(Message::Close(None)).await;
    }))
}
async fn engine(app:&App)->ApiResult<Arc<Engine>>{app.0.engine.lock().await.clone().ok_or(ErrCode(StatusCode::SERVICE_UNAVAILABLE,"network_locked"))}
async fn list(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;let torrents=engine(&app).await?.list();let db=app.0.db.lock().map_err(internal)?;
    let queued=queue::entries(&db).map_err(internal)?;
    let mut out=Vec::with_capacity(torrents.len());for t in torrents {if u.role!="admin"&&accounts::owner(&db,&t.hash).map_err(internal)?!=Some(u.id){continue}let l=catalog::labels(&db,&t.hash).map_err(internal)?;let membership=queued.get(&t.hash).map(|q|json!({"priority":q.priority,"order":q.order}));let mut v=serde_json::to_value(t).map_err(internal)?;v["labels"]=json!(l);v["queue"]=json!(membership);out.push(v);}
    Ok(Json(json!({"torrents":out})))
}
fn destination(root:&std::path::Path, folder:&str)->Result<PathBuf>{
    if folder.is_empty(){return Ok(root.to_owned())}
    ensure!(folder.len()<=80 && folder.chars().all(|c| c.is_ascii_alphanumeric()||c=='-'||c=='_'),"invalid folder");
    let upper=folder.to_ascii_uppercase();
    ensure!(!matches!(upper.as_str(),"CON"|"PRN"|"AUX"|"NUL"|"COM1"|"COM2"|"COM3"|"COM4"|"COM5"|"COM6"|"COM7"|"COM8"|"COM9"|"LPT1"|"LPT2"|"LPT3"|"LPT4"|"LPT5"|"LPT6"|"LPT7"|"LPT8"|"LPT9"),"reserved folder");
    let p=root.join(folder);
    match std::fs::create_dir(&p){Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{},Err(e)=>return Err(e.into())}
    let m=std::fs::symlink_metadata(&p)?; ensure!(!m.file_type().is_symlink() && m.is_dir(),"unsafe folder");
    let p=p.canonicalize()?; ensure!(p.parent()==Some(root),"outside root"); Ok(p)
}
#[derive(Deserialize)] struct Add { magnet:Option<String>, metainfo:Option<String>, url:Option<String>, folder:String, paused:bool, owner_id:Option<i64>, #[serde(default)] limits:SpeedLimits }
async fn add(State(app):State<App>,h:HeaderMap,Json(b):Json<Add>)->ApiResult<Json<Value>>{
    let u=authorize(&app,&h)?;
    if [b.magnet.is_some(),b.metainfo.is_some(),b.url.is_some()].iter().filter(|&&v|v).count()!=1{return Err(invalid(()))}
    // Do not fetch anything while the required-VPN engine is locked.
    let e=engine(&app).await?;
    let bytes=if let Some(raw)=b.url.as_deref(){
        if u.role!="admin"||h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str()){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}
        let _slot=app.0.creation.try_lock().map_err(|_|ErrCode(StatusCode::CONFLICT,"creation_busy"))?;
        Some(url_source::fetch(raw).await.map_err(invalid)?)
    }else{b.metainfo.map(|s|STANDARD.decode(s)).transpose().map_err(invalid)?};
    let _gate=app.0.mutations.lock().await;let u=authorize(&app,&h)?;
    let owner=if let Some(id)=b.owner_id{if u.role!="admin"{return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}let db=app.0.db.lock().map_err(internal)?;accounts::by_id(&db,id).map_err(internal)?.filter(|u|u.enabled).ok_or_else(||invalid(()))?}else{u.clone()};
    let root=if owner.role=="admin"{app.0.root.clone()}else{destination(&app.0.root,&format!("user-{}",owner.id)).map_err(invalid)?};
    let path=destination(&root,&b.folder).map_err(invalid)?;
    let before:std::collections::HashSet<_>=e.list().into_iter().map(|t|t.hash).collect();
    b.limits.config().map_err(invalid)?;let id=e.add(b.magnet,bytes,path,b.paused,b.limits).await.map_err(invalid)?;
    let t=e.list().into_iter().find(|t|t.id==id).ok_or_else(||internal(()))?;
    if before.contains(&t.hash){allowed_torrent(&app,&h,&e,id)?;}else{let db=app.0.db.lock().map_err(internal)?;accounts::claim(&db,&t.hash,owner.id).map_err(internal)?;}
    Ok(Json(json!({"id":id})))
}
async fn details(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>)->ApiResult<Json<Value>>{let e=engine(&app).await?;allowed_torrent(&app,&h,&e,id)?;Ok(Json(e.details(id).map_err(invalid)?))}
#[derive(Deserialize)] struct Pause{paused:bool}
async fn pause(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Pause>)->ApiResult<StatusCode>{authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;allowed_torrent(&app,&h,&e,id)?;let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;e.pause(id,b.paused).await.map_err(invalid)?;let db=app.0.db.lock().map_err(internal)?;queue::remove(&db,&t.hash).map_err(internal)?;Ok(StatusCode::NO_CONTENT)}
#[derive(Deserialize)] struct Selection{ids:Vec<usize>}
async fn select(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Selection>)->ApiResult<StatusCode>{authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;allowed_torrent(&app,&h,&e,id)?;e.select(id,b.ids).await.map_err(invalid)?;Ok(StatusCode::NO_CONTENT)}
async fn label(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<catalog::Labels>)->ApiResult<StatusCode>{
    authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let l=b.normalized().ok_or_else(||invalid(()))?;
    let e=engine(&app).await?;allowed_torrent(&app,&h,&e,id)?;let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;
    let db=app.0.db.lock().map_err(internal)?;catalog::save_labels(&db,&t.hash,&l).map_err(internal)?;Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]struct Forget{keep_history:bool}
async fn forget(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Forget>)->ApiResult<StatusCode>{
    authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;
    let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;
    let hash=t.hash.clone();let snapshot=serde_json::to_value(t).map_err(internal)?;
    // Record only after successful engine removal. Disk files are never deleted here.
    e.forget(id).await.map_err(invalid)?;
    {let db=app.0.db.lock().map_err(internal)?;queue::remove(&db,&hash).map_err(internal)?;accounts::remove_owner(&db,&hash).map_err(internal)?;catalog::forget_completion_marker(&db,&hash).map_err(internal)?;if b.keep_history&&catalog::retention(&db).map_err(internal)?.0{catalog::archive(&db,&hash,&snapshot).map_err(internal)?;}}
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]struct HistoryQuery{before:Option<i64>,query:Option<String>,event:Option<String>}
async fn history(State(app):State<App>,h:HeaderMap,Query(q):Query<HistoryQuery>)->ApiResult<Json<Value>>{
    require_admin(&app,&h)?;let query=q.query.as_deref().unwrap_or("");let event=q.event.as_deref().unwrap_or("");if query.len()>200||!matches!(event,""|"completed"|"removed"){return Err(invalid(()))}let db=app.0.db.lock().map_err(internal)?;let rows=catalog::search_history(&db,q.before.unwrap_or(i64::MAX),query,event).map_err(internal)?;Ok(Json(json!({"history":rows})))
}
#[derive(Deserialize,serde::Serialize)]#[serde(deny_unknown_fields)]struct HistorySettings{enabled:bool,days:u32}
async fn history_settings(State(app):State<App>,h:HeaderMap)->ApiResult<Json<HistorySettings>>{require_admin(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;let(enabled,days)=catalog::retention(&db).map_err(internal)?;Ok(Json(HistorySettings{enabled,days}))}
async fn save_history_settings(State(app):State<App>,h:HeaderMap,Json(b):Json<HistorySettings>)->ApiResult<Json<HistorySettings>>{require_admin(&app,&h)?;if b.days>3650{return Err(invalid(()))}let mut db=app.0.db.lock().map_err(internal)?;let tx=db.transaction().map_err(internal)?;for(k,v)in[("history_enabled",if b.enabled{"1".to_owned()}else{"0".to_owned()}),("history_days",b.days.to_string())]{tx.execute("INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![k,v]).map_err(internal)?;}catalog::prune(&tx,b.days).map_err(internal)?;tx.commit().map_err(internal)?;Ok(Json(b))}
async fn clear_history(State(app):State<App>,h:HeaderMap)->ApiResult<StatusCode>{authorize(&app,&h)?;app.0.db.lock().map_err(internal)?.execute("DELETE FROM history",[]).map_err(internal)?;Ok(StatusCode::NO_CONTENT)}
fn allowed_source(root:&std::path::Path, relative:&str)->Result<PathBuf>{allowed_creation_source(root,relative,false)}
fn allowed_creation_source(root:&std::path::Path, relative:&str,allow_dir:bool)->Result<PathBuf>{
    use std::path::Component;
    ensure!(!relative.is_empty()&&relative.len()<=4096&&!relative.contains('\\'),"invalid source");
    let mut p=root.to_owned();
    for component in std::path::Path::new(relative).components(){
        let Component::Normal(name)=component else{anyhow::bail!("invalid component")};
        ensure!(!name.to_string_lossy().contains(':'),"invalid component");
        p.push(name);
        let meta=std::fs::symlink_metadata(&p)?;
        ensure!(!meta.file_type().is_symlink(),"symlink is not allowed");
    }
    let p=p.canonicalize()?;ensure!(p.starts_with(root)&&(p.is_file()||allow_dir&&p.is_dir()),"not an allowed source");Ok(p)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMetainfo{source:String,trackers:Vec<String>,piece_length:u32,#[serde(default="default_format")]format:String,#[serde(default)]private:bool}
fn default_format()->String{"v1".into()}
#[cfg(feature="native-engine")]
fn validate_creation_tree(path:&std::path::Path,piece_length:u32)->Result<()>{
    ensure!(piece_length>=16384&&piece_length<=16*1024*1024&&piece_length.is_power_of_two(),"invalid piece size");
    let mut pending=vec![path.to_owned()];let mut count=0u64;let mut pieces=0u64;
    while let Some(p)=pending.pop(){let m=std::fs::symlink_metadata(&p)?;ensure!(!m.file_type().is_symlink(),"symlink forbidden");count+=1;ensure!(count<=20_000,"too many paths");
        if m.is_dir(){for entry in std::fs::read_dir(&p)?{let e=entry?;ensure!(pending.len()<20_000,"too many paths");pending.push(e.path());}}
        else{ensure!(m.is_file(),"special file forbidden");pieces=pieces.checked_add(m.len().div_ceil(piece_length as u64)).context("size overflow")?;ensure!(pieces<=100_000,"metadata budget exceeded");}
    }
    ensure!(pieces>0,"empty source");Ok(())
}
async fn create_metainfo(State(app):State<App>,h:HeaderMap,Json(body):Json<CreateMetainfo>)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;
    if body.trackers.len()>32{return Err(invalid(()))}
    for raw in &body.trackers{
        if raw.len()>2048{return Err(invalid(()))}
        let u=url::Url::parse(raw).map_err(invalid)?;
        if !matches!(u.scheme(),"http"|"https"|"udp")||u.host().is_none()||!u.username().is_empty()||u.password().is_some()||u.fragment().is_some(){return Err(invalid(()))}
    }
    let _g=app.0.creation.try_lock().map_err(|_|ErrCode(StatusCode::CONFLICT,"creation_busy"))?;
    #[cfg(not(feature="native-engine"))]
    let (bytes,hash)={
        if body.format!="v1"||body.private{return Err(invalid(()))}
        let path=allowed_source(&app.0.root,&body.source).map_err(invalid)?;
        flux_engine::create_single_file(&path,body.trackers,body.piece_length).await.map_err(invalid)?
    };
    #[cfg(feature="native-engine")]
    let (bytes,hash)={
        let path=allowed_creation_source(&app.0.root,&body.source,true).map_err(invalid)?;
        tokio::task::spawn_blocking(move||{validate_creation_tree(&path,body.piece_length)?;flux_engine::create_native_metainfo(&path,&body.format,body.trackers,body.piece_length,body.private)}).await.map_err(internal)?.map_err(invalid)?
    };
    Ok(Json(json!({"metainfo":STANDARD.encode(bytes),"hash":hash})))
}
async fn peers(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>)->ApiResult<Json<Value>>{
    let e=engine(&app).await?;allowed_torrent(&app,&h,&e,id)?;Ok(Json(e.peers(id).map_err(invalid)?))
}
#[cfg(feature="native-engine")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeControls{limits:Option<SpeedLimits>,priorities:Option<Vec<u8>>,sequential:Option<bool>,recheck:Option<bool>,trackers:Option<Vec<NativeTracker>>,reannounce:Option<bool>,peer:Option<String>}
#[cfg(feature="native-engine")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeTracker{url:String,tier:u8}
#[cfg(feature="native-engine")]
async fn native_controls(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<NativeControls>)->ApiResult<StatusCode>{
    require_admin(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;
    // Each request is one operation, avoiding ambiguous partial success.
    if [b.limits.is_some(),b.priorities.is_some(),b.sequential.is_some(),b.recheck.is_some(),b.trackers.is_some(),b.reannounce.is_some(),b.peer.is_some()].iter().filter(|&&x|x).count()!=1{return Err(invalid(()))}
    if let Some(l)=b.limits{e.change_rates(id,l).map_err(invalid)?;}
    if let Some(p)=b.priorities{e.priorities(id,p).map_err(invalid)?;}
    if let Some(s)=b.sequential{e.sequential(id,s).map_err(invalid)?;}
    if let Some(r)=b.recheck{if !r{return Err(invalid(()))}e.recheck(id).map_err(invalid)?;}
    if let Some(v)=b.reannounce{if !v{return Err(invalid(()))}e.reannounce(id).map_err(invalid)?;}
    if let Some(raw)=b.peer{if h.get(header::HOST).and_then(|v|v.to_str().ok())!=Some(app.0.host.as_str()){return Err(ErrCode(StatusCode::FORBIDDEN,"forbidden"))}let a:std::net::SocketAddr=raw.parse().map_err(invalid)?;if a.port()==0||!matches!(a.ip(),std::net::IpAddr::V4(ip) if url_source::permitted(ip)){return Err(invalid(()))}e.connect_manual_peer(id,a).map_err(invalid)?;}
    if let Some(items)=b.trackers{
        if items.len()>64{return Err(invalid(()))}
        for item in &items{let u=url::Url::parse(&item.url).map_err(invalid)?;if item.url.len()>2048||!matches!(u.scheme(),"http"|"https"|"udp")||u.host().is_none()||!u.username().is_empty()||u.password().is_some()||u.fragment().is_some(){return Err(invalid(()))}}
        e.trackers(id,items.into_iter().map(|t|(t.url,t.tier)).collect()).map_err(invalid)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
#[cfg(feature="native-engine")]
fn read_performance(db:&Connection)->Result<flux_engine::PerformanceSettings>{
    let s:flux_engine::PerformanceSettings=match get_setting(db,"native_performance")?{Some(v)=>serde_json::from_str(&v)?,None=>Default::default()};s.validate()?;Ok(s)
}
#[cfg(feature="native-engine")]
async fn get_performance(State(app):State<App>,h:HeaderMap)->ApiResult<Json<flux_engine::PerformanceSettings>>{require_admin(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(read_performance(&db).map_err(internal)?))}
#[cfg(feature="native-engine")]
async fn effective_performance(State(app):State<App>,h:HeaderMap)->ApiResult<Json<flux_engine::PerformanceSettings>>{require_admin(&app,&h)?;let e=engine(&app).await?;Ok(Json(e.effective_performance().map_err(internal)?))}
#[cfg(feature="native-engine")]
async fn set_performance(State(app):State<App>,h:HeaderMap,Json(s):Json<flux_engine::PerformanceSettings>)->ApiResult<Json<flux_engine::PerformanceSettings>>{
    require_admin(&app,&h)?;s.validate().map_err(invalid)?;let _g=app.0.mutations.lock().await;let e=app.0.engine.lock().await.clone();let db=app.0.db.lock().map_err(internal)?;let old=read_performance(&db).map_err(internal)?;
    if let Some(ref e)=e{e.performance(s).map_err(invalid)?;}
    if let Err(err)=db.execute("INSERT INTO settings(key,value) VALUES('native_performance',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[serde_json::to_string(&s).map_err(internal)?]){if let Some(e)=e{let _=e.performance(old);}return Err(internal(err))}
    Ok(Json(s))
}
async fn get_queue(State(app):State<App>,h:HeaderMap)->ApiResult<Json<queue::QueueSettings>>{
    authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;Ok(Json(queue::settings(&db).map_err(internal)?))
}
async fn set_queue(State(app):State<App>,h:HeaderMap,Json(s):Json<queue::QueueSettings>)->ApiResult<Json<queue::QueueSettings>>{
    authorize(&app,&h)?;if !s.valid(){return Err(invalid(()))}let _g=app.0.mutations.lock().await;let db=app.0.db.lock().map_err(internal)?;queue::save_settings(&db,s).map_err(internal)?;Ok(Json(s))
}
async fn enqueue(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(m):Json<queue::Membership>)->ApiResult<StatusCode>{
    authorize(&app,&h)?;if !m.valid(){return Err(invalid(()))}let _g=app.0.mutations.lock().await;let e=engine(&app).await?;
    let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;
    let db=app.0.db.lock().map_err(internal)?;queue::enqueue(&db,&t.hash,m).map_err(internal)?;Ok(StatusCode::NO_CONTENT)
}
async fn queue_tick(app:&App,clock:&mut queue::SeedClock)->anyhow::Result<()>{
    let _g=app.0.mutations.lock().await;
    let Some(e)=app.0.engine.lock().await.clone() else{return Ok(())};
    e.checkpoint()?;
    let rows=e.list();
    #[cfg(feature="native-engine")] e.adapt(&rows)?;
    let (mut q,s,limits)={
        let db=app.0.db.lock().map_err(|_|anyhow::anyhow!("database lock poisoned"))?;
        let q=queue::entries(&db)?;let s=queue::settings(&db)?;let limits=effective_limits(&db)?;
        clock.sample(&db,&rows,&q)?;
        let (history_enabled,days)=catalog::retention(&db)?;
        if history_enabled{catalog::record_completions(&db,&rows)?;}
        catalog::prune(&db,days)?;
        (queue::entries(&db)?,s,limits)
    };
    e.set_limits(limits)?;
    if q.is_empty(){return Ok(())}
    // Seed policy is opt-in and only applies to queue-managed torrents.
    for t in &rows{
        if let Some(entry)=q.get(&t.hash){
            if queue::seed_limit_reached(t,entry,s){
                if !t.paused{e.pause(t.id,true).await?;}
                {let db=app.0.db.lock().map_err(|_|anyhow::anyhow!("database lock poisoned"))?;queue::remove(&db,&t.hash)?;}
                q.remove(&t.hash);
            }
        }
    }
    let plan=queue::plan(&e.list(),&q,s);
    // Never start extra jobs if a necessary pause fails.
    for id in plan.pause{e.pause(id,true).await?;}
    for id in plan.start{e.pause(id,false).await?;}
    Ok(())
}
fn recover_primary_admin(db:&Connection)->Result<()>{
    use std::io::IsTerminal;
    ensure!(std::io::stdin().is_terminal()&&std::io::stderr().is_terminal(),"recovery requires a local interactive terminal");
    ensure!(accounts::credential(db,"admin")?.is_some(),"no primary admin account");
    eprintln!("Offline recovery resets the admin password and MFA, revokes API keys and disables remote access.");
    let mut answer=String::new();std::io::stdin().read_line(&mut answer)?;ensure!(answer.trim()=="RECOVER","type RECOVER to confirm");
    let password=rpassword::prompt_password("New administrator password: ")?;
    let confirmation=rpassword::prompt_password("Repeat password: ")?;
    ensure!((12..=128).contains(&password.len())&&password==confirmation,"invalid password or confirmation");
    let hash=Argon2::default().hash_password(password.as_bytes(),&SaltString::generate(&mut OsRng)).map_err(|_|anyhow::anyhow!("hash failed"))?.to_string();
    accounts::recover_primary(db,&hash)?;
    eprintln!("Primary administrator recovered. Remote access is disabled. Restart the daemon normally.");
    Ok(())
}
#[tokio::main]
async fn main()->Result<()> {
    let a=Args::parse();ensure!(a.port>0&&a.port!=a.peer_port,"web and peer ports must be distinct");
    let network=NetworkOptions{peer_port:a.peer_port,disable_dht:a.disable_dht,disable_trackers:a.disable_trackers,enable_lsd:a.enable_lsd,ipv4_only:a.ipv4_only,peer_limit:a.peer_limit.map(usize::from)};
    std::fs::create_dir_all(&a.data)?;std::fs::create_dir_all(&a.downloads)?;
    let data=a.data.canonicalize()?;let root=a.downloads.canonicalize()?;
    ensure!(!data.starts_with(&root) && !root.starts_with(&data),"data and downloads must be separate");
    #[cfg(unix)] {use std::os::unix::fs::PermissionsExt;std::fs::set_permissions(&data,std::fs::Permissions::from_mode(0o700))?;}
    let lock=std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(data.join("instance.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("another daemon uses this data directory")?;
    let db=Connection::open(data.join("flux.sqlite"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);")?;
    catalog::migrate(&db)?;queue::migrate(&db)?;accounts::migrate(&db)?;mfa::migrate(&db)?;audit::migrate(&db)?;files::migrate(&db)?;api_keys::migrate(&db)?;
    if a.recover_admin{recover_primary_admin(&db)?;return Ok(())}
    let backend=if cfg!(feature="native-engine"){"libtorrent"}else{"librqbit"};
    let previous=get_setting(&db,"engine_backend")?;
    if a.migrate_to_native{
        #[cfg(not(feature="native-engine"))] anyhow::bail!("migration requires native-engine build");
        #[cfg(feature="native-engine")]{
            use std::io::IsTerminal;
            ensure!(previous.as_deref()==Some("librqbit"),"expected librqbit source database");
            ensure!(std::io::stdin().is_terminal()&&std::io::stderr().is_terminal(),"migration requires an interactive local terminal");
            ensure!(queue::entries(&db)?.is_empty(),"remove queue memberships and pause all transfers before migration");
            eprintln!("Back up the data directory and verify all downloads are paused. Original session and payload files are retained. Type MIGRATE to confirm.");
            let mut line=String::new();std::io::stdin().read_line(&mut line)?;ensure!(line.trim()=="MIGRATE","migration cancelled");
            let count=flux_engine::migrate_librqbit(&root,&data.join("resume"))?;
            let tx=db.unchecked_transaction()?;tx.execute("UPDATE settings SET value='libtorrent' WHERE key='engine_backend'",[])?;tx.execute("INSERT INTO settings(key,value) VALUES('remote_disabled','1') ON CONFLICT(key) DO UPDATE SET value='1'",[])?;audit::record(&tx,None,"engine_migrated")?;tx.commit()?;
            eprintln!("Migrated {count} paused transfers; restart native daemon and verify files before resuming. Remote access disabled.");return Ok(())
        }
    }
    if let Some(ref v)=previous{ensure!(v==backend,"use a separate data directory for each engine; automatic migration is not enabled");}else if backend=="libtorrent"{ensure!(get_setting(&db,"password")?.is_none(),"native engine requires a new data directory until migration is supported");}
    db.execute("INSERT OR IGNORE INTO settings VALUES ('engine_backend',?1)",[backend])?;
    let state=data.join("resume");std::fs::create_dir_all(&state)?;
    let initialized=get_setting(&db,"password")?.is_some();let policy=get_setting(&db,"policy")?;
    let remote=a.remote_origin.as_deref().map(remote_origin).transpose()?;ensure!(remote.is_none()||initialized,"complete local setup before enabling remote access");
    let remote_enabled=remote.is_some()&&get_setting(&db,"remote_disabled")?.as_deref()!=Some("1");
    let tailscale=a.tailscale.map(|p|p.canonicalize()).transpose()?;let cloudflared=a.cloudflared.map(|p|p.canonicalize()).transpose()?;for p in [&tailscale,&cloudflared].into_iter().flatten(){ensure!(p.is_file(),"invalid tunnel executable");}
    let ffmpeg=a.ffmpeg.map(|p|p.canonicalize()).transpose()?;if let Some(ref p)=ffmpeg{ensure!(p.is_file(),"invalid FFmpeg executable");}
    let host=format!("127.0.0.1:{}",a.port);let listener=tokio::net::TcpListener::bind(&host).await.context("web port unavailable")?;
    let e=if initialized && policy.as_deref()==Some("direct"){Some(Arc::new(Engine::open(root.clone(),state.clone(),effective_limits(&db)?,network).await?))}else{None};
    #[cfg(feature="native-engine")] if let Some(ref e)=e{e.performance(read_performance(&db)?)?;}
    let bootstrap=if !initialized{let code=secret();eprintln!("Local setup code (one time): {code}");Some(digest(&code))}else{None};
    let app=App(Arc::new(Inner{db:Mutex::new(db),engine:AsyncMutex::new(e),root,state,network,remote,remote_enabled:std::sync::atomic::AtomicBool::new(remote_enabled),ffmpeg,transcodes:Arc::new(tokio::sync::Semaphore::new(2)),tailscale,cloudflared,tunnel:AsyncMutex::new(None),origin:format!("http://{host}"),host:host.clone(),bootstrap:Mutex::new(bootstrap),tokens:Mutex::new(HashMap::new()),attempts:Mutex::new((Instant::now(),0)),mfa_attempts:Mutex::new((Instant::now(),0)),login_gate:AsyncMutex::new(()),mutations:AsyncMutex::new(()),creation:AsyncMutex::new(()),sockets:Arc::new(tokio::sync::Semaphore::new(32)),downloads:Arc::new(tokio::sync::Semaphore::new(16))}));
    let routes=Router::new();
    #[cfg(feature="native-engine")] let routes=routes.route("/api/torrents/{id}/native",post(native_controls)).route("/api/settings/performance",get(get_performance).post(set_performance)).route("/api/settings/performance/effective",get(effective_performance));
    let routes=routes.route("/api/status",get(status)).route("/api/me",get(me)).route("/api/account/password",post(change_password)).route("/api/keys",get(api_keys::list).post(api_keys::create)).route("/api/keys/{id}/revoke",post(api_keys::revoke)).route("/api/security/events",get(security_events)).route("/api/mfa",get(mfa::status)).route("/api/mfa/start",post(mfa::start)).route("/api/mfa/confirm",post(mfa::confirm)).route("/api/mfa/disable",post(mfa::disable)).route("/api/events",get(events)).route("/api/remote/status",get(remote::status)).route("/api/remote/enabled",post(remote::enabled)).route("/api/remote/tunnel/start",post(remote::start)).route("/api/remote/tunnel/stop",post(remote::stop)).route("/api/files/list",get(files::list)).route("/api/files/usage",get(files::usage)).route("/api/files/content",get(files::content)).route("/api/files/mkdir",post(files::mkdir)).route("/api/files/mutate",post(files::mutate)).route("/api/files/batch",post(files::batch)).route("/api/media/position",get(files::position).post(files::save_position)).route("/api/media/recent",get(files::recent)).route("/api/media/library",get(files::library)).route("/api/users",get(users).post(create_user)).route("/api/users/{id}/disable",post(disable_user)).route("/api/users/{id}/update",post(update_user)).route("/api/sessions",get(sessions)).route("/api/sessions/revoke",post(revoke)).route("/api/metainfo/create",post(create_metainfo)).route("/api/torrents/{id}/peers",get(peers)).route("/api/settings/queue",get(get_queue).post(set_queue)).route("/api/torrents/{id}/queue",post(enqueue)).route("/api/settings/speed",get(get_limits).post(set_limits)).route("/api/settings/schedule",get(get_schedule).post(set_schedule)).route("/api/session/stats",get(session_stats)).route("/api/setup",post(setup)).route("/api/login",post(login)).route("/api/logout",post(logout)).route("/api/torrents",get(list).post(add)).route("/api/torrents/{id}",get(details)).route("/api/torrents/{id}/pause",post(pause)).route("/api/torrents/{id}/files",post(select)).route("/api/torrents/{id}/labels",post(label)).route("/api/torrents/{id}/forget",post(forget)).route("/api/history",get(history)).route("/api/history/settings",get(history_settings).post(save_history_settings)).route("/api/history/clear",post(clear_history)).fallback_service(tower_http::services::ServeDir::new(a.web)).layer(DefaultBodyLimit::max(6*1024*1024)).layer(middleware::from_fn_with_state(app.clone(),guard)).with_state(app.clone());
    let worker_app=app.clone();let queue_worker=tokio::spawn(async move{let mut tick=tokio::time::interval(Duration::from_secs(2));tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);let mut clock=queue::SeedClock::default();let mut failing=false;loop{tick.tick().await;let failed=queue_tick(&worker_app,&mut clock).await.is_err();if failed&&!failing{eprintln!("Transfer scheduler: reconciliation failed; no further starts in this tick");}failing=failed;}});
    println!("Coreor Flux: http://{host} (loopback listener)");
    if app.0.remote.is_some(){eprintln!("Experimental remote HTTPS origin enabled: use only a private trusted proxy; production security gates are not yet complete.");}
    let managed=a.shutdown_on_stdin_eof;
    axum::serve(listener,routes).with_graceful_shutdown(async move{
        let (tx,rx)=tokio::sync::oneshot::channel();
        if managed{std::thread::spawn(move||{
            let mut input=std::io::stdin().lock();
            let _=tx.send(managed_shutdown(&mut input));
        });}
        #[cfg(unix)]
        let terminate=async{if let Ok(mut signal)=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()){signal.recv().await;}else{std::future::pending::<()>().await;}};
        #[cfg(not(unix))]
        let terminate=std::future::pending::<()>();
        tokio::select!{_ = tokio::signal::ctrl_c()=>{},_ = terminate=>{},_ = async {if managed&&matches!(rx.await,Ok(true)){return}std::future::pending::<()>().await;}=>{}}
    }).await?;
    remote::stop_managed(&app).await;
    queue_worker.abort();let _=queue_worker.await;
    if let Some(e)=app.0.engine.lock().await.as_ref(){e.stop().await;}
    drop(lock);Ok(())
}
// Only this exact command on the explicitly enabled private desktop pipe detaches.
fn managed_shutdown(input:&mut impl std::io::Read)->bool{
    let mut command=[0u8;7];
    match input.read_exact(&mut command){
        Ok(()) if &command==b"DETACH\n"=>false,
        Ok(())=>{let _=std::io::copy(input,&mut std::io::sink());true},
        Err(_)=>true
    }
}
#[cfg(test)] mod tests {
    use super::*;
    #[test]fn private_desktop_pipe_protocol(){assert!(!managed_shutdown(&mut &b"DETACH\n"[..]));assert!(managed_shutdown(&mut &b""[..]));assert!(managed_shutdown(&mut &b"detach\n"[..]));assert!(managed_shutdown(&mut &b"DETACH"[..]));}
    #[test]fn rejects_escape(){let d=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();for p in ["..","../x","a/b","a\\b","/tmp","C:evil","CON"]{assert!(destination(&root,p).is_err());}assert!(destination(&root,"linux").unwrap().is_dir());}
    #[test]fn source_boundary(){let d=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();std::fs::write(root.join("fixture.bin"),b"hello").unwrap();assert!(allowed_source(&root,"fixture.bin").is_ok());for s in ["../fixture.bin","/etc/passwd","C:/Windows",""]{assert!(allowed_source(&root,s).is_err());}}
    #[test]fn secret_size(){assert_eq!(secret().len(),64);assert_ne!(secret(),secret());}
    #[cfg(unix)] #[test]fn rejects_symlink(){let d=tempfile::tempdir().unwrap();let out=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();std::os::unix::fs::symlink(out.path(),root.join("escape")).unwrap();assert!(destination(&root,"escape").is_err());}
}
