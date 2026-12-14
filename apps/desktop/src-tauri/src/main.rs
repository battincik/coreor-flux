//! Development desktop launcher. No remote IPC capabilities are exposed.
use anyhow::{Context,Result,ensure};
use clap::Parser;
use std::{path::PathBuf,process::{Child,Command,Stdio},net::{TcpListener,TcpStream,SocketAddr},sync::{Mutex,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};
use std::io::{BufRead,BufReader,Read,Write};
use tauri::{Manager,WebviewUrl,WebviewWindowBuilder,WindowEvent,RunEvent,menu::{Menu,MenuItem,CheckMenuItem},tray::TrayIconBuilder};

use tauri_plugin_autostart::ManagerExt;

#[derive(Parser)]
struct Args{
    #[arg(long,default_value_t=9091)]port:u16,
    /// Launch this explicit, locally installed fluxd binary; otherwise connect to an existing daemon.
    #[arg(long)]daemon:Option<PathBuf>,
    #[arg(long,requires="daemon")]data:Option<PathBuf>,
    #[arg(long,requires="daemon")]downloads:Option<PathBuf>,
    #[arg(long,requires="daemon")]web:Option<PathBuf>,
    /// Do not stop the managed daemon on desktop exit.
    #[arg(long,requires="daemon")]keep_daemon:bool,
    /// Start hidden in the system tray.
    #[arg(long)]start_hidden:bool,
    /// CI-only qualification; unavailable in the production binary.
    #[cfg(feature="desktop-qualification")]
    #[arg(long)]qualify_desktop:bool,
}
struct Managed{child:Mutex<Option<Child>>,keep:AtomicBool}
impl Managed{
    fn stop(&self){
        if let Ok(mut guard)=self.child.lock(){
            if let Some(mut child)=guard.take(){
                if self.keep.load(Ordering::Acquire){
                    if let Some(mut stdin)=child.stdin.take(){
                        if stdin.write_all(b"DETACH\n").and_then(|_|stdin.flush()).is_ok(){return}
                    }
                    eprintln!("Could not detach managed daemon; shutting it down safely.");
                }
                drop(child.stdin.take());
                let deadline=Instant::now()+Duration::from_secs(15);
                while Instant::now()<deadline{
                    if child.try_wait().ok().flatten().is_some(){return}
                    std::thread::sleep(Duration::from_millis(100));
                }
                eprintln!("Daemon did not finish graceful shutdown; terminating managed child.");
                let _=child.kill();let _=child.wait();
            }
        }
    }
}
impl Drop for Managed{fn drop(&mut self){self.stop();}}
fn reachable(addr:SocketAddr)->bool{
    fn probe(addr:SocketAddr)->Result<bool>{
        let mut socket=TcpStream::connect_timeout(&addr,Duration::from_millis(250))?;
        socket.set_read_timeout(Some(Duration::from_millis(750)))?;
        socket.set_write_timeout(Some(Duration::from_millis(750)))?;
        let request=format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n");
        socket.write_all(request.as_bytes())?;
        let mut response=BufReader::new(socket).take(8192);
        let mut line=String::new();
        response.read_line(&mut line)?;
        ensure!(line.starts_with("HTTP/1.1 200 ")||line.starts_with("HTTP/1.0 200 "),"unexpected HTTP status");
        let mut length:Option<usize>=None;
        loop{
            line.clear();
            ensure!(response.read_line(&mut line)?>0&&line.ends_with("\r\n"),"incomplete status headers");
            if line=="\r\n"{break}
            let (key,value)=line.split_once(':').context("invalid status header")?;
            if key.eq_ignore_ascii_case("content-length"){
                ensure!(length.is_none(),"duplicate content length");
                length=Some(value.trim().parse()?);
            }
            ensure!(!key.eq_ignore_ascii_case("transfer-encoding"),"unsupported transfer encoding");
        }
        let length=length.context("status content length missing")?;
        ensure!(length>0&&length<=4096&&(length as u64)<=response.limit(),"invalid status body size");
        let mut bytes=vec![0;length];response.read_exact(&mut bytes)?;
        let body:serde_json::Value=serde_json::from_slice(&bytes)?;
        Ok(body["product"]=="coreor-flux"&&body["initialized"].is_boolean()&&body["version"].is_string())
    }
    probe(addr).unwrap_or(false)
}
fn show_main(app:&tauri::AppHandle){if let Some(w)=app.get_webview_window("main"){let _=w.show();let _=w.unminimize();let _=w.set_focus();}}
#[cfg(feature="desktop-qualification")]
fn qualify(app:tauri::AppHandle){
    // Real window + native autostart backend in an isolated runner account.
    std::thread::spawn(move||{
        let result=(||->Result<()>{
            let w=app.get_webview_window("main").context("window missing")?;
            ensure!(w.is_visible()?,"window should initially be visible");
            let auto=app.autolaunch();
            ensure!(!auto.is_enabled()?,"qualification requires fresh autostart state");
            let check=(||->Result<()>{auto.enable()?;ensure!(auto.is_enabled()?,"autostart registration failed");Ok(())})();
            let cleanup=auto.disable();
            check?;cleanup?;ensure!(!auto.is_enabled()?,"autostart cleanup failed");
            w.close()?;
            let deadline=Instant::now()+Duration::from_secs(5);
            while w.is_visible()?{ensure!(Instant::now()<deadline,"close did not hide window");std::thread::sleep(Duration::from_millis(50));}
            show_main(&app);
            let deadline=Instant::now()+Duration::from_secs(5);
            while !w.is_visible()?{ensure!(Instant::now()<deadline,"show did not restore window");std::thread::sleep(Duration::from_millis(50));}
            Ok(())
        })();
        match result{Ok(())=>{println!("PASS desktop: OS autostart register/remove, close-to-tray and restore");app.exit(0)},Err(e)=>{eprintln!("Desktop qualification failed: {e:#}");app.exit(1)}}
    });
}
fn launch(args:&Args)->Result<Managed>{
    let addr=SocketAddr::from(([127,0,0,1],args.port));
    ensure!(args.port!=0,"invalid port");
    let state=Managed{child:Mutex::new(None),keep:AtomicBool::new(false)};
    if let Some(binary)=args.daemon.as_ref(){
        ensure!(args.data.is_some()&&args.downloads.is_some()&&args.web.is_some(),"managed mode requires --data, --downloads and --web");
        let binary=binary.canonicalize()?;ensure!(binary.is_file(),"daemon is not a file");
        let check=TcpListener::bind(addr).context("port already occupied; use existing-daemon mode explicitly")?;drop(check);
        let mut command=Command::new(binary);
        command.arg("--port").arg(args.port.to_string()).arg("--data").arg(args.data.as_ref().unwrap()).arg("--downloads").arg(args.downloads.as_ref().unwrap()).arg("--web").arg(args.web.as_ref().unwrap());
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        command.arg("--shutdown-on-stdin-eof").stdin(Stdio::piped());
        *state.child.lock().unwrap()=Some(command.spawn()?);
        let deadline=Instant::now()+Duration::from_secs(15);
        while !reachable(addr){
            if state.child.lock().unwrap().as_mut().unwrap().try_wait()?.is_some(){anyhow::bail!("daemon exited during startup")}
            ensure!(Instant::now()<deadline,"daemon did not listen before startup deadline");
            std::thread::sleep(Duration::from_millis(100));
        }
    }else{ensure!(reachable(addr),"no daemon listening; start fluxd or provide --daemon");}
    state.keep.store(args.keep_daemon,Ordering::Release);
    Ok(state)
}
fn startup_args(args:&Args)->Result<Vec<String>>{
    let mut result=vec!["--port".into(),args.port.to_string(),"--start-hidden".into()];
    for (flag,path) in [("--daemon",&args.daemon),("--data",&args.data),("--downloads",&args.downloads),("--web",&args.web)]{
        if let Some(path)=path{
            let absolute=path.canonicalize()?;
            let value=absolute.to_str().context("autostart requires UTF-8 paths")?;
            ensure!(!value.chars().any(|c|c.is_control()||[34u32,39,36,37,33,38,124,60,62,96,59].contains(&(c as u32))),"unsupported startup path");
            result.extend([flag.to_owned(),value.to_owned()]);
        }
    }
    if args.keep_daemon{result.push("--keep-daemon".into());}
    Ok(result)
}
fn main()->Result<()>{
    let args=Args::parse();let state=launch(&args)?;let url=format!("http://127.0.0.1:{}",args.port);
    let allowed:url::Url=url.parse()?;let hidden=args.start_hidden;
    #[cfg(feature="desktop-qualification")]let qualify_desktop=args.qualify_desktop;
    let startup=startup_args(&args);let registration_allowed=startup.is_ok();
    let app=tauri::Builder::default().plugin(tauri_plugin_autostart::Builder::new().args(startup.unwrap_or_default()).build()).manage(state)
        .setup(move|app|{
            let origin=allowed.origin();
            WebviewWindowBuilder::new(app,"main",WebviewUrl::External(allowed.clone())).title("Coreor Flux").visible(!hidden).inner_size(1200.,800.).min_inner_size(360.,480.)
                .on_navigation(move|u|u.origin()==origin).build()?;
            let show=MenuItem::with_id(app,"show","Open Coreor Flux",true,None::<&str>)?;
            let owned=app.state::<Managed>().child.lock().map(|c|c.is_some()).unwrap_or(false);
            let quit=MenuItem::with_id(app,"quit",if owned{"Exit and stop daemon"}else{"Exit (daemon continues)"},true,None::<&str>)?;
            let detach=MenuItem::with_id(app,"detach","Exit and keep daemon running",owned,None::<&str>)?;
            let auto=CheckMenuItem::with_id(app,"autostart","Start at sign-in",registration_allowed,app.autolaunch().is_enabled().unwrap_or(false),None::<&str>)?;
            let auto_item=auto.clone();
            let menu=if owned{Menu::with_items(app,&[&show,&auto,&detach,&quit])?}else{Menu::with_items(app,&[&show,&auto,&quit])?};
            let mut tray=TrayIconBuilder::new().menu(&menu).tooltip("Coreor Flux").on_menu_event(move|app,event|match event.id().as_ref(){
                "autostart"=>{
                    let manager=app.autolaunch();
                    let result=if auto_item.is_checked().unwrap_or(false){manager.enable()}else{manager.disable()};
                    if let Err(err)=result{eprintln!("Autostart change failed: {err}");}
                    let _=auto_item.set_checked(manager.is_enabled().unwrap_or(false));
                },
                "show"=>show_main(app),
                "detach"=>{app.state::<Managed>().keep.store(true,Ordering::Release);app.exit(0)},
                "quit"=>{app.state::<Managed>().keep.store(false,Ordering::Release);app.exit(0)},_=>{}
            });
            if let Some(icon)=app.default_window_icon(){tray=tray.icon(icon.clone());}
            tray.build(app)?;
            #[cfg(feature="desktop-qualification")]if qualify_desktop{qualify(app.handle().clone());}
            Ok(())
        })
        .on_window_event(|window,event|{if let WindowEvent::CloseRequested{api,..}=event{api.prevent_close();let _=window.hide();}})
        .build(tauri::generate_context!())?;
    app.run(|handle,event|{if matches!(event,RunEvent::Exit){handle.state::<Managed>().stop();}});
    Ok(())
}

#[cfg(test)]mod tests{use super::*;#[test]fn attach_autostart_arguments(){let a=Args::try_parse_from(["flux","--port","9123"]).unwrap();assert_eq!(startup_args(&a).unwrap(),vec!["--port","9123","--start-hidden"]);}}

#[cfg(test)]mod endpoint_tests{
    use super::*;
    fn server(body:&'static str,declared:Option<usize>)->SocketAddr{
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();let addr=listener.local_addr().unwrap();
        std::thread::spawn(move||{
            let(mut stream,_)=listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            {
                let mut reader=BufReader::new(&mut stream);
                loop{let mut line=String::new();if reader.read_line(&mut line).unwrap_or(0)==0||line=="\r\n"{break}}
            }
            let response=format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",declared.unwrap_or(body.len()),body);
            let _=stream.write_all(response.as_bytes());
        });addr
    }
    #[test]fn rejects_unrelated_local_http_service(){assert!(!reachable(server("{\"version\":\"0.1.0\"}",None)));}
    #[test]fn accepts_flux_status(){assert!(reachable(server("{\"product\":\"coreor-flux\",\"version\":\"0.1.0\",\"initialized\":false}",None)));}
    #[test]fn rejects_truncated_status(){assert!(!reachable(server("{\"product\":\"coreor-flux\",\"version\":\"0.1.0\",\"initialized\":false}",Some(1000))));}
    #[test]fn rejects_oversized_status(){assert!(!reachable(server("{}",Some(8193))));}
}
