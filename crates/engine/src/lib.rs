//! Torrent adapter. The upstream HTTP server is never exposed.
use anyhow::{Context, Result, ensure};
use librqbit::{AddTorrent, AddTorrentOptions, Session, SessionOptions, SessionPersistenceConfig};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use librqbit::limits::LimitsConfig;
use std::{collections::HashSet, path::PathBuf, sync::Arc};

#[derive(Serialize)]
pub struct Torrent {
    pub id: usize,
    pub hash: String,
    pub name: Option<String>,
    pub folder: PathBuf,
    pub paused: bool,
    pub stats: serde_json::Value,
}
/// KiB/s, zero means unlimited. A nonzero rate must accommodate a peer block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedLimits {
    pub download_kib: u32,
    pub upload_kib: u32,
}
impl SpeedLimits {
    pub const MAX_KIB:u32=if cfg!(feature="native-engine"){2_097_151}else{4_194_303};
    pub fn config(self) -> Result<LimitsConfig> {
        fn rate(kib:u32)->Result<Option<NonZeroU32>> {
            ensure!(kib==0 || (64..=SpeedLimits::MAX_KIB).contains(&kib), "rate outside supported range");
            Ok(NonZeroU32::new(kib*1024))
        }
        Ok(LimitsConfig{download_bps:rate(self.download_kib)?,upload_bps:rate(self.upload_kib)?})
    }
}
#[derive(Clone,Copy,Debug)]
pub struct NetworkOptions{
    pub peer_port:u16,pub disable_dht:bool,pub disable_trackers:bool,
    pub enable_lsd:bool,pub ipv4_only:bool,pub peer_limit:Option<usize>,
}
#[cfg(feature="native-engine")]
mod native;
#[cfg(feature="native-engine")]
pub use native::{Engine,PerformanceSettings,create_metainfo as create_native_metainfo,migrate_librqbit};
#[cfg(not(feature="native-engine"))]
pub struct Engine(Arc<Session>);
#[cfg(not(feature="native-engine"))]
impl Engine {
    pub async fn open(root: PathBuf, state: PathBuf, limits: SpeedLimits, network:NetworkOptions) -> Result<Self> {
        let mut opts = SessionOptions {
            persistence: Some(SessionPersistenceConfig::Json { folder: Some(state) }),
            fastresume: true,
            disable_local_service_discovery: !network.enable_lsd,
            disable_trackers:network.disable_trackers,
            ipv4_only:network.ipv4_only,
            peer_limit:network.peer_limit,
            listen: if network.peer_port==0{None}else{Some(librqbit::ListenerOptions{mode:librqbit::ListenerMode::TcpAndUtp,listen_addr:std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED,network.peer_port)),ipv4_only:network.ipv4_only,enable_upnp_port_forwarding:false,..Default::default()})},
            ratelimits: limits.config()?,
            ..Default::default()
        };
        if network.disable_dht{opts.dht=None;}else if let Some(dht)=opts.dht.as_mut(){dht.persistence=None;}
        Ok(Self(Session::new_with_opts(root, opts).await?))
    }
    pub fn set_limits(&self, limits: SpeedLimits) -> Result<()> {
        let c=limits.config()?;
        if self.0.ratelimits.get_download_bps()!=c.download_bps { self.0.ratelimits.set_download_bps(c.download_bps); }
        if self.0.ratelimits.get_upload_bps()!=c.upload_bps { self.0.ratelimits.set_upload_bps(c.upload_bps); }
        Ok(())
    }
    pub fn session_stats(&self) -> Result<serde_json::Value> {
        Ok(serde_json::to_value(librqbit::Api::new(self.0.clone(),None).api_session_stats())?)
    }
    pub fn list(&self) -> Vec<Torrent> {
        self.0.with_torrents(|items| items.map(|(id, t)| Torrent {
            id, hash: t.info_hash().as_string(), name: t.name(), folder: t.output_folder().to_owned(),
            paused: t.is_paused(), stats: serde_json::to_value(t.stats()).unwrap_or_default(),
        }).collect())
    }
    pub async fn add(&self, magnet: Option<String>, bytes: Option<Vec<u8>>, folder: PathBuf, paused: bool, limits: SpeedLimits) -> Result<usize> {
        let add = match (magnet, bytes) {
            (Some(m), None) => { ensure!(m.starts_with("magnet:?") && m.len() <= 16384, "invalid magnet"); AddTorrent::from_url(m) },
            (None, Some(b)) => { ensure!(!b.is_empty() && b.len() <= 4*1024*1024, "invalid metadata size"); AddTorrent::from_bytes(b) },
            _ => anyhow::bail!("exactly one source is required"),
        };
        let opts = AddTorrentOptions { output_folder: Some(folder.to_str().context("non UTF-8 folder")?.to_owned()), paused, overwrite: false, ratelimits: limits.config()?, ..Default::default() };
        Ok(self.0.add_torrent(add, Some(opts)).await?.into_handle().context("no managed torrent")?.id())
    }
    pub async fn pause(&self, id: usize, paused: bool) -> Result<()> {
        let t = self.0.get(id.into()).context("torrent not found")?;
        if paused != t.is_paused() {
            if paused { self.0.pause(&t).await?; } else { self.0.unpause(&t).await?; }
        }
        Ok(())
    }
    pub async fn select(&self, id: usize, ids: Vec<usize>) -> Result<()> {
        ensure!(!ids.is_empty() && ids.len() <= 100_000, "invalid selection");
        let t = self.0.get(id.into()).context("torrent not found")?;
        self.0.update_only_files(&t, &ids.into_iter().collect::<HashSet<_>>()).await?;
        Ok(())
    }
    pub fn peers(&self, id:usize) -> Result<serde_json::Value> {
        let t=self.0.get(id.into()).context("torrent not found")?;
        let api=librqbit::Api::new(self.0.clone(),None);
        if t.is_paused() {return Ok(serde_json::json!({"peers":{}}))}
        Ok(serde_json::to_value(api.api_peer_stats(id.into(),librqbit::http_api_types::PeerStatsFilter::default())?)?)
    }
    pub fn details(&self, id: usize) -> Result<serde_json::Value> {
        let t = self.0.get(id.into()).context("torrent not found")?;
        let api = librqbit::Api::new(self.0.clone(), None);
        Ok(serde_json::to_value(api.api_torrent_details(t.id().into())?)?)
    }
    // Deliberately keep physical files until platform-safe deletion is implemented.
    pub async fn forget(&self, id: usize) -> Result<()> { self.0.delete(id.into(), false).await?; Ok(()) }
    pub async fn stop(&self) { self.0.stop().await; }
    pub fn checkpoint(&self)->Result<()>{Ok(())}
}

#[cfg(test)] mod speed_tests {
    use super::*;
    #[test] fn units_and_unlimited() {let c=SpeedLimits{download_kib:1024,upload_kib:0}.config().unwrap();assert_eq!(c.download_bps.unwrap().get(),1_048_576);assert_eq!(c.upload_bps,None);}
    #[test] fn boundaries() {for n in [1,63,SpeedLimits::MAX_KIB+1,u32::MAX]{assert!(SpeedLimits{download_kib:n,upload_kib:0}.config().is_err());}for n in [64,SpeedLimits::MAX_KIB]{assert!(SpeedLimits{download_kib:n,upload_kib:n}.config().is_ok());}}
    #[test] fn rejects_partial_config(){assert!(serde_json::from_str::<SpeedLimits>("{\"download_kib\":0}").is_err());}
}

/// Create a V1 metainfo file without starting or announcing a torrent.
pub async fn create_single_file(path:&std::path::Path,trackers:Vec<String>,piece_length:u32)->Result<(Vec<u8>,String)>{
    ensure!((16*1024..=16*1024*1024).contains(&piece_length)&&piece_length.is_power_of_two(),"invalid piece size");
    let m=std::fs::metadata(path)?;
    ensure!(m.is_file()&&m.len()>0&&m.len().div_ceil(piece_length as u64)<=100_000,"unsupported file or metadata size");
    let spawner=librqbit::spawn_utils::BlockingSpawner::new(1);
    let result=librqbit::create_torrent(path,librqbit::CreateTorrentOptions{trackers,piece_length:Some(piece_length),..Default::default()},&spawner).await?;
    let bytes=result.as_bytes()?.to_vec();
    ensure!(bytes.len()<=4*1024*1024,"metadata too large");
    Ok((bytes,result.info_hash().as_string()))
}
#[cfg(test)] mod creation_tests {
    use super::*;
    #[tokio::test(flavor="multi_thread",worker_threads=2)] async fn create_valid_torrent(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("fixture.bin");std::fs::write(&path,b"hello").unwrap();
        let (bytes,hash)=create_single_file(&path,vec![],16384).await.unwrap();
        assert_eq!(hash.len(),40);assert!(bytes.windows(20).any(|x|x==[0xaa,0xf4,0xc6,0x1d,0xdc,0xc5,0xe8,0xa2,0xda,0xbe,0xde,0x0f,0x3b,0x48,0x2c,0xd9,0xae,0xa9,0x43,0x4d]));
        assert!(create_single_file(&path,vec![],0).await.is_err());
    }
}
