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
