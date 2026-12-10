//! Qualification adapter for the missing mandatory V1 capabilities.
//! The production adapter lives in flux-engine; this crate independently qualifies protocols.
// OpenSSL static builds use Windows CryptoAPI, Event Log and User32.
// Keep the dependency at the Rust crate boundary so downstream binaries link too.
#[cfg(target_os="windows")]
#[link(name="advapi32")]
#[link(name="user32")]
unsafe extern "system" {}
use anyhow::{Result,ensure,Context};
use rlibtorrent::{AddTorrentParams,CreateFlags,CreateTorrent,Session,SettingsPack,TorrentHandle,TorrentFlags,TorrentInfo,RemoveFlags,settings};
use std::path::Path;

#[derive(Clone,Copy,Debug)]
pub enum Format{V1,V2,Hybrid}
pub fn create(path:&Path,format:Format,piece_size:i32,private:bool,trackers:&[String],web_seeds:&[String])->Result<Vec<u8>>{
    ensure!((16384..=16*1024*1024).contains(&piece_size)&&(piece_size as u32).is_power_of_two(),"invalid piece size");
    let flags=match format{Format::V1=>CreateFlags::V1_ONLY,Format::V2=>CreateFlags::V2_ONLY,Format::Hybrid=>CreateFlags::NONE};
    let mut b=CreateTorrent::new().piece_size(piece_size).flags(flags).private(private);
    for t in trackers{b=b.tracker(t);}
    for seed in web_seeds{b=b.web_seed(seed);}
    Ok(b.build(path)?)
}
pub fn inspect(bytes:&[u8])->Result<TorrentInfo>{Ok(TorrentInfo::from_bytes(bytes)?)}
/// Wait for native disk cache release before an independent filesystem read.
pub fn flush_completed(session:&Session,h:&TorrentHandle)->Result<()>{
    use std::time::{Instant,Duration};
    let hash=h.info_hash()?;
    session.pop_alerts();
    h.flush_cache()?;
    let deadline=Instant::now()+Duration::from_secs(15);
    while Instant::now()<deadline{
        session.wait_for_alert(Duration::from_millis(100));
        for alert in session.pop_alerts(){
            if !alert.torrent.as_ref().is_some_and(|t|t.info_hash().is_ok_and(|v|v==hash)){continue}
            if alert.type_name()==Some("file_error_alert"){anyhow::bail!("native file error during flush: {}",alert.message)}
            if alert.type_name()==Some("cache_flushed_alert"){ensure!(h.status()?.error_code==0,"native disk error");return Ok(())}
        }
    }
    anyhow::bail!("native disk cache flush acknowledgement timed out")
}
pub struct NativeEngine{session:Session}
impl NativeEngine{
    pub fn new(settings:&SettingsPack)->Result<Self>{Ok(Self{session:Session::new(settings)?})}
    pub fn add(&self,bytes:&[u8],folder:&Path,paused:bool)->Result<TorrentHandle>{
        let params=AddTorrentParams::from_bytes(bytes)?;self.add_params(params,folder,paused)
    }
    pub fn magnet(&self,uri:&str,folder:&Path,paused:bool)->Result<TorrentHandle>{
        ensure!(uri.starts_with("magnet:?")&&uri.len()<=16384,"invalid magnet");
        self.add_params(AddTorrentParams::from_magnet(uri)?,folder,paused)
    }
    fn add_params(&self,mut p:AddTorrentParams,folder:&Path,paused:bool)->Result<TorrentHandle>{
        p.set_save_path(folder.to_str().context("non UTF-8 path")?)?;
        let mut flags=p.flags() & !TorrentFlags::AUTO_MANAGED;
        if paused{flags |= TorrentFlags::PAUSED}else{flags=flags & !TorrentFlags::PAUSED}
        p.set_flags(flags);
        Ok(self.session.add_torrent(&p)?)
    }
    pub fn flush(&self,h:&TorrentHandle)->Result<()>{flush_completed(&self.session,h)}
    pub fn port(&self)->u16{self.session.listen_port()}
    pub fn forget(&self,h:&TorrentHandle)->Result<()>{Ok(self.session.remove_torrent(h,RemoveFlags::NONE)?)}
    pub fn rates(&self,h:&TorrentHandle,down:i32,up:i32)->Result<()>{
        ensure!(down>=0&&up>=0,"negative rate");
        h.set_download_limit(down)?;h.set_upload_limit(up)?;Ok(())
    }
    pub fn priorities(&self,h:&TorrentHandle,priorities:&[u8])->Result<()>{
        let info=h.torrent_info()?.context("metadata unavailable")?;
        ensure!(priorities.len()==info.files().len()&&priorities.iter().all(|&x|x<=7),"invalid priorities");
        h.prioritize_files(priorities)?;Ok(())
    }
    pub fn sequential(&self,h:&TorrentHandle,enabled:bool)->Result<()>{
        if enabled{h.set_flags(TorrentFlags::SEQUENTIAL_DOWNLOAD)?;}else{h.unset_flags(TorrentFlags::SEQUENTIAL_DOWNLOAD)?;}Ok(())
    }
    pub fn recheck(&self,h:&TorrentHandle)->Result<()>{Ok(h.force_recheck()?)}
    pub fn global_rates(&self,down:i64,up:i64)->Result<()>{
        ensure!((0..=i32::MAX as i64).contains(&down)&&(0..=i32::MAX as i64).contains(&up),"invalid global rate");
        let mut p=SettingsPack::new();p.clear();
        p.set_int(settings::ints::DOWNLOAD_RATE_LIMIT,down)?;p.set_int(settings::ints::UPLOAD_RATE_LIMIT,up)?;
        Ok(self.session.apply_settings(&p)?)
    }
}
