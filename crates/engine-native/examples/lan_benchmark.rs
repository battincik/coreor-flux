//! Controlled two-machine benchmark. No tracker/DHT/LSD, no internet lookup.
use anyhow::{Context,Result,ensure};
use flux_engine_native::{NativeEngine,Format,create,inspect};
use rlibtorrent::{SettingsPack,settings};
use std::{net::SocketAddr,time::{Instant,Duration},path::{Path,PathBuf},io::{Read,Write}};
fn settings_for(bind:SocketAddr)->Result<SettingsPack>{
    ensure!(!bind.ip().is_unspecified()&&!bind.ip().is_multicast(),"explicit test interface required");
    let mut p=SettingsPack::new();
    p.set_str(settings::strings::LISTEN_INTERFACES,&bind.to_string())?;
    for key in [settings::bools::ENABLE_DHT,settings::bools::ENABLE_LSD,settings::bools::ENABLE_UPNP,settings::bools::ENABLE_NATPMP]{p.set_bool(key,false)?;}
    Ok(p)
}
fn wait(timeout:Duration,mut test:impl FnMut()->bool)->Result<()>{
    let start=Instant::now();while !test(){ensure!(start.elapsed()<timeout,"benchmark timed out");std::thread::sleep(Duration::from_millis(25));}Ok(())
}
fn rss()->String{
    std::fs::read_to_string("/proc/self/status").ok().and_then(|v|v.lines().find(|s|s.starts_with("VmRSS:")).map(str::to_owned)).unwrap_or_else(||"unavailable".into())
}
fn cpu_ticks()->Option<u64>{
    let v=std::fs::read_to_string("/proc/self/stat").ok()?;
    let (_,tail)=v.rsplit_once(')')?;
    let fields:Vec<_>=tail.split_whitespace().collect();
    fields.get(11)?.parse::<u64>().ok()?.checked_add(fields.get(12)?.parse::<u64>().ok()?)
}
fn create_payload(path:&Path,mib:u64)->Result<()>{
    ensure!((256..=16384).contains(&mib),"benchmark payload must be 256–16384 MiB");
    let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut block=vec![0u8;1048576];let mut state=0x7927ba554012beefu64;
    // Deterministic non-sparse pseudo-random fixture; no private/user data.
    for _ in 0..mib{for chunk in block.chunks_exact_mut(8){state^=state<<13;state^=state>>7;state^=state<<17;chunk.copy_from_slice(&state.to_le_bytes());}file.write_all(&block)?;}
    file.sync_all()?;Ok(())
}
fn main()->Result<()>{
    let mut a=std::env::args().skip(1);
    let mode=a.next().context("mode: seed or receive")?;
    let folder=PathBuf::from(a.next().context("new dedicated benchmark directory")?);
    let bind:SocketAddr=a.next().context("explicit local IP:port")?.parse()?;
    let metainfo=PathBuf::from(a.next().context("metainfo path")?);
    ensure!(folder.is_dir(),"create an empty dedicated benchmark directory first");
    ensure!(std::fs::read_dir(&folder)?.next().is_none(),"benchmark directory must be empty");
    let local=settings_for(bind)?;
    let started=Instant::now();let engine=NativeEngine::new(&local)?;wait(Duration::from_secs(5),||engine.port()!=0)?;
    let startup=started.elapsed().as_millis();let initial_rss=rss();
    if mode=="seed"{
        let mib:u64=a.next().context("payload size MiB")?.parse()?;ensure!(a.next().is_none(),"unexpected argument");
        let path=folder.join("flux-benchmark.bin");create_payload(&path,mib)?;
        let meta=create(&path,Format::Hybrid,1024*1024,false,&[],&[])?;
        let mut out=std::fs::OpenOptions::new().write(true).create_new(true).open(&metainfo)?;out.write_all(&meta)?;out.sync_all()?;
        let h=engine.add(&meta,&folder,false)?;wait(Duration::from_secs(600),||h.status().is_ok_and(|s|s.is_seeding))?;
        println!("READY seed={} bytes={} startup_ms={} initial_rss={:?}",SocketAddr::new(bind.ip(),engine.port()),mib*1048576,startup,initial_rss);
        println!("Copy only the generated .torrent to receiver. Press Enter to stop seeding.");
        let mut line=String::new();std::io::stdin().read_line(&mut line)?;
    }else if mode=="receive"{
        let peer:SocketAddr=a.next().context("seed IP:port")?.parse()?;
        ensure!(a.next().is_none()&&peer.port()!=0,"invalid arguments");
        ensure!(!peer.ip().is_unspecified()&&!peer.ip().is_multicast()&&!peer.ip().is_loopback()&&peer.ip()!=bind.ip(),"use a different host on the controlled LAN");
        let mut meta=Vec::new();std::fs::File::open(&metainfo)?.take(4*1024*1024+1).read_to_end(&mut meta)?;
        ensure!(meta.len()<=4*1024*1024,"metainfo too large");
        let info=inspect(&meta)?;let files:Vec<_>=info.files().into_iter().filter(|f|f.flags&1==0).collect();ensure!(files.len()==1&&files[0].path=="flux-benchmark.bin"&&(256*1048576..=16384i64*1048576).contains(&files[0].size),"not a generated benchmark fixture");
        // Reject tracker/webseed-bearing metadata; the harness never discovers public peers.
        let params=rlibtorrent::AddTorrentParams::from_bytes(&meta)?;
        ensure!(params.trackers().is_empty()&&params.url_seeds().is_empty(),"unexpected external sources");
        let h=engine.add(&meta,&folder,false)?;
        let before=cpu_ticks();let start=Instant::now();let mut peak=0i64;
        h.connect_peer(&peer.ip().to_string(),peer.port(),0,0)?;
        wait(Duration::from_secs(1800),||{
            if let Ok(s)=h.status(){peak=peak.max(i64::from(s.download_payload_rate));s.is_finished}else{false}
        })?;
        engine.flush(&h)?;
        let elapsed=start.elapsed().as_secs_f64();let bytes=files[0].size;
        let ticks=cpu_ticks().zip(before).map(|(a,b)|a.saturating_sub(b));
        println!("FLUX_LAN_BENCHMARK bytes={bytes} seconds={elapsed:.3} mbps={:.2} peak_mbps={:.2} startup_ms={startup} cpu_ticks={ticks:?} initial_rss={initial_rss:?} final_rss={:?}",bytes as f64*8.0/elapsed/1e6,peak as f64*8.0/1e6,rss());
        ensure!(std::fs::metadata(folder.join("flux-benchmark.bin"))?.len()==bytes as u64,"payload length mismatch");
        let mut actual=std::fs::File::open(folder.join("flux-benchmark.bin"))?;let mut block=vec![0u8;1048576];let mut state=0x7927ba554012beefu64;
        ensure!(bytes%1048576==0,"unexpected fixture length");
        for _ in 0..bytes/1048576{actual.read_exact(&mut block)?;for chunk in block.chunks_exact(8){state^=state<<13;state^=state>>7;state^=state<<17;ensure!(chunk==state.to_le_bytes(),"fixture content mismatch");}}
        ensure!(actual.read(&mut [0u8;1])?==0,"unexpected trailing data");
        println!("PASS native payload completion and independent byte comparison");
    }else{anyhow::bail!("mode must be seed or receive")}
    Ok(())
}
