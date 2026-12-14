//! Real local BitTorrent transfer, with no external DHT, trackers or port mapping.
use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::time::Duration;
#[tokio::test]
async fn transfers_and_verifies_fixture() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let seed=tempfile::tempdir().unwrap();
        let dest=tempfile::tempdir().unwrap();
        let payload=b"hello";
        std::fs::write(seed.path().join("fixture.bin"),payload).unwrap();
        // Single-file bencoded metainfo, SHA-1 of "hello".
        let mut meta=b"d4:infod6:lengthi5e4:name11:fixture.bin12:piece lengthi16384e6:pieces20:".to_vec();
        meta.extend_from_slice(&[0xaa,0xf4,0xc6,0x1d,0xdc,0xc5,0xe8,0xa2,0xda,0xbe,0xde,0x0f,0x3b,0x48,0x2c,0xd9,0xae,0xa9,0x43,0x4d]);
        meta.extend_from_slice(b"ee");
        let seeder=Session::new_with_opts(seed.path().to_owned(),SessionOptions{
            dht:None, disable_trackers:true, disable_local_service_discovery:true,
            listen:Some(ListenerOptions{listen_addr:"127.0.0.1:0".parse().unwrap(),enable_upnp_port_forwarding:false,..Default::default()}),
            ..Default::default()
        }).await.unwrap();
        let s=seeder.add_torrent(AddTorrent::from_bytes(meta.clone()),Some(AddTorrentOptions{overwrite:true,..Default::default()})).await.unwrap().into_handle().unwrap();
        s.wait_until_completed().await.unwrap();
        let peer=seeder.listen_addr().unwrap();
        let leecher=Session::new_with_opts(dest.path().to_owned(),SessionOptions{
            dht:None,disable_trackers:true,disable_local_service_discovery:true,listen:None,..Default::default()
        }).await.unwrap();
        let t=leecher.add_torrent(AddTorrent::from_bytes(meta),Some(AddTorrentOptions{initial_peers:Some(vec![peer]),..Default::default()})).await.unwrap().into_handle().unwrap();
        t.wait_until_completed().await.unwrap();
        assert_eq!(std::fs::read(dest.path().join("fixture.bin")).unwrap(),payload);
        leecher.stop().await;seeder.stop().await;
    }).await.expect("local transfer exceeded 60 seconds");
}
