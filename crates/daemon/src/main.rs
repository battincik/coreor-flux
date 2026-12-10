mod catalog;
mod queue;
mod schedule;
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
    #[arg(long, default_value="apps/web/dist")] web: PathBuf,
    /// Incoming peer port; 0 disables the listener. Does not change web binding.
    #[arg(long, default_value_t=0)] peer_port:u16,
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
    root: PathBuf, state: PathBuf, origin: String, host: String, network:NetworkOptions,
    bootstrap: Mutex<Option<[u8;32]>>, tokens: Mutex<HashMap<[u8;32], Instant>>,
    attempts: Mutex<(Instant,u32)>, login_gate: AsyncMutex<()>, mutations: AsyncMutex<()>, creation: AsyncMutex<()>,
}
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
fn authorize(app: &App, headers: &HeaderMap) -> ApiResult<()> {
    let t=headers.get(header::AUTHORIZATION).and_then(|v|v.to_str().ok()).and_then(|v|v.strip_prefix("Bearer ")).ok_or_else(denied)?;
    let mut tokens=app.0.tokens.lock().map_err(internal)?;
    tokens.retain(|_,until| *until>Instant::now());
    if !tokens.contains_key(&digest(t)) {return Err(denied())} Ok(())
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
    if host!=Some(app.0.host.as_str()) || origin.is_some_and(|x|x!=app.0.origin.as_str()) || ["x-forwarded-for","forwarded","cf-connecting-ip","x-forwarded-host"].iter().any(|x|h.contains_key(*x)) {
        return (StatusCode::FORBIDDEN,"local_only").into_response();
    }
    let mut r=next.run(req).await;
    for (k,v) in [("cache-control","no-store"),("x-content-type-options","nosniff"),("x-frame-options","DENY"),("referrer-policy","no-referrer"),("content-security-policy","default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")] { r.headers_mut().insert(k,HeaderValue::from_static(v)); }
    r
}
async fn status(State(app):State<App>) -> ApiResult<Json<Value>> {
    let db=app.0.db.lock().map_err(internal)?;
    Ok(Json(json!({"initialized":get_setting(&db,"password").map_err(internal)?.is_some(),"version":"0.1.0"})))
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
        tx.commit().map_err(internal)?;
    }
    *app.0.engine.lock().await=new_engine;
    *app.0.bootstrap.lock().map_err(internal)?=None;
    Ok(Json(json!({"initialized":true})))
}
#[derive(Deserialize)] struct Login { password:String }
async fn login(State(app):State<App>,Json(body):Json<Login>)->ApiResult<Json<Value>> {
    let _gate=app.0.login_gate.lock().await;
    throttle(&app)?;
    if body.password.len()>128 {return Err(denied())}
    let hash={let db=app.0.db.lock().map_err(internal)?;get_setting(&db,"password").map_err(internal)?.ok_or_else(denied)?};
    let valid=tokio::task::spawn_blocking(move||PasswordHash::new(&hash).ok().is_some_and(|h|Argon2::default().verify_password(body.password.as_bytes(),&h).is_ok())).await.map_err(internal)?;
    if !valid{return Err(denied())}
    let token=secret(); let mut ts=app.0.tokens.lock().map_err(internal)?;
    ts.retain(|_,v|*v>Instant::now()); if ts.len()>=32{return Err(ErrCode(StatusCode::TOO_MANY_REQUESTS,"rate_limited"))}
    ts.insert(digest(&token),Instant::now()+Duration::from_secs(3600));
    Ok(Json(json!({"token":token})))
}
async fn logout(State(app):State<App>,h:HeaderMap)->ApiResult<StatusCode>{authorize(&app,&h)?; if let Some(t)=h.get(header::AUTHORIZATION).and_then(|x|x.to_str().ok()).and_then(|x|x.strip_prefix("Bearer ")) {app.0.tokens.lock().map_err(internal)?.remove(&digest(t));} Ok(StatusCode::NO_CONTENT)}
async fn engine(app:&App)->ApiResult<Arc<Engine>>{app.0.engine.lock().await.clone().ok_or(ErrCode(StatusCode::SERVICE_UNAVAILABLE,"network_locked"))}
async fn list(State(app):State<App>,h:HeaderMap)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;let torrents=engine(&app).await?.list();let db=app.0.db.lock().map_err(internal)?;
    let queued=queue::entries(&db).map_err(internal)?;
    let mut out=Vec::with_capacity(torrents.len());for t in torrents {let l=catalog::labels(&db,&t.hash).map_err(internal)?;let membership=queued.get(&t.hash).map(|q|json!({"priority":q.priority,"order":q.order}));let mut v=serde_json::to_value(t).map_err(internal)?;v["labels"]=json!(l);v["queue"]=json!(membership);out.push(v);}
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
#[derive(Deserialize)] struct Add { magnet:Option<String>, metainfo:Option<String>, folder:String, paused:bool, #[serde(default)] limits:SpeedLimits }
async fn add(State(app):State<App>,h:HeaderMap,Json(b):Json<Add>)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;let _gate=app.0.mutations.lock().await;let e=engine(&app).await?;
    let path=destination(&app.0.root,&b.folder).map_err(invalid)?;
    let bytes=b.metainfo.map(|s|STANDARD.decode(s)).transpose().map_err(invalid)?;
    b.limits.config().map_err(invalid)?;let id=e.add(b.magnet,bytes,path,b.paused,b.limits).await.map_err(invalid)?;
    Ok(Json(json!({"id":id})))
}
async fn details(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>)->ApiResult<Json<Value>>{authorize(&app,&h)?;Ok(Json(engine(&app).await?.details(id).map_err(invalid)?))}
#[derive(Deserialize)] struct Pause{paused:bool}
async fn pause(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Pause>)->ApiResult<StatusCode>{authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;e.pause(id,b.paused).await.map_err(invalid)?;let db=app.0.db.lock().map_err(internal)?;queue::remove(&db,&t.hash).map_err(internal)?;Ok(StatusCode::NO_CONTENT)}
#[derive(Deserialize)] struct Selection{ids:Vec<usize>}
async fn select(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Selection>)->ApiResult<StatusCode>{authorize(&app,&h)?;let _g=app.0.mutations.lock().await;engine(&app).await?.select(id,b.ids).await.map_err(invalid)?;Ok(StatusCode::NO_CONTENT)}
async fn label(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<catalog::Labels>)->ApiResult<StatusCode>{
    authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let l=b.normalized().ok_or_else(||invalid(()))?;
    let t=engine(&app).await?.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;
    let db=app.0.db.lock().map_err(internal)?;catalog::save_labels(&db,&t.hash,&l).map_err(internal)?;Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]struct Forget{keep_history:bool}
async fn forget(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>,Json(b):Json<Forget>)->ApiResult<StatusCode>{
    authorize(&app,&h)?;let _g=app.0.mutations.lock().await;let e=engine(&app).await?;
    let t=e.list().into_iter().find(|x|x.id==id).ok_or_else(||invalid(()))?;
    let hash=t.hash.clone();let snapshot=serde_json::to_value(t).map_err(internal)?;
    // Record only after successful engine removal. Disk files are never deleted here.
    e.forget(id).await.map_err(invalid)?;
    {let db=app.0.db.lock().map_err(internal)?;queue::remove(&db,&hash).map_err(internal)?;if b.keep_history{catalog::archive(&db,&hash,&snapshot).map_err(internal)?;}}
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]struct HistoryQuery{before:Option<i64>}
async fn history(State(app):State<App>,h:HeaderMap,Query(q):Query<HistoryQuery>)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;let db=app.0.db.lock().map_err(internal)?;let rows=catalog::history(&db,q.before.unwrap_or(i64::MAX)).map_err(internal)?;Ok(Json(json!({"history":rows})))
}
async fn clear_history(State(app):State<App>,h:HeaderMap)->ApiResult<StatusCode>{authorize(&app,&h)?;app.0.db.lock().map_err(internal)?.execute("DELETE FROM history",[]).map_err(internal)?;Ok(StatusCode::NO_CONTENT)}
fn allowed_source(root:&std::path::Path, relative:&str)->Result<PathBuf>{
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
    let p=p.canonicalize()?;ensure!(p.starts_with(root)&&p.is_file(),"not an allowed file");Ok(p)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMetainfo{source:String,trackers:Vec<String>,piece_length:u32}
async fn create_metainfo(State(app):State<App>,h:HeaderMap,Json(body):Json<CreateMetainfo>)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;
    if body.trackers.len()>32{return Err(invalid(()))}
    for raw in &body.trackers{
        if raw.len()>2048{return Err(invalid(()))}
        let u=url::Url::parse(raw).map_err(invalid)?;
        if !matches!(u.scheme(),"http"|"https"|"udp")||u.host().is_none()||!u.username().is_empty()||u.password().is_some()||u.fragment().is_some(){return Err(invalid(()))}
    }
    let _g=app.0.creation.try_lock().map_err(|_|ErrCode(StatusCode::CONFLICT,"creation_busy"))?;
    let path=allowed_source(&app.0.root,&body.source).map_err(invalid)?;
    let (bytes,hash)=flux_engine::create_single_file(&path,body.trackers,body.piece_length).await.map_err(invalid)?;
    Ok(Json(json!({"metainfo":STANDARD.encode(bytes),"hash":hash})))
}
async fn peers(State(app):State<App>,h:HeaderMap,Path(id):Path<usize>)->ApiResult<Json<Value>>{
    authorize(&app,&h)?;Ok(Json(engine(&app).await?.peers(id).map_err(invalid)?))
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
    let rows=e.list();
    let (mut q,s,limits)={
        let db=app.0.db.lock().map_err(|_|anyhow::anyhow!("database lock poisoned"))?;
        let q=queue::entries(&db)?;let s=queue::settings(&db)?;let limits=effective_limits(&db)?;
        clock.sample(&db,&rows,&q)?;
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
    catalog::migrate(&db)?;queue::migrate(&db)?;
    let state=data.join("resume");std::fs::create_dir_all(&state)?;
    let initialized=get_setting(&db,"password")?.is_some();let policy=get_setting(&db,"policy")?;
    let host=format!("127.0.0.1:{}",a.port);let listener=tokio::net::TcpListener::bind(&host).await.context("web port unavailable")?;
    let e=if initialized && policy.as_deref()==Some("direct"){Some(Arc::new(Engine::open(root.clone(),state.clone(),effective_limits(&db)?,network).await?))}else{None};
    let bootstrap=if !initialized{let code=secret();eprintln!("Local setup code (one time): {code}");Some(digest(&code))}else{None};
    let app=App(Arc::new(Inner{db:Mutex::new(db),engine:AsyncMutex::new(e),root,state,network,origin:format!("http://{host}"),host:host.clone(),bootstrap:Mutex::new(bootstrap),tokens:Mutex::new(HashMap::new()),attempts:Mutex::new((Instant::now(),0)),login_gate:AsyncMutex::new(()),mutations:AsyncMutex::new(()),creation:AsyncMutex::new(())}));
    let routes=Router::new().route("/api/status",get(status)).route("/api/metainfo/create",post(create_metainfo)).route("/api/torrents/{id}/peers",get(peers)).route("/api/settings/queue",get(get_queue).post(set_queue)).route("/api/torrents/{id}/queue",post(enqueue)).route("/api/settings/speed",get(get_limits).post(set_limits)).route("/api/settings/schedule",get(get_schedule).post(set_schedule)).route("/api/session/stats",get(session_stats)).route("/api/setup",post(setup)).route("/api/login",post(login)).route("/api/logout",post(logout)).route("/api/torrents",get(list).post(add)).route("/api/torrents/{id}",get(details)).route("/api/torrents/{id}/pause",post(pause)).route("/api/torrents/{id}/files",post(select)).route("/api/torrents/{id}/labels",post(label)).route("/api/torrents/{id}/forget",post(forget)).route("/api/history",get(history)).route("/api/history/clear",post(clear_history)).fallback_service(tower_http::services::ServeDir::new(a.web)).layer(DefaultBodyLimit::max(6*1024*1024)).layer(middleware::from_fn_with_state(app.clone(),guard)).with_state(app.clone());
    let worker_app=app.clone();let queue_worker=tokio::spawn(async move{let mut tick=tokio::time::interval(Duration::from_secs(2));tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);let mut clock=queue::SeedClock::default();let mut failing=false;loop{tick.tick().await;let failed=queue_tick(&worker_app,&mut clock).await.is_err();if failed&&!failing{eprintln!("Transfer scheduler: reconciliation failed; no further starts in this tick");}failing=failed;}});
    println!("Coreor Flux: http://{host} (local development only)");
    axum::serve(listener,routes).with_graceful_shutdown(async{let _=tokio::signal::ctrl_c().await;}).await?;
    queue_worker.abort();let _=queue_worker.await;
    if let Some(e)=app.0.engine.lock().await.as_ref(){e.stop().await;}
    drop(lock);Ok(())
}
#[cfg(test)] mod tests {
    use super::*;
    #[test]fn rejects_escape(){let d=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();for p in ["..","../x","a/b","a\\b","/tmp","C:evil","CON"]{assert!(destination(&root,p).is_err());}assert!(destination(&root,"linux").unwrap().is_dir());}
    #[test]fn source_boundary(){let d=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();std::fs::write(root.join("fixture.bin"),b"hello").unwrap();assert!(allowed_source(&root,"fixture.bin").is_ok());for s in ["../fixture.bin","/etc/passwd","C:/Windows",""]{assert!(allowed_source(&root,s).is_err());}}
    #[test]fn secret_size(){assert_eq!(secret().len(),64);assert_ne!(secret(),secret());}
    #[cfg(unix)] #[test]fn rejects_symlink(){let d=tempfile::tempdir().unwrap();let out=tempfile::tempdir().unwrap();let root=d.path().canonicalize().unwrap();std::os::unix::fs::symlink(out.path(),root.join("escape")).unwrap();assert!(destination(&root,"escape").is_err());}
}
