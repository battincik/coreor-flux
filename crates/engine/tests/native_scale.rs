#![cfg(feature="native-engine")]
use flux_engine::{Engine,NetworkOptions,SpeedLimits};
use std::time::Instant;
#[tokio::test]
#[ignore="Executed explicitly by the required Linux native scale CI step"]
async fn ten_thousand_real_native_torrents(){
    let d=tempfile::tempdir().unwrap();let root=d.path().join("downloads");let state=d.path().join("resume");std::fs::create_dir(&root).unwrap();
    let root=root.canonicalize().unwrap();
    let options=NetworkOptions{peer_port:0,disable_dht:true,disable_trackers:true,enable_lsd:false,ipv4_only:true,peer_limit:Some(20)};
    let started=Instant::now();let e=Engine::open(root.clone(),state,SpeedLimits::default(),options).await.unwrap();
    let startup=started.elapsed();let start=Instant::now();
    let rss=||std::fs::read_to_string("/proc/self/status").ok().and_then(|v|v.lines().find(|s|s.starts_with("VmRSS:")).map(str::to_owned)).unwrap_or_default();
    let idle=rss();
    for n in 0..10_000{
        let name=format!("fixture-{n:05}.bin");
        let mut meta=format!("d4:infod6:lengthi5e4:name{}:{}12:piece lengthi16384e6:pieces20:",name.len(),name).into_bytes();
        meta.extend_from_slice(&[0xaa,0xf4,0xc6,0x1d,0xdc,0xc5,0xe8,0xa2,0xda,0xbe,0xde,0x0f,0x3b,0x48,0x2c,0xd9,0xae,0xa9,0x43,0x4d]);meta.extend_from_slice(b"ee");
        let id=e.add(None,Some(meta),root.clone(),true,SpeedLimits::default()).await.unwrap();
        assert_eq!(id,n+1);
    }
    let added=start.elapsed();let start=Instant::now();let rows=e.list();assert_eq!(rows.len(),10_000);assert!(rows.iter().all(|x|x.paused));assert_eq!(rows.iter().map(|x|x.hash.as_str()).collect::<std::collections::HashSet<_>>().len(),10_000);
    println!("FLUX_NATIVE_SCALE records=10000 startup_ms={} add_ms={} list_ms={} idle_rss={:?} loaded_rss={:?}",startup.as_millis(),added.as_millis(),start.elapsed().as_millis(),idle,rss());
    // No peers, no payload downloads. Actual engine handles and SQLite records are created.
    drop(e);
}

#[tokio::test]
#[ignore="Executed explicitly by the required Linux native scale CI step"]
async fn concurrent_transfer_load(){
    use flux_engine::create_native_metainfo;
    use rlibtorrent::{Session,SettingsPack,settings,AddTorrentParams,TorrentFlags};
    fn session()->Session{
        let mut p=SettingsPack::new();p.set_str(settings::strings::LISTEN_INTERFACES,"127.0.0.1:0").unwrap();
        for key in [settings::bools::ENABLE_DHT,settings::bools::ENABLE_LSD,settings::bools::ENABLE_UPNP,settings::bools::ENABLE_NATPMP]{p.set_bool(key,false).unwrap();}
        p.set_bool(settings::bools::ALLOW_MULTIPLE_CONNECTIONS_PER_IP,true).unwrap();
        p.set_int(settings::ints::CONNECTIONS_LIMIT,1000).unwrap();
        Session::new(&p).unwrap()
    }
    async fn wait(mut pred:impl FnMut()->bool){
        let start=Instant::now();while !pred(){assert!(start.elapsed().as_secs()<90,"concurrent transfer timeout");tokio::time::sleep(std::time::Duration::from_millis(50)).await;}
    }
    for count in [1,10,50,100]{
        let d=tempfile::tempdir().unwrap();let src=d.path().join("src");let dst=d.path().join("dst");std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
        let a=session();let b=session();wait(||a.listen_port()!=0).await;
        let data:Vec<u8>=(0..262144).map(|n|(n%251)as u8).collect();
        let mut seeds=Vec::new();let mut receivers=Vec::new();
        for n in 0..count{
            let name=format!("fixture-{n}.bin");let path=src.join(&name);std::fs::write(&path,&data).unwrap();
            let (meta,_)=create_native_metainfo(&path,"v1",vec![],16384,false).unwrap();
            let mut params=AddTorrentParams::from_bytes(&meta).unwrap();
            params.set_save_path(src.to_str().unwrap()).unwrap();params.set_flags(params.flags()&!TorrentFlags::AUTO_MANAGED&!TorrentFlags::PAUSED);
            seeds.push(a.add_torrent(&params).unwrap());
            params.set_save_path(dst.to_str().unwrap()).unwrap();
            receivers.push(b.add_torrent(&params).unwrap());
        }
        wait(||seeds.iter().all(|h|h.status().is_ok_and(|s|s.is_seeding))).await;
        let start=Instant::now();
        for h in &receivers{h.connect_peer("127.0.0.1",a.listen_port(),0,0).unwrap();}
        wait(||receivers.iter().all(|h|h.status().is_ok_and(|s|s.is_finished))).await;
        for h in &receivers{h.flush_cache().unwrap();}
        let deadline=Instant::now()+std::time::Duration::from_secs(15);let mut flushed=std::collections::HashSet::new();
        while flushed.len()<count{
            assert!(Instant::now()<deadline,"parallel disk flush timeout");b.wait_for_alert(std::time::Duration::from_millis(100));
            for a in b.pop_alerts(){if a.type_name()==Some("cache_flushed_alert"){if let Some(h)=a.torrent{flushed.insert(h.info_hash().unwrap().to_hex());}}}
        }
        let elapsed=start.elapsed().as_secs_f64();
        for n in 0..count{assert_eq!(std::fs::read(dst.join(format!("fixture-{n}.bin"))).unwrap(),data);}
        println!("FLUX_PARALLEL_BENCHMARK torrents={count} bytes={} seconds={elapsed:.3} throughput_mib_s={:.2}",count*data.len(),(count*data.len())as f64/1048576.0/elapsed);
    }
}
