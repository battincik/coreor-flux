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
    pub fn config(self) -> Result<LimitsConfig> {
        fn rate(kib:u32)->Result<Option<NonZeroU32>> {
            ensure!(kib==0 || (64..=4_194_303).contains(&kib), "rate outside supported range");
            Ok(NonZeroU32::new(kib*1024))
        }
        Ok(LimitsConfig{download_bps:rate(self.download_kib)?,upload_bps:rate(self.upload_kib)?})
    }
}
pub struct Engine(Arc<Session>);
impl Engine {
    pub async fn open(root: PathBuf, state: PathBuf, limits: SpeedLimits) -> Result<Self> {
        let opts = SessionOptions {
            persistence: Some(SessionPersistenceConfig::Json { folder: Some(state) }),
            fastresume: true,
            disable_local_service_discovery: true,
            listen: None,
            ratelimits: limits.config()?,
            ..Default::default()
        };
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
    pub fn details(&self, id: usize) -> Result<serde_json::Value> {
        let t = self.0.get(id.into()).context("torrent not found")?;
        let api = librqbit::Api::new(self.0.clone(), None);
        Ok(serde_json::to_value(api.api_torrent_details(t.id().into())?)?)
    }
    // Deliberately keep physical files until platform-safe deletion is implemented.
    pub async fn forget(&self, id: usize) -> Result<()> { self.0.delete(id.into(), false).await?; Ok(()) }
    pub async fn stop(&self) { self.0.stop().await; }
}

#[cfg(test)] mod speed_tests {
    use super::*;
    #[test] fn units_and_unlimited() {let c=SpeedLimits{download_kib:1024,upload_kib:0}.config().unwrap();assert_eq!(c.download_bps.unwrap().get(),1_048_576);assert_eq!(c.upload_bps,None);}
    #[test] fn boundaries() {for n in [1,63,4_194_304,u32::MAX]{assert!(SpeedLimits{download_kib:n,upload_kib:0}.config().is_err());}for n in [64,4_194_303]{assert!(SpeedLimits{download_kib:n,upload_kib:n}.config().is_ok());}}
    #[test] fn rejects_partial_config(){assert!(serde_json::from_str::<SpeedLimits>("{\"download_kib\":0}").is_err());}
}
