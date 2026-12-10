//! Development desktop launcher. No remote IPC capabilities are exposed.
use anyhow::{Context,Result,ensure};
use clap::Parser;
use std::{path::PathBuf,process::{Child,Command,Stdio},net::{TcpListener,TcpStream,SocketAddr},sync::Mutex,time::{Duration,Instant}};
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
}
struct Managed{child:Mutex<Option<Child>>,keep:bool}
impl Managed{
    fn stop(&self){
        if let Ok(mut guard)=self.child.lock(){
            if let Some(mut child)=guard.take(){
                if self.keep{return}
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
fn reachable(addr:SocketAddr)->bool{TcpStream::connect_timeout(&addr,Duration::from_millis(200)).is_ok()}
fn launch(args:&Args)->Result<Managed>{
    let addr=SocketAddr::from(([127,0,0,1],args.port));
    ensure!(args.port!=0,"invalid port");
    let state=Managed{child:Mutex::new(None),keep:args.keep_daemon};
    if let Some(binary)=args.daemon.as_ref(){
        ensure!(args.data.is_some()&&args.downloads.is_some()&&args.web.is_some(),"managed mode requires --data, --downloads and --web");
        let binary=binary.canonicalize()?;ensure!(binary.is_file(),"daemon is not a file");
        let check=TcpListener::bind(addr).context("port already occupied; use existing-daemon mode explicitly")?;drop(check);
        let mut command=Command::new(binary);
        command.arg("--port").arg(args.port.to_string()).arg("--data").arg(args.data.as_ref().unwrap()).arg("--downloads").arg(args.downloads.as_ref().unwrap()).arg("--web").arg(args.web.as_ref().unwrap());
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        if args.keep_daemon{command.stdin(Stdio::null());}else{command.arg("--shutdown-on-stdin-eof").stdin(Stdio::piped());}
        *state.child.lock().unwrap()=Some(command.spawn()?);
        let deadline=Instant::now()+Duration::from_secs(15);
        while !reachable(addr){
            if state.child.lock().unwrap().as_mut().unwrap().try_wait()?.is_some(){anyhow::bail!("daemon exited during startup")}
            ensure!(Instant::now()<deadline,"daemon did not listen before startup deadline");
            std::thread::sleep(Duration::from_millis(100));
        }
    }else{ensure!(reachable(addr),"no daemon listening; start fluxd or provide --daemon");}
    Ok(state)
}
fn startup_args(args:&Args)->Result<Vec<String>>{
    let mut result=vec!["--port".into(),args.port.to_string(),"--start-hidden".into()];
    for (flag,path) in [("--daemon",&args.daemon),("--data",&args.data),("--downloads",&args.downloads),("--web",&args.web)]{
        if let Some(path)=path{
            let absolute=path.canonicalize()?;
            let value=absolute.to_str().context("autostart requires UTF-8 paths")?;
            ensure!(!value.chars().any(|c|c.is_control()||matches!(c,'"'|'\''|'
    let args=Args::parse();let state=launch(&args)?;let url=format!("http://127.0.0.1:{}",args.port);
    let allowed:url::Url=url.parse()?;let hidden=args.start_hidden;
    let startup=startup_args(&args);let registration_allowed=startup.is_ok();
    let app=tauri::Builder::default().plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent,Some(startup.unwrap_or_default()))).manage(state)
        .setup(move|app|{
            let origin=allowed.origin();
            WebviewWindowBuilder::new(app,"main",WebviewUrl::External(allowed.clone())).title("Coreor Flux").visible(!hidden).inner_size(1200.,800.).min_inner_size(360.,480.)
                .on_navigation(move|u|u.origin()==origin).build()?;
            let show=MenuItem::with_id(app,"show","Open Coreor Flux",true,None::<&str>)?;
            let quit=MenuItem::with_id(app,"quit","Exit",true,None::<&str>)?;
            let auto=CheckMenuItem::with_id(app,"autostart","Start at sign-in",registration_allowed,app.autolaunch().is_enabled().unwrap_or(false),None::<&str>)?;
            let auto_item=auto.clone();
            let menu=Menu::with_items(app,&[&show,&auto,&quit])?;
            let mut tray=TrayIconBuilder::new().menu(&menu).tooltip("Coreor Flux").on_menu_event(move|app,event|match event.id().as_ref(){
                "autostart"=>{
                    let manager=app.autolaunch();
                    let result=if auto_item.is_checked().unwrap_or(false){manager.enable()}else{manager.disable()};
                    if let Err(err)=result{eprintln!("Autostart change failed: {err}");}
                    let _=auto_item.set_checked(manager.is_enabled().unwrap_or(false));
                },
                "show"=>{if let Some(w)=app.get_webview_window("main"){let _=w.show();let _=w.unminimize();let _=w.set_focus();}},
                "quit"=>app.exit(0),_=>{}
            });
            if let Some(icon)=app.default_window_icon(){tray=tray.icon(icon.clone());}
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window,event|{if let WindowEvent::CloseRequested{api,..}=event{api.prevent_close();let _=window.hide();}})
        .build(tauri::generate_context!())?;
    app.run(|handle,event|{if matches!(event,RunEvent::Exit){handle.state::<Managed>().stop();}});
    Ok(())
}
|'%'|'!'|'&'|'|'|'<'|'>'|'\x60'|';')),"unsupported startup path");
            result.extend([flag.to_owned(),value.to_owned()]);
        }
    }
    if args.keep_daemon{result.push("--keep-daemon".into());}
    Ok(result)
}
fn main()->Result<()>{
    let args=Args::parse();let state=launch(&args)?;let url=format!("http://127.0.0.1:{}",args.port);
    let allowed:url::Url=url.parse()?;
    let app=tauri::Builder::default().manage(state)
        .setup(move|app|{
            let origin=allowed.origin();
            WebviewWindowBuilder::new(app,"main",WebviewUrl::External(allowed.clone())).title("Coreor Flux").inner_size(1200.,800.).min_inner_size(360.,480.)
                .on_navigation(move|u|u.origin()==origin).build()?;
            let show=MenuItem::with_id(app,"show","Open Coreor Flux",true,None::<&str>)?;
            let quit=MenuItem::with_id(app,"quit","Exit",true,None::<&str>)?;
            let menu=Menu::with_items(app,&[&show,&quit])?;
            let mut tray=TrayIconBuilder::new().menu(&menu).tooltip("Coreor Flux").on_menu_event(|app,event|match event.id().as_ref(){
                "show"=>{if let Some(w)=app.get_webview_window("main"){let _=w.show();let _=w.unminimize();let _=w.set_focus();}},
                "quit"=>app.exit(0),_=>{}
            });
            if let Some(icon)=app.default_window_icon(){tray=tray.icon(icon.clone());}
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window,event|{if let WindowEvent::CloseRequested{api,..}=event{api.prevent_close();let _=window.hide();}})
        .build(tauri::generate_context!())?;
    app.run(|handle,event|{if matches!(event,RunEvent::Exit){handle.state::<Managed>().stop();}});
    Ok(())
}

#[cfg(test)]mod tests{use super::*;#[test]fn attach_autostart_arguments(){let a=Args::try_parse_from(["flux","--port","9123"]).unwrap();assert_eq!(startup_args(&a).unwrap(),vec!["--port","9123","--start-hidden"]);}}
