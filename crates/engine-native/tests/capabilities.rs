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
fn until(mut f:impl FnMut()->bool){let start=Instant::now();while !f(){assert!(start.elapsed()<Duration::from_secs(60),"operation timed out");std::thread::sleep(Duration::from_millis(100));}}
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
    assert_eq!(std::fs::read(dest.join("fixture.bin")).unwrap(),payload);
    b.rates(&h,128*1024,64*1024).unwrap();until(||h.download_limit().ok()==Some(128*1024)&&h.upload_limit().ok()==Some(64*1024));
    b.sequential(&h,true).unwrap();until(||h.flags().is_ok_and(|f|f.contains(TorrentFlags::SEQUENTIAL_DOWNLOAD)));
    h.pause().unwrap();until(||h.flags().is_ok_and(|f|f.contains(TorrentFlags::PAUSED)));
    b.forget(&h).unwrap();assert_eq!(std::fs::read(dest.join("fixture.bin")).unwrap(),payload);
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
    s.set_read_timeout(Some(Duration::from_secs(5)))?;s.set_write_timeout(Some(Duration::from_secs(5)))?;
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
    until(||h.status().is_ok_and(|s|s.is_finished));assert_eq!(std::fs::read(dest.join("fixture.bin")).unwrap(),payload);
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
    let leecher=NativeEngine::new(&local(false)).unwrap();let t=leecher.add(&metainfo,&dst,false).unwrap();
    let started=Instant::now();t.connect_peer("127.0.0.1",seeder.port(),0,0).unwrap();
    until(||t.status().is_ok_and(|s|s.is_finished));let elapsed=started.elapsed().as_secs_f64();
    let mut actual=std::fs::File::open(dst.join("benchmark.bin")).unwrap();let mut buf=vec![0u8;block.len()];
    for _ in 0..SIZE/block.len(){actual.read_exact(&mut buf).unwrap();assert_eq!(buf,block);}
    assert_eq!(actual.read(&mut [0u8;1]).unwrap(),0);
    println!("FLUX_BENCHMARK bytes={SIZE} seconds={elapsed:.3} throughput_mib_s={:.2}",SIZE as f64/1048576.0/elapsed);
    // CI loopback is not a physical gigabit NIC benchmark; no artificial speed gate.
    leecher.recheck(&t).unwrap();
    until(||t.status().is_ok_and(|s|s.is_finished));
}
