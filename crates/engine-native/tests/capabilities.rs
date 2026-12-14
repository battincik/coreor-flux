use flux_engine_native::{NativeEngine,Format,create,inspect};
use rlibtorrent::{SettingsPack,settings,TorrentFlags};
use std::{time::{Duration,Instant},path::Path,io::{BufRead,BufReader,Write},net::{TcpListener,TcpStream}};
fn local(webseed:bool)->SettingsPack{
    let mut p=SettingsPack::new();
    p.set_str(settings::strings::LISTEN_INTERFACES,"127.0.0.1:0").unwrap();
    for key in [settings::bools::ENABLE_DHT,settings::bools::ENABLE_LSD,settings::bools::ENABLE_UPNP,settings::bools::ENABLE_NATPMP]{p.set_bool(key,false).unwrap();}
    p.set_bool(settings::bools::ALLOW_MULTIPLE_CONNECTIONS_PER_IP,true).unwrap();
    // Only the isolated HTTP fixture deliberately permits loopback web seeds.
    if webseed{p.set_bool(settings::bools::SSRF_MITIGATION,false).unwrap();}
    p
}
#[track_caller]
fn until(mut f:impl FnMut()->bool){let start=Instant::now();while !f(){assert!(start.elapsed()<Duration::from_secs(60),"operation timed out");std::thread::sleep(Duration::from_millis(100));}}
fn verify_bytes(path:&Path,expected:&[u8]){
    let actual=std::fs::read(path).unwrap();
    assert_eq!(actual.len(),expected.len(),"payload length mismatch: {}",path.display());
    if let Some(i)=actual.iter().zip(expected).position(|(a,b)|a!=b){panic!("payload mismatch at offset {i}: read {}, expected {} ({})",actual[i],expected[i],path.display());}
}
fn bytes()->Vec<u8>{(0..400_000).map(|i|((i*17+i/16384)%251) as u8).collect()}
fn verify_transfer(format:Format,want_v1:bool,want_v2:bool,magnet:bool){
    let root=tempfile::tempdir().unwrap();
    let seed=root.path().join("seed");let dest=root.path().join("dest");
    std::fs::create_dir(&seed).unwrap();std::fs::create_dir(&dest).unwrap();
    let payload=bytes();let file=seed.join("fixture.bin");std::fs::write(&file,&payload).unwrap();
    let meta=create(&file,format,16384,false,&[],&[]).unwrap();
    let info=inspect(&meta).unwrap();let hashes=info.info_hash();
    assert_eq!(hashes.v1().is_some(),want_v1);assert_eq!(hashes.v2().is_some(),want_v2);
    let a=NativeEngine::new(&local(false)).unwrap();until(||a.port()!=0);
    let seed_handle=a.add(&meta,&seed,false).unwrap();until(||seed_handle.status().is_ok_and(|s|s.is_seeding));
    let b=NativeEngine::new(&local(false)).unwrap();until(||b.port()!=0);
    let h=if magnet{b.magnet(&info.make_magnet_uri(),&dest,false).unwrap()}else{b.add(&meta,&dest,false).unwrap()};
    h.connect_peer("127.0.0.1",a.port(),0,0).unwrap();
    until(||h.status().is_ok_and(|s|s.is_finished));
    b.flush(&h).unwrap();verify_bytes(&dest.join("fixture.bin"),&payload);
    b.rates(&h,128*1024,64*1024).unwrap();until(||h.download_limit().ok()==Some(128*1024)&&h.upload_limit().ok()==Some(64*1024));
    b.sequential(&h,true).unwrap();until(||h.flags().is_ok_and(|f|f.contains(TorrentFlags::SEQUENTIAL_DOWNLOAD)));
    h.pause().unwrap();until(||h.flags().is_ok_and(|f|f.contains(TorrentFlags::PAUSED)));
    b.forget(&h).unwrap();verify_bytes(&dest.join("fixture.bin"),&payload);
}
#[test]fn v2_actual_transfer(){verify_transfer(Format::V2,false,true,false)}
#[test]fn hybrid_magnet_actual_transfer(){verify_transfer(Format::Hybrid,true,true,true)}
#[test]fn v1_actual_transfer(){verify_transfer(Format::V1,true,false,false)}
#[test]fn multi_file_priority(){
    let root=tempfile::tempdir().unwrap();let source=root.path().join("pack");let dest=root.path().join("dest");
    std::fs::create_dir(&source).unwrap();std::fs::create_dir(&dest).unwrap();
    std::fs::write(source.join("a.bin"),bytes()).unwrap();std::fs::write(source.join("b.bin"),bytes()).unwrap();
    let meta=create(&source,Format::V1,16384,false,&[],&[]).unwrap();
    let e=NativeEngine::new(&local(false)).unwrap();let h=e.add(&meta,&dest,true).unwrap();
    e.priorities(&h,&[7,0]).unwrap();until(||h.file_priorities().is_ok_and(|p|p==[7,0]));
    assert!(e.priorities(&h,&[8,0]).is_err());
    e.recheck(&h).unwrap();
}
fn serve(mut s:TcpStream,content:&[u8])->std::io::Result<()>{
    s.set_nonblocking(false)?;s.set_read_timeout(Some(Duration::from_secs(5)))?;s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader=BufReader::new(s.try_clone()?);
    let mut request=String::new();if reader.read_line(&mut request)?==0{return Ok(())}
    let mut range=None;
    loop{let mut h=String::new();if reader.read_line(&mut h)?==0||h.trim().is_empty(){break}
        if let Some(v)=h.to_ascii_lowercase().strip_prefix("range: bytes="){
            if let Some((a,b))=v.trim().split_once('-'){if let Ok(start)=a.parse::<usize>(){range=Some((start,b.parse::<usize>().unwrap_or(content.len()-1).min(content.len()-1)));}}
        }
    }
    let(start,end)=range.unwrap_or((0,content.len()-1));if start>end||end>=content.len(){return Ok(())}
    let body=&content[start..=end];let head=if range.is_some(){format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",content.len(),body.len())}else{format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len())};
    s.write_all(head.as_bytes())?;if !request.starts_with("HEAD "){s.write_all(body)?;}Ok(())
}
#[test]fn webseed_http_only(){
    let root=tempfile::tempdir().unwrap();let source=root.path().join("fixture.bin");let dest=root.path().join("dest");std::fs::create_dir(&dest).unwrap();
    let payload=bytes();std::fs::write(&source,&payload).unwrap();
    let listener=TcpListener::bind("127.0.0.1:0").unwrap();listener.set_nonblocking(true).unwrap();
    let url=format!("http://{}/fixture.bin",listener.local_addr().unwrap());let data=payload.clone();
    let stop=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));let signal=stop.clone();
    let worker=std::thread::spawn(move||{let deadline=Instant::now()+Duration::from_secs(75);while !signal.load(std::sync::atomic::Ordering::Relaxed)&&Instant::now()<deadline{match listener.accept(){Ok((s,_))=>{let _=serve(s,&data);},Err(_)=>std::thread::sleep(Duration::from_millis(20))}}});
    let meta=create(Path::new(&source),Format::V1,16384,false,&[],&[url]).unwrap();
    let e=NativeEngine::new(&local(true)).unwrap();let h=e.add(&meta,&dest,false).unwrap();
    until(||h.status().is_ok_and(|s|s.is_finished));e.flush(&h).unwrap();verify_bytes(&dest.join("fixture.bin"),&payload);
    stop.store(true,std::sync::atomic::Ordering::Relaxed);worker.join().unwrap();
}

#[test]fn sustained_loopback_transfer_benchmark(){
    use std::io::{Read,Write};
    const SIZE:usize=64*1024*1024;
    let root=tempfile::tempdir().unwrap();let src=root.path().join("src");let dst=root.path().join("dst");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let file=src.join("benchmark.bin");
    let mut out=std::fs::File::create(&file).unwrap();
    let block:Vec<u8>=(0..1024*1024).map(|i|((i*17+i/16384)%251) as u8).collect();
    for _ in 0..SIZE/block.len(){out.write_all(&block).unwrap();}out.sync_all().unwrap();drop(out);
    let metainfo=create(&file,Format::Hybrid,256*1024,false,&[],&[]).unwrap();
    let seeder=NativeEngine::new(&local(false)).unwrap();until(||seeder.port()!=0);
    let h=seeder.add(&metainfo,&src,false).unwrap();until(||h.status().is_ok_and(|s|s.is_seeding));
    let leecher=NativeEngine::new(&local(false)).unwrap();until(||leecher.port()!=0);let t=leecher.add(&metainfo,&dst,false).unwrap();
    let started=Instant::now();t.connect_peer("127.0.0.1",seeder.port(),0,0).unwrap();
    until(||t.status().is_ok_and(|s|s.is_finished));leecher.flush(&t).unwrap();let elapsed=started.elapsed().as_secs_f64();
    let mut actual=std::fs::File::open(dst.join("benchmark.bin")).unwrap();let mut buf=vec![0u8;block.len()];
    for _ in 0..SIZE/block.len(){actual.read_exact(&mut buf).unwrap();assert!(buf==block,"benchmark payload block mismatch");}
    assert_eq!(actual.read(&mut [0u8;1]).unwrap(),0);
    println!("FLUX_BENCHMARK bytes={SIZE} seconds={elapsed:.3} throughput_mib_s={:.2}",SIZE as f64/1048576.0/elapsed);
    // CI loopback is not a physical gigabit NIC benchmark; no artificial speed gate.
    leecher.recheck(&t).unwrap();
    until(||t.status().is_ok_and(|s|s.is_finished));
}

fn transport_settings(tcp:bool,utp:bool,ipv6:bool)->SettingsPack{
    let mut p=local(false);
    p.set_str(settings::strings::LISTEN_INTERFACES,if ipv6{"[::1]:0"}else{"127.0.0.1:0"}).unwrap();
    for (key,value) in [(settings::bools::ENABLE_INCOMING_TCP,tcp),(settings::bools::ENABLE_OUTGOING_TCP,tcp),(settings::bools::ENABLE_INCOMING_UTP,utp),(settings::bools::ENABLE_OUTGOING_UTP,utp)]{p.set_bool(key,value).unwrap();}
    p
}
fn transfer_transport(tcp:bool,utp:bool,ipv6:bool){
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("fixture.bin");std::fs::write(&file,&payload).unwrap();
    let meta=create(&file,Format::V1,16384,false,&[],&[]).unwrap();
    let a=NativeEngine::new(&transport_settings(tcp,utp,ipv6)).unwrap();until(||a.port()!=0);
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let b=NativeEngine::new(&transport_settings(tcp,utp,ipv6)).unwrap();until(||b.port()!=0);
    let h=b.add(&meta,&dst,false).unwrap();
    h.connect_peer(if ipv6{"::1"}else{"127.0.0.1"},a.port(),0,0).unwrap();
    until(||h.status().is_ok_and(|s|s.is_finished));
    b.flush(&h).unwrap();verify_bytes(&dst.join("fixture.bin"),&payload);
}
#[test]fn tcp_only_ipv4(){transfer_transport(true,false,false)}
#[test]fn utp_only_ipv4(){transfer_transport(false,true,false)}
#[test]fn tcp_only_ipv6(){transfer_transport(true,false,true)}

#[test]fn private_http_tracker_discovery(){
    use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,AtomicU16,Ordering}};
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("private.bin");std::fs::write(&file,&payload).unwrap();
    let server=TcpListener::bind("127.0.0.1:0").unwrap();server.set_nonblocking(true).unwrap();
    let tracker=format!("http://{}/announce",server.local_addr().unwrap());
    let port=Arc::new(AtomicU16::new(0));let target=port.clone();
    let count=Arc::new(AtomicUsize::new(0));let announcements=count.clone();
    let stop=Arc::new(AtomicBool::new(false));let signal=stop.clone();
    let worker=std::thread::spawn(move||{
        let deadline=Instant::now()+Duration::from_secs(75);
        while !signal.load(Ordering::Relaxed)&&Instant::now()<deadline{
            let Ok((mut socket,_))=server.accept()else{std::thread::sleep(Duration::from_millis(20));continue};
            if socket.set_nonblocking(false).is_err(){continue}
            let _=socket.set_read_timeout(Some(Duration::from_secs(2)));let _=socket.set_write_timeout(Some(Duration::from_secs(2)));
            let mut request=String::new();let mut reader=BufReader::new(&mut socket);
            if reader.read_line(&mut request).is_err(){continue}
            loop{let mut line=String::new();if reader.read_line(&mut line).unwrap_or(0)==0||line=="\r\n"{break}}
            drop(reader);
            let mut body=b"d8:intervali60e5:peers".to_vec();
            let peer=target.load(Ordering::Relaxed);
            if request.starts_with("GET /announce?")&&request.contains("info_hash=")&&request.contains("peer_id="){
                announcements.fetch_add(1,Ordering::Relaxed);
                body.extend_from_slice(b"6:");body.extend_from_slice(&[127,0,0,1]);body.extend_from_slice(&peer.to_be_bytes());
            }else{body.extend_from_slice(b"0:");}
            body.push(b'e');
            let _=write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());let _=socket.write_all(&body);
        }
    });
    let meta=create(&file,Format::V1,16384,true,&[tracker],&[]).unwrap();
    assert!(inspect(&meta).unwrap().is_private());
    let mut p=transport_settings(true,false,false);p.set_bool(settings::bools::SSRF_MITIGATION,false).unwrap();
    let a=NativeEngine::new(&p).unwrap();until(||a.port()!=0);port.store(a.port(),Ordering::Relaxed);
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let b=NativeEngine::new(&p).unwrap();until(||b.port()!=0);let h=b.add(&meta,&dst,false).unwrap();
    // No manual peer, DHT or LSD. The private torrent discovers its seed through HTTP announce.
    until(||h.status().is_ok_and(|s|s.is_finished));
    b.flush(&h).unwrap();verify_bytes(&dst.join("private.bin"),&payload);
    assert!(count.load(Ordering::Relaxed)>=2);
    stop.store(true,Ordering::Relaxed);worker.join().unwrap();
}

#[test]fn udp_tracker_discovery(){
    use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,AtomicU16,Ordering}};
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("udp.bin");std::fs::write(&file,&payload).unwrap();
    let server=std::net::UdpSocket::bind("127.0.0.1:0").unwrap();server.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let tracker=format!("udp://{}/announce",server.local_addr().unwrap());
    let port=Arc::new(AtomicU16::new(0));let target=port.clone();
    let count=Arc::new(AtomicUsize::new(0));let announcements=count.clone();
    let stop=Arc::new(AtomicBool::new(false));let signal=stop.clone();
    let worker=std::thread::spawn(move||{
        let deadline=Instant::now()+Duration::from_secs(75);let mut buf=[0u8;2048];
        while !signal.load(Ordering::Relaxed)&&Instant::now()<deadline{
            let Ok((n,addr))=server.recv_from(&mut buf)else{continue};if n<16{continue}
            let action=u32::from_be_bytes(buf[8..12].try_into().unwrap());let tx=&buf[12..16];
            let mut reply=Vec::new();
            match action{
                0 if buf[..8]==0x41727101980u64.to_be_bytes()=>{reply.extend_from_slice(&0u32.to_be_bytes());reply.extend_from_slice(tx);reply.extend_from_slice(&42u64.to_be_bytes());},
                1 if n>=98&&buf[..8]==42u64.to_be_bytes()=>{announcements.fetch_add(1,Ordering::Relaxed);reply.extend_from_slice(&1u32.to_be_bytes());reply.extend_from_slice(tx);reply.extend_from_slice(&60u32.to_be_bytes());reply.extend_from_slice(&1u32.to_be_bytes());reply.extend_from_slice(&1u32.to_be_bytes());reply.extend_from_slice(&[127,0,0,1]);reply.extend_from_slice(&target.load(Ordering::Relaxed).to_be_bytes());},
                _=>continue
            }
            let _=server.send_to(&reply,addr);
        }
    });
    let meta=create(&file,Format::V1,16384,false,&[tracker],&[]).unwrap();
    let mut p=transport_settings(true,false,false);p.set_bool(settings::bools::SSRF_MITIGATION,false).unwrap();
    let a=NativeEngine::new(&p).unwrap();until(||a.port()!=0);port.store(a.port(),Ordering::Relaxed);
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let b=NativeEngine::new(&p).unwrap();until(||b.port()!=0);let h=b.add(&meta,&dst,false).unwrap();
    until(||h.status().is_ok_and(|s|s.is_finished));b.flush(&h).unwrap();verify_bytes(&dst.join("udp.bin"),&payload);
    assert!(count.load(Ordering::Relaxed)>=2);stop.store(true,Ordering::Relaxed);worker.join().unwrap();
}

// Controlled BEP 5 node: only replies to the exact generated torrent hash.
// The native leecher discovers a real seeder exclusively through DHT, not a manual peer.
#[test]fn dht_fixture_discovery(){
    use rlibtorrent::{Entry,Session};
    use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}};
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("dht.bin");std::fs::write(&file,&payload).unwrap();
    let meta=create(&file,Format::V1,16384,false,&[],&[]).unwrap();
    let info=inspect(&meta).unwrap();let hash=info.info_hash().v1().unwrap().as_ref().to_vec();
    let a=NativeEngine::new(&local(false)).unwrap();until(||a.port()!=0);
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let socket=std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let address=socket.local_addr().unwrap();let mut compact=vec![127,0,0,1];compact.extend_from_slice(&a.port().to_be_bytes());
    let stop=Arc::new(AtomicBool::new(false));let signal=stop.clone();
    let hits=Arc::new(AtomicUsize::new(0));let seen=hits.clone();
    let expected=hash.clone();
    let worker=std::thread::spawn(move||{
        let deadline=Instant::now()+Duration::from_secs(75);let mut buf=[0u8;4096];
        while !signal.load(Ordering::Relaxed)&&Instant::now()<deadline{
            let Ok((n,from))=socket.recv_from(&mut buf)else{continue};
            let Ok(q)=Entry::decode(&buf[..n])else{continue};
            let Some(tx)=q.get("t").cloned()else{continue};
            let Some(kind)=q.get("q").and_then(Entry::as_str)else{continue};
            let mut response=Entry::dict().with("id",Entry::Bytes(vec![0x42;20]));
            if kind=="find_node"{response=response.with("nodes",Entry::Bytes(vec![]));}
            if kind=="get_peers"{
                response=response.with("token",Entry::string("flux-test")).with("nodes",Entry::Bytes(vec![]));
                if q.get("a").and_then(|v|v.get("info_hash")).and_then(Entry::as_bytes)==Some(expected.as_slice()){
                    seen.fetch_add(1,Ordering::Relaxed);
                    response=response.with("values",Entry::List(vec![Entry::Bytes(compact.clone())]));
                }
            }
            let reply=Entry::dict().with("r",response).with("t",tx).with("y",Entry::string("r")).encode();
            let _=socket.send_to(&reply,from);
        }
    });
    let mut p=transport_settings(true,false,false);
    p.set_str(settings::strings::DHT_BOOTSTRAP_NODES,&address.to_string()).unwrap();
    for (k,v) in [(settings::bools::ENABLE_DHT,true),(settings::bools::DHT_RESTRICT_ROUTING_IPS,false),(settings::bools::DHT_RESTRICT_SEARCH_IPS,false),(settings::bools::DHT_ENFORCE_NODE_ID,false),(settings::bools::DHT_IGNORE_DARK_INTERNET,false)]{p.set_bool(k,v).unwrap();}
    let b=Session::new(&p).unwrap();until(||b.is_dht_running());
    b.add_dht_node("127.0.0.1",address.port()).unwrap();
    let mut params=rlibtorrent::AddTorrentParams::from_bytes(&meta).unwrap();
    params.set_save_path(dst.to_str().unwrap()).unwrap();
    params.set_flags(params.flags()&!TorrentFlags::AUTO_MANAGED&!TorrentFlags::PAUSED&!TorrentFlags::DISABLE_DHT);
    let h=b.add_torrent(&params).unwrap();
    let start=Instant::now();let mut last=Instant::now()-Duration::from_secs(5);
    while !h.status().is_ok_and(|s|s.is_finished){
        assert!(start.elapsed()<Duration::from_secs(60),"DHT-only transfer timed out");
        if last.elapsed()>=Duration::from_secs(5){h.force_dht_announce().unwrap();last=Instant::now();}
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(hits.load(Ordering::Relaxed)>0);
    flux_engine_native::flush_completed(&b,&h).unwrap();verify_bytes(&dst.join("dht.bin"),&payload);
    stop.store(true,Ordering::Relaxed);worker.join().unwrap();
}

#[test]fn pex_fixture_discovery(){
    use rlibtorrent::Entry;
    use std::io::Read;
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("pex.bin");std::fs::write(&file,&payload).unwrap();
    let meta=create(&file,Format::V1,16384,false,&[],&[]).unwrap();
    let info=inspect(&meta).unwrap();let hash=info.info_hash().v1().unwrap().as_ref().to_vec();
    let a=NativeEngine::new(&transport_settings(true,false,false)).unwrap();until(||a.port()!=0);
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let listener=TcpListener::bind("127.0.0.1:0").unwrap();listener.set_nonblocking(true).unwrap();
    let relay=listener.local_addr().unwrap();let mut compact=vec![127,0,0,1];compact.extend_from_slice(&a.port().to_be_bytes());
    let sent=Arc::new(AtomicBool::new(false));let marker=sent.clone();
    let stop=Arc::new(AtomicBool::new(false));let signal=stop.clone();
    let worker=std::thread::spawn(move||->std::io::Result<()>{
        let start=Instant::now();
        let mut socket=loop{match listener.accept(){Ok((s,_))=>break s,Err(_) if start.elapsed()<Duration::from_secs(45)=>std::thread::sleep(Duration::from_millis(20)),Err(e)=>return Err(e)}};
        socket.set_nonblocking(false)?;socket.set_nodelay(true)?;socket.set_read_timeout(Some(Duration::from_secs(10)))?;socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut handshake=[0u8;68];socket.read_exact(&mut handshake)?;
        assert_eq!(&handshake[28..48],hash.as_slice());assert_ne!(handshake[25]&0x10,0,"BEP 10 handshake missing");
        let mut response=handshake;response[20..28].fill(0);response[25]=0x10;response[48..68].copy_from_slice(b"-FX0100-PEXFIXTURE12");socket.write_all(&response)?;
        // A well-formed bitfield keeps the connection relevant during extension negotiation.
        // 25 pieces, first piece advertised only; the fixture never serves payload.
        socket.write_all(&[0,0,0,5,5,0x80,0,0,0])?;
        fn extended(socket:&mut TcpStream,id:u8,entry:Entry)->std::io::Result<()>{
            let bytes=entry.encode();let mut frame=((bytes.len()+2)as u32).to_be_bytes().to_vec();frame.extend_from_slice(&[20,id]);frame.extend_from_slice(&bytes);socket.write_all(&frame)
        }
        extended(&mut socket,0,Entry::dict().with("m",Entry::dict().with("ut_pex",Entry::Int(1))).with("p",Entry::Int(i64::from(relay.port()))))?;
        let mut id=None;
        for _ in 0..32{
            let mut len=[0u8;4];socket.read_exact(&mut len)?;let len=u32::from_be_bytes(len)as usize;
            if len==0{continue}assert!(len<=65536);
            let mut body=vec![0;len];socket.read_exact(&mut body)?;
            if body.starts_with(&[20,0]){
                let message=Entry::decode(&body[2..]).unwrap();
                id=message.get("m").and_then(|m|m.get("ut_pex")).and_then(Entry::as_int).and_then(|v|u8::try_from(v).ok()).filter(|v|*v!=0);break
            }
        }
        let id=id.expect("native peer did not negotiate PEX");
        extended(&mut socket,id,Entry::dict().with("added",Entry::Bytes(compact)).with("added.f",Entry::Bytes(vec![2])).with("dropped",Entry::Bytes(vec![])))?;
        marker.store(true,Ordering::Relaxed);
        let start=Instant::now();while !signal.load(Ordering::Relaxed)&&start.elapsed()<Duration::from_secs(60){std::thread::sleep(Duration::from_millis(50));}
        Ok(())
    });
    let b=NativeEngine::new(&transport_settings(true,false,false)).unwrap();until(||b.port()!=0);let h=b.add(&meta,&dst,false).unwrap();
    // The relay has no payload and only advertises the seeder through BEP 11.
    h.connect_peer("127.0.0.1",relay.port(),0,0).unwrap();
    let deadline=Instant::now()+Duration::from_secs(60);
    while !h.status().is_ok_and(|s|s.is_finished){
        assert!(Instant::now()<deadline,"PEX-only transfer timed out; extension sent={}, native status={:?}",sent.load(Ordering::Relaxed),h.status().map(|s|(s.num_peers,s.total_wanted_done,s.error_code)));
        if worker.is_finished(){panic!("PEX relay exited before transfer completion: {:?}",worker.join());}
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(sent.load(Ordering::Relaxed));b.flush(&h).unwrap();verify_bytes(&dst.join("pex.bin"),&payload);
    stop.store(true,Ordering::Relaxed);worker.join().unwrap().unwrap();
}

#[test]
#[ignore="Run explicitly in two isolated Linux Ethernet namespaces"]
fn lsd_fixture_discovery(){
    let address=std::env::var("FLUX_LSD_BIND").expect("isolated interface");
    let role=std::env::var("FLUX_LSD_ROLE").expect("seed or receive");
    let shared=std::path::PathBuf::from(std::env::var("FLUX_LSD_SHARED").expect("fixture directory"));
    let port=if role=="seed"{49151}else{49152};
    let mut p=transport_settings(true,false,false);
    p.set_str(settings::strings::LISTEN_INTERFACES,&format!("{address}:{port}")).unwrap();
    p.set_bool(settings::bools::ENABLE_LSD,true).unwrap();
    let payload=bytes();
    let e=NativeEngine::new(&p).unwrap();until(||e.port()==port);
    if role=="seed"{
        let src=shared.join("seed");std::fs::create_dir(&src).unwrap();
        let file=src.join("lsd.bin");std::fs::write(&file,&payload).unwrap();
        let meta=create(&file,Format::V1,16384,false,&[],&[]).unwrap();
        let info=inspect(&meta).unwrap();let hash:String=info.info_hash().v1().unwrap().as_ref().iter().map(|b|format!("{b:02x}")).collect();
        let seed=e.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
        std::fs::write(shared.join("fixture.torrent"),meta).unwrap();std::fs::write(shared.join("ready"),b"ready").unwrap();
        let sock=std::net::UdpSocket::bind(format!("{address}:0")).unwrap();sock.set_multicast_ttl_v4(1).unwrap();
        let announce=format!("BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: {port}\r\nInfohash: {hash}\r\ncookie: 12345678\r\n\r\n");
        let start=Instant::now();while !shared.join("done").exists(){
            assert!(start.elapsed()<Duration::from_secs(75),"receiver did not complete");
            sock.send_to(announce.as_bytes(),"239.192.152.143:6771").unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }
    }else{
        assert_eq!(role,"receive");
        let dst=shared.join("dest");std::fs::create_dir(&dst).unwrap();
        let meta=std::fs::read(shared.join("fixture.torrent")).unwrap();
        let h=e.add(&meta,&dst,false).unwrap();
        // No direct peer or tracker; the other network namespace advertises via BEP 14.
        let deadline=Instant::now()+Duration::from_secs(60);
        while !h.status().is_ok_and(|s|s.is_finished){
            assert!(Instant::now()<deadline,"LSD-only transfer timed out: {:?}",h.status().map(|s|(s.num_peers,s.total_wanted_done,s.error_code)));
            std::thread::sleep(Duration::from_millis(100));
        }
        e.flush(&h).unwrap();verify_bytes(&dst.join("lsd.bin"),&payload);std::fs::write(shared.join("done"),b"done").unwrap();
    }
}
#[test]
#[ignore="Run explicitly with a generated trusted test CA and HTTPS tracker"]
fn https_tracker_discovery(){
    use std::process::{Command,Stdio,Child};
    struct Server(Child);impl Drop for Server{fn drop(&mut self){let _=self.0.kill();let _=self.0.wait();}}
    let root=tempfile::tempdir().unwrap();let src=root.path().join("seed");let dst=root.path().join("dest");
    std::fs::create_dir(&src).unwrap();std::fs::create_dir(&dst).unwrap();
    let payload=bytes();let file=src.join("tls.bin");std::fs::write(&file,&payload).unwrap();
    let mut p=transport_settings(true,false,false);p.set_bool(settings::bools::VALIDATE_HTTPS_TRACKERS,true).unwrap();p.set_bool(settings::bools::SSRF_MITIGATION,false).unwrap();
    let a=NativeEngine::new(&p).unwrap();until(||a.port()!=0);
    let script=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/https-tracker.py");
    let mut server=Server(Command::new("python3").arg(script).arg(a.port().to_string()).stdout(Stdio::piped()).spawn().unwrap());
    let mut line=String::new();BufReader::new(server.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port:u16=line.trim().parse().expect("HTTPS tracker failed to start");
    let meta=create(&file,Format::V1,16384,true,&[format!("https://127.0.0.1:{port}/announce")],&[]).unwrap();
    let seed=a.add(&meta,&src,false).unwrap();until(||seed.status().is_ok_and(|s|s.is_seeding));
    let b=NativeEngine::new(&p).unwrap();until(||b.port()!=0);let h=b.add(&meta,&dst,false).unwrap();
    until(||h.status().is_ok_and(|s|s.is_finished));
    b.flush(&h).unwrap();verify_bytes(&dst.join("tls.bin"),&payload);
}
