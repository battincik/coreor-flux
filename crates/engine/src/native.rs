//! Native libtorrent daemon backend; local SQLite stores stable IDs and resume data.
// OpenSSL static builds use Windows CryptoAPI, Event Log and User32.
// Keep the dependency at the Rust crate boundary so downstream binaries link too.
#[cfg(target_os="windows")]
#[link(name="advapi32")]
#[link(name="user32")]
unsafe extern "system" {}
use super::{Torrent,SpeedLimits,NetworkOptions};
use anyhow::{Result,Context,ensure};
use rlibtorrent::{Session,SettingsPack,settings,AddTorrentParams,TorrentHandle,TorrentFlags,TorrentInfo,AlertKind,AlertCategory,ResumeDataFlags,RemoveFlags,Tracker};
use rusqlite::{Connection,params};
use serde_json::{Value,json};
use std::{collections::{HashMap,HashSet},path::{Path,PathBuf},sync::Mutex,time::{Instant,Duration}};
mod migration;
pub use migration::migrate_librqbit;
fn init_store(db:&Connection)->Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS transfers(id INTEGER PRIMARY KEY AUTOINCREMENT,hash TEXT UNIQUE NOT NULL,magnet TEXT,meta BLOB,folder TEXT NOT NULL,paused INTEGER NOT NULL,down INTEGER NOT NULL,up INTEGER NOT NULL,resume BLOB);")?;
    let exists={let mut q=db.prepare("PRAGMA table_info(transfers)")?;let cols=q.query_map([],|r|r.get::<_,String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;cols.iter().any(|v|v=="file_priorities")};
    if !exists{db.execute_batch("ALTER TABLE transfers ADD COLUMN file_priorities TEXT;")?;}
    Ok(())
}
struct Store{db:Connection,handles:HashMap<usize,TorrentHandle>,hashes:HashMap<usize,String>,by_hash:HashMap<String,usize>,unresolved:HashSet<usize>,flush_pending:HashMap<usize,Instant>,flushed:HashSet<usize>,requested:HashSet<usize>,last:Instant,peers:HashMap<usize,Value>}
pub struct Engine{session:Session,root:PathBuf,network:NetworkOptions,store:Mutex<Store>,started:Instant,limits:Mutex<SpeedLimits>,tuning:Mutex<Tuning>}
fn hex(bytes:&[u8])->String{bytes.iter().map(|b|format!("{b:02x}")).collect()}
fn keys(info:&rlibtorrent::InfoHash)->Vec<String>{
    info.v1().map(|v|hex(v.as_ref())).into_iter().chain(info.v2().map(|v|hex(v.as_ref()))).collect()
}
// libtorrent file_flags_t: bit 0 denotes a synthetic padding file.
fn visible_indices(info:&TorrentInfo)->Vec<usize>{info.files().iter().enumerate().filter_map(|(i,f)|(f.flags&1==0).then_some(i)).collect()}
fn expand_priorities(info:&TorrentInfo,logical:&[u8])->Result<Vec<u8>>{let indices=visible_indices(info);ensure!(logical.len()==indices.len()&&logical.iter().all(|p|*p<=7),"invalid priorities");let mut full=vec![0;info.files().len()];for(i,p)in indices.into_iter().zip(logical.iter()){full[i]=*p;}Ok(full)}
fn rates(l:SpeedLimits)->Result<(i32,i32)>{
    l.config()?;Ok((i32::try_from(l.download_kib as u64*1024).context("native limit exceeds signed range")?,i32::try_from(l.upload_kib as u64*1024).context("native limit exceeds signed range")?))
}
fn configure_limits(p:&mut SettingsPack,l:SpeedLimits)->Result<()>{let(d,u)=rates(l)?;p.set_int(settings::ints::DOWNLOAD_RATE_LIMIT,d.into())?;p.set_int(settings::ints::UPLOAD_RATE_LIMIT,u.into())?;Ok(())}
fn configure(p:&mut AddTorrentParams,folder:&Path,paused:bool,l:SpeedLimits,n:NetworkOptions)->Result<()>{
    p.set_save_path(folder.to_str().context("non UTF-8 path")?)?;
    let mut flags=p.flags()&!TorrentFlags::AUTO_MANAGED;
    if paused{flags|=TorrentFlags::PAUSED}else{flags=flags&!TorrentFlags::PAUSED}
    if n.disable_dht{flags|=TorrentFlags::DISABLE_DHT;}
    if !n.enable_lsd{flags|=TorrentFlags::DISABLE_LSD;}
    p.set_flags(flags);
    if n.disable_trackers{
        // Resume and metainfo may contain tracker URLs; do not silently enable them.
        ensure!(p.trackers().is_empty(),"tracker-bearing source is forbidden with --disable-trackers");
        p.set_flags(p.flags()|TorrentFlags::OVERRIDE_TRACKERS);
    }
    let(d,u)=rates(l)?;p.set_limits(u,d,n.peer_limit.map(|v|v as i32).unwrap_or(-1),-1);
    Ok(())
}
fn source_params(magnet:Option<String>,bytes:Option<Vec<u8>>)->Result<AddTorrentParams>{
    match(magnet,bytes){
        (Some(m),None)=>{ensure!(m.starts_with("magnet:?")&&m.len()<=16384,"invalid magnet");Ok(AddTorrentParams::from_magnet(&m)?)},
        (None,Some(b))=>{ensure!(!b.is_empty()&&b.len()<=4*1024*1024,"invalid metadata size");let info=TorrentInfo::from_bytes(&b)?;for file in info.files(){ensure!(file.flags&8==0,"symlink metainfo unsupported");}Ok(AddTorrentParams::from_bytes(&b)?)},
        _=>anyhow::bail!("exactly one source required"),
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq,serde::Serialize,serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceSettings{#[serde(default)]pub adaptive:bool,pub disk_queue_mib:u32,pub aio_threads:u32,pub hashing_threads:u32,pub file_pool_size:u32,pub connections_limit:u32}
impl Default for PerformanceSettings{fn default()->Self{Self{adaptive:false,disk_queue_mib:64,aio_threads:2,hashing_threads:2,file_pool_size:100,connections_limit:200}}}
impl PerformanceSettings{
    pub fn validate(self)->Result<()>{ensure!((4..=256).contains(&self.disk_queue_mib)&&(1..=16).contains(&self.aio_threads)&&(1..=16).contains(&self.hashing_threads)&&(16..=2048).contains(&self.file_pool_size)&&(20..=5000).contains(&self.connections_limit),"invalid native tuning");Ok(())}
}
struct Tuning{ceiling:PerformanceSettings,effective:PerformanceSettings,last:Instant}
impl Default for Tuning{fn default()->Self{Self{ceiling:Default::default(),effective:Default::default(),last:Instant::now()}}}
fn adaptive_settings(base:PerformanceSettings,active:usize,rate_mib:f64)->PerformanceSettings{
    if !base.adaptive{return base}
    let mut s=base;
    // User values are ceilings. Leave connection limits untouched to avoid disconnecting peers.
    let (disk,workers,files)=if active==0{(8,1,32)}else if active<=3&&rate_mib<20.0{(32,2,128)}else if active<=12&&rate_mib<80.0{(64,4,256)}else{(256,16,2048)};
    s.disk_queue_mib=s.disk_queue_mib.min(disk);s.aio_threads=s.aio_threads.min(workers);s.hashing_threads=s.hashing_threads.min(workers);s.file_pool_size=s.file_pool_size.min(files);s
}
impl Engine{
    fn apply_performance(&self,s:PerformanceSettings)->Result<()>{
        s.validate()?;let mut p=SettingsPack::new();p.clear();
        for(k,v)in [(settings::ints::MAX_QUEUED_DISK_BYTES,i64::from(s.disk_queue_mib)*1048576),(settings::ints::AIO_THREADS,i64::from(s.aio_threads)),(settings::ints::HASHING_THREADS,i64::from(s.hashing_threads)),(settings::ints::FILE_POOL_SIZE,i64::from(s.file_pool_size)),(settings::ints::CONNECTIONS_LIMIT,i64::from(s.connections_limit))]{p.set_int(k,v)?;}
        Ok(self.session.apply_settings(&p)?)
    }
    pub fn performance(&self,s:PerformanceSettings)->Result<()>{
        let mut tuning=self.tuning.lock().map_err(|_|anyhow::anyhow!("tuning lock"))?;
        self.apply_performance(s)?;tuning.ceiling=s;tuning.effective=s;tuning.last=Instant::now();Ok(())
    }
    pub fn adapt(&self,rows:&[Torrent])->Result<()>{
        let mut tuning=self.tuning.lock().map_err(|_|anyhow::anyhow!("tuning lock"))?;
        if !tuning.ceiling.adaptive||tuning.last.elapsed()<Duration::from_secs(30){return Ok(())}
        let active=rows.iter().filter(|r|!r.paused&&r.stats["state"]=="live").count();
        let rate=rows.iter().filter_map(|r|r.stats["live"]["download_speed"]["mbps"].as_f64()).sum::<f64>();
        let next=adaptive_settings(tuning.ceiling,active,rate);
        if next!=tuning.effective{self.apply_performance(next)?;tuning.effective=next;}
        tuning.last=Instant::now();Ok(())
    }
    pub fn effective_performance(&self)->Result<PerformanceSettings>{Ok(self.tuning.lock().map_err(|_|anyhow::anyhow!("tuning lock"))?.effective)}
    pub fn reannounce(&self,id:usize)->Result<()>{ensure!(!self.network.disable_trackers,"trackers disabled");let s=self.lock()?;s.handles.get(&id).context("torrent not found")?.force_reannounce(0,-1)?;Ok(())}
    pub fn connect_manual_peer(&self,id:usize,address:std::net::SocketAddr)->Result<()>{
        let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;
        let info=h.torrent_info()?.context("metadata unavailable")?;ensure!(!info.is_private(),"manual peers forbidden on private torrents");
        h.connect_peer(&address.ip().to_string(),address.port(),0,0)?;Ok(())
    }
    pub async fn open(root:PathBuf,state:PathBuf,limits:SpeedLimits,network:NetworkOptions)->Result<Self>{
        std::fs::create_dir_all(&state)?;
        let db=Connection::open(state.join("native.sqlite"))?;
        db.execute_batch("PRAGMA journal_mode=WAL;")?;init_store(&db)?;
        let mut p=SettingsPack::new();
        let listen=if network.peer_port==0{"127.0.0.1:0".to_owned()}else if network.ipv4_only{format!("0.0.0.0:{}",network.peer_port)}else{format!("0.0.0.0:{0},[::]:{0}",network.peer_port)};
        p.set_str(settings::strings::LISTEN_INTERFACES,&listen)?;
        for (k,v) in [(settings::bools::ENABLE_DHT,!network.disable_dht),(settings::bools::ENABLE_LSD,network.enable_lsd),(settings::bools::ENABLE_UPNP,false),(settings::bools::ENABLE_NATPMP,false),(settings::bools::ENABLE_INCOMING_TCP,network.peer_port!=0),(settings::bools::ENABLE_INCOMING_UTP,network.peer_port!=0),(settings::bools::SSRF_MITIGATION,true)]{p.set_bool(k,v)?;}
        p.set_int(settings::ints::ALERT_MASK,i64::from(AlertCategory::ALL.bits()))?;
        configure_limits(&mut p,limits)?;
        let session=Session::new(&p)?;
        let mut handles=HashMap::new();let mut hashes=HashMap::new();let mut by_hash=HashMap::new();let mut unresolved=HashSet::new();
        {
            let mut q=db.prepare("SELECT id,hash,magnet,meta,folder,paused,down,up,resume,file_priorities FROM transfers")?;
            let rows=q.query_map([],|r|Ok((r.get::<_,usize>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,Option<Vec<u8>>>(3)?,r.get::<_,String>(4)?,r.get::<_,bool>(5)?,r.get::<_,u32>(6)?,r.get::<_,u32>(7)?,r.get::<_,Option<Vec<u8>>>(8)?,r.get::<_,Option<String>>(9)?)))?;
            for row in rows{
                let(id,hash,magnet,meta,folder,paused,down,up,resume,priorities)=row?;
                let folder=PathBuf::from(folder).canonicalize()?;
                ensure!(folder.starts_with(&root),"stored download path is outside root");
                let mut a=match resume{Some(b)=>AddTorrentParams::from_resume_data(&b)?,None=>source_params(magnet,meta)?};
                let info=a.info_hash();let hash_matches=info.v1().is_some_and(|v|hex(v.as_ref())==hash)||info.v2().is_some_and(|v|hex(v.as_ref())==hash);ensure!(hash_matches,"resume hash mismatch");
                configure(&mut a,&folder,paused,SpeedLimits{download_kib:down,upload_kib:up},network)?;
                if let Some(raw)=priorities{let logical:Vec<u8>=serde_json::from_str(&raw)?;let info=a.torrent_info().context("stored priorities require metadata")?;a.set_file_priorities(&expand_priorities(&info,&logical)?);}
                for k in keys(&info){ensure!(by_hash.insert(k,id).is_none(),"duplicate stored info hash");}if a.torrent_info().is_none(){unresolved.insert(id);}handles.insert(id,session.add_torrent(&a)?);hashes.insert(id,hash);
            }
        }
        Ok(Self{session,root,network,store:Mutex::new(Store{db,handles,hashes,by_hash,unresolved,flush_pending:HashMap::new(),flushed:HashSet::new(),requested:HashSet::new(),last:Instant::now(),peers:HashMap::new()}),started:Instant::now(),limits:Mutex::new(limits),tuning:Mutex::new(Tuning::default())})
    }
    fn lock(&self)->Result<std::sync::MutexGuard<'_,Store>>{self.store.lock().map_err(|_|anyhow::anyhow!("native engine lock poisoned"))}
    fn drain(&self,s:&mut Store)->Result<()>{
        for alert in self.session.pop_alerts(){
            let id=alert.torrent.as_ref().and_then(|h|h.info_hash().ok()).and_then(|hash|{
                let aliases=keys(&hash);
                let id=aliases.iter().find_map(|k|s.by_hash.get(k).copied());
                if let Some(id)=id{for k in aliases{s.by_hash.entry(k).or_insert(id);}}
                id
            });
            if let Some(id)=id{
                match alert.type_name(){
                    Some("cache_flushed_alert")=>{if s.flush_pending.remove(&id).is_some(){s.flushed.insert(id);}},
                    Some("file_error_alert")=>{s.flush_pending.remove(&id);s.flushed.remove(&id);},
                    _=>{}
                }
            }
            match alert.kind{
                AlertKind::SaveResumeData{params}=>{if let Some(id)=id{s.db.execute("UPDATE transfers SET resume=?1 WHERE id=?2",params![params.write_resume_data()?,id])?;s.requested.remove(&id);}},
                AlertKind::SaveResumeDataFailed{..}=>{if let Some(id)=id{s.requested.remove(&id);}},
                AlertKind::PeerInfoList{peers}=>{if let Some(id)=id{let map:serde_json::Map<String,Value>=peers.into_iter().map(|p|(format!("[{}]:{}",p.ip,p.port),json!({"client":p.client,"download_bps":p.payload_down_speed,"upload_bps":p.payload_up_speed,"total_download":p.total_download,"total_upload":p.total_upload}))).collect();s.peers.insert(id,json!({"peers":map}));}},
                _=>{}
            }
        }
        Ok(())
    }
    fn request_saves(&self,s:&mut Store)->Result<()>{
        for(id,h)in &s.handles{if !s.requested.contains(id){h.save_resume_data(ResumeDataFlags::SAVE_INFO_DICT|ResumeDataFlags::FLUSH_DISK_CACHE)?;s.requested.insert(*id);}}
        Ok(())
    }
    pub fn checkpoint(&self)->Result<()>{
        let mut s=self.lock()?;self.drain(&mut s)?;
        // Completion is not published before the native disk cache is released.
        // This is especially important for ordinary Win32 reads of memory-mapped files.
        let states:Vec<_>=s.handles.iter().filter_map(|(id,h)|h.status().ok().map(|v|(*id,v.is_finished&&v.error_code==0))).collect();
        for (id,finished) in states{
            if !finished{s.flushed.remove(&id);s.flush_pending.remove(&id);continue}
            if s.flushed.contains(&id){continue}
            if s.flush_pending.get(&id).is_some_and(|v|v.elapsed()<Duration::from_secs(15)){continue}
            s.handles[&id].flush_cache()?;
            s.flush_pending.insert(id,Instant::now());
        }
        if s.last.elapsed()>=Duration::from_secs(30){self.request_saves(&mut s)?;s.last=Instant::now();}Ok(())
    }
    pub fn set_limits(&self,limits:SpeedLimits)->Result<()>{
        let mut l=self.limits.lock().map_err(|_|anyhow::anyhow!("limits lock"))?;if *l==limits{return Ok(())}
        let mut p=SettingsPack::new();p.clear();configure_limits(&mut p,limits)?;self.session.apply_settings(&p)?;*l=limits;Ok(())
    }
    pub fn list(&self)->Vec<Torrent>{
        let Ok(s)=self.lock()else{return vec![]};
        s.handles.iter().filter_map(|(id,h)|{
            let t=h.status().ok()?;let hash=s.hashes.get(id)?.clone();let paused=t.flags.contains(TorrentFlags::PAUSED);
            let state=if t.error_code!=0{"error"}else if paused{"paused"}else if !t.has_metadata||format!("{:?}",t.state).starts_with("Checking"){"initializing"}else{"live"};
            let remaining=(t.total_wanted-t.total_wanted_done).max(0);
            let eta=if t.download_payload_rate>0{Some((remaining/t.download_payload_rate as i64) as u64)}else{None};
            Some(Torrent{id:*id,hash,name:Some(t.name),folder:PathBuf::from(t.save_path),paused,stats:json!({"state":state,"finished":t.is_finished&&s.flushed.contains(id)&&t.error_code==0,"disk_flush_pending":t.is_finished&&!s.flushed.contains(id)&&t.error_code==0,"progress_bytes":t.total_wanted_done.max(0),"total_bytes":t.total_wanted.max(0),"uploaded_bytes":t.total_payload_upload.max(0),"lifetime_upload":t.all_time_upload.max(0),"lifetime_download":t.all_time_download.max(0),"seeding_duration":t.seeding_duration.max(0),"error":if t.error_code!=0{Some(t.error)}else{None},"live":if paused{Value::Null}else{json!({"download_speed":{"mbps":t.download_payload_rate as f64/1048576.0},"upload_speed":{"mbps":t.upload_payload_rate as f64/1048576.0},"time_remaining":eta.map(|secs|json!({"duration":{"secs":secs}}))})}})})
        }).collect()
    }
    pub fn session_stats(&self)->Result<Value>{
        let s=self.lock()?;let(mut down,mut up,mut fetched,mut uploaded,mut peers)=(0i64,0i64,0i64,0i64,0i64);
        for h in s.handles.values(){let t=h.status()?;down+=i64::from(t.download_payload_rate);up+=i64::from(t.upload_payload_rate);fetched+=t.total_payload_download;uploaded+=t.total_payload_upload;peers+=i64::from(t.num_peers);}
        Ok(json!({"download_speed":{"mbps":down as f64/1048576.0},"upload_speed":{"mbps":up as f64/1048576.0},"uptime_seconds":self.started.elapsed().as_secs(),"counters":{"fetched_bytes":fetched,"uploaded_bytes":uploaded},"peers":{"total":peers,"live_tcp":null,"live_utp":null,"live_socks":null}}))
    }
    pub async fn add(&self,magnet:Option<String>,bytes:Option<Vec<u8>>,folder:PathBuf,paused:bool,limits:SpeedLimits)->Result<usize>{
        ensure!(folder.canonicalize()?.starts_with(&self.root),"outside download root");
        let mut a=source_params(magnet.clone(),bytes.clone())?;let info=a.info_hash();let hash=info.to_hex();configure(&mut a,&folder,paused,limits,self.network)?;
        let mut s=self.lock()?;
        let aliases=keys(&info);
        if let Some(id)=aliases.iter().find_map(|k|s.by_hash.get(k).copied()){return Ok(id)}
        // A magnet may learn its second hybrid hash after metadata arrives. Refresh only unresolved entries.
        for id in s.unresolved.iter().copied().collect::<Vec<_>>(){
            if let Some(h)=s.handles.get(&id){
                let updated=h.info_hash()?;let discovered=keys(&updated);let resolved=h.torrent_info()?.is_some();
                for k in discovered{s.by_hash.entry(k).or_insert(id);}
                if resolved{s.unresolved.remove(&id);}
            }
        }
        if let Some(id)=aliases.iter().find_map(|k|s.by_hash.get(k).copied()){return Ok(id)}
        let h=self.session.add_torrent(&a)?;
        if let Err(e)=s.db.execute("INSERT INTO transfers(hash,magnet,meta,folder,paused,down,up) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![hash,magnet,bytes,folder.to_str().context("invalid folder")?,paused,limits.download_kib,limits.upload_kib]){
            let _=self.session.remove_torrent(&h,RemoveFlags::NONE);return Err(e.into())
        }
        let id=usize::try_from(s.db.last_insert_rowid())?;for k in aliases{s.by_hash.insert(k,id);}if a.torrent_info().is_none(){s.unresolved.insert(id);}s.handles.insert(id,h);s.hashes.insert(id,hash);Ok(id)
    }
    pub async fn pause(&self,id:usize,paused:bool)->Result<()>{let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;if paused{h.pause()?;}else{h.resume()?;}s.db.execute("UPDATE transfers SET paused=?1 WHERE id=?2",params![paused,id])?;Ok(())}
    pub async fn select(&self,id:usize,ids:Vec<usize>)->Result<()>{
        let mut s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;let info=h.torrent_info()?.context("metadata unavailable")?;
        let n=visible_indices(&info).len();ensure!(!ids.is_empty()&&ids.iter().all(|i|*i<n),"invalid selection");let mut p=vec![0;n];for i in ids{p[i]=4;}h.prioritize_files(&expand_priorities(&info,&p)?)?;s.db.execute("UPDATE transfers SET file_priorities=?1 WHERE id=?2",params![serde_json::to_string(&p)?,id])?;s.flushed.remove(&id);s.flush_pending.remove(&id);Ok(())
    }
    pub fn details(&self,id:usize)->Result<Value>{
        let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;let Some(info)=h.torrent_info()?else{return Ok(json!({"files":null}))};let p=h.file_priorities()?;
        Ok(json!({"limits":{"download_kib":h.download_limit()?.max(0)/1024,"upload_kib":h.upload_limit()?.max(0)/1024},"files":info.files().into_iter().enumerate().filter(|(_,f)|f.flags&1==0).map(|(i,f)|json!({"name":f.path,"length":f.size,"included":p.get(i).copied().unwrap_or(4)>0,"priority":p.get(i).copied()})).collect::<Vec<_>>(),"trackers":h.trackers()?.into_iter().map(|t|json!({"url":t.url,"tier":t.tier})).collect::<Vec<_>>()}))
    }
    pub fn peers(&self,id:usize)->Result<Value>{
        let mut s=self.lock()?;self.drain(&mut s)?;s.peers.remove(&id);s.handles.get(&id).context("torrent not found")?.post_peer_info()?;
        let deadline=Instant::now()+Duration::from_secs(2);while Instant::now()<deadline{self.session.wait_for_alert(Duration::from_millis(100));self.drain(&mut s)?;if let Some(p)=s.peers.remove(&id){return Ok(p)}}
        anyhow::bail!("peer snapshot timed out")
    }
    pub fn change_rates(&self,id:usize,l:SpeedLimits)->Result<()>{let(d,u)=rates(l)?;let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;h.set_download_limit(d)?;h.set_upload_limit(u)?;s.db.execute("UPDATE transfers SET down=?1,up=?2 WHERE id=?3",params![l.download_kib,l.upload_kib,id])?;Ok(())}
    pub fn priorities(&self,id:usize,p:Vec<u8>)->Result<()>{let mut s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;let info=h.torrent_info()?.context("metadata unavailable")?;h.prioritize_files(&expand_priorities(&info,&p)?)?;s.db.execute("UPDATE transfers SET file_priorities=?1 WHERE id=?2",params![serde_json::to_string(&p)?,id])?;s.flushed.remove(&id);s.flush_pending.remove(&id);Ok(())}
    pub fn sequential(&self,id:usize,enabled:bool)->Result<()>{let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;if enabled{h.set_flags(TorrentFlags::SEQUENTIAL_DOWNLOAD)?;}else{h.unset_flags(TorrentFlags::SEQUENTIAL_DOWNLOAD)?;}Ok(())}
    pub fn recheck(&self,id:usize)->Result<()>{let mut s=self.lock()?;s.handles.get(&id).context("torrent not found")?.force_recheck()?;s.flushed.remove(&id);s.flush_pending.remove(&id);Ok(())}
    pub fn trackers(&self,id:usize,items:Vec<(String,u8)>)->Result<()>{ensure!(!self.network.disable_trackers,"trackers disabled");let s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;h.replace_trackers(&items.into_iter().map(|(url,tier)|Tracker{url,tier}).collect::<Vec<_>>())?;Ok(())}
    pub async fn forget(&self,id:usize)->Result<()>{let mut s=self.lock()?;let h=s.handles.get(&id).context("torrent not found")?;self.session.remove_torrent(h,RemoveFlags::NONE)?;s.db.execute("DELETE FROM transfers WHERE id=?1",[id])?;s.handles.remove(&id);s.hashes.remove(&id);s.by_hash.retain(|_,v|*v!=id);s.unresolved.remove(&id);s.flush_pending.remove(&id);s.flushed.remove(&id);s.requested.remove(&id);s.peers.remove(&id);Ok(())}
    pub async fn stop(&self){if let Ok(mut s)=self.lock(){let _=self.drain(&mut s);let _=self.request_saves(&mut s);let deadline=Instant::now()+Duration::from_secs(8);while !s.requested.is_empty()&&Instant::now()<deadline{self.session.wait_for_alert(Duration::from_millis(100));if self.drain(&mut s).is_err(){break}}}}
}

pub fn create_metainfo(path:&Path,format:&str,trackers:Vec<String>,piece_length:u32,private:bool)->Result<(Vec<u8>,String)>{
    use rlibtorrent::{CreateFlags,CreateTorrent};
    ensure!((16384..=16*1024*1024).contains(&piece_length)&&piece_length.is_power_of_two(),"invalid piece size");
    let flags=match format{"v1"=>CreateFlags::V1_ONLY,"v2"=>CreateFlags::V2_ONLY,"hybrid"=>CreateFlags::NONE,_=>anyhow::bail!("invalid format")};
    let mut builder=CreateTorrent::new().piece_size(piece_length as i32).flags(flags).private(private);
    for tracker in trackers{builder=builder.tracker(&tracker)}
    let bytes=builder.build(path)?;
    ensure!(!bytes.is_empty()&&bytes.len()<=4*1024*1024,"metadata too large");
    let info=TorrentInfo::from_bytes(&bytes)?;
    let hash=info.info_hash().to_hex();
    Ok((bytes,hash))
}

#[cfg(test)]mod tests{use super::*;#[test]fn hybrid_padding_is_not_a_user_file(){let d=tempfile::tempdir().unwrap();let path=d.path().join("fixture.bin");std::fs::write(&path,b"hybrid fixture").unwrap();let (b,_)=create_metainfo(&path,"hybrid",vec![],16384,false).unwrap();let info=TorrentInfo::from_bytes(&b).unwrap();assert_eq!(visible_indices(&info).len(),1);let p=expand_priorities(&info,&[7]).unwrap();assert_eq!(p.len(),info.files().len());assert_eq!(p[visible_indices(&info)[0]],7);assert!(expand_priorities(&info,&[8]).is_err());}}

#[cfg(test)]mod tuning_tests{use super::*;#[test]fn bounded_adaptation(){let base=PerformanceSettings{adaptive:true,disk_queue_mib:128,aio_threads:8,hashing_threads:8,file_pool_size:512,connections_limit:500};let idle=adaptive_settings(base,0,0.0);assert_eq!(idle.disk_queue_mib,8);assert_eq!(idle.aio_threads,1);assert_eq!(idle.connections_limit,500);assert_eq!(adaptive_settings(base,50,100.0),base);let manual=PerformanceSettings{adaptive:false,..base};assert_eq!(adaptive_settings(manual,0,0.0),manual);}}
