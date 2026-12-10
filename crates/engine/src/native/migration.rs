//! Offline migration from the pinned librqbit JSON persistence format.
//! No engine or peer connection is started and no payload file is written.
use super::{init_store,hex,params,Connection,TorrentInfo,visible_indices,source_params};
use anyhow::{Result,Context,ensure};
use serde::Deserialize;
use std::{collections::{BTreeMap,HashSet},path::{Path,PathBuf,Component},io::Read};
#[derive(Deserialize)]
struct Legacy{torrents:BTreeMap<usize,Entry>}
#[derive(Deserialize)]
struct Entry{info_hash:String,trackers:HashSet<String>,output_folder:PathBuf,only_files:Option<Vec<usize>>,is_paused:bool}
fn read_bounded(path:&Path,max:u64)->Result<Vec<u8>>{
    ensure!(path.symlink_metadata()?.is_file(),"migration source must be regular file");
    let mut bytes=Vec::new();std::fs::File::open(path)?.take(max+1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64<=max,"migration source exceeds size limit");Ok(bytes)
}
fn safe_rel(path:&Path)->bool{!path.as_os_str().is_empty()&&path.components().all(|c|matches!(c,Component::Normal(_)))}
fn no_symlinks(base:&Path,path:&Path)->Result<()>{
    let mut current=base.to_path_buf();for c in path.components(){
        ensure!(matches!(c,Component::Normal(_)),"invalid payload path");
        current.push(c);
        match current.symlink_metadata(){Ok(m)=>ensure!(!m.file_type().is_symlink(),"symlink payload path"),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>break,Err(e)=>return Err(e.into())}
    }Ok(())
}
/// Build an independent native database, atomically published after all records validate.
/// Caller must hold the exclusive data-directory lock and explicitly select migration.
pub fn migrate_librqbit(root:&Path,state:&Path)->Result<usize>{
    let root=root.canonicalize()?;let root=root.as_path();
    let session=state.join("session.json");
    let legacy:Legacy=match session.symlink_metadata(){
        Ok(_)=>serde_json::from_slice(&read_bounded(&session,64*1024*1024)?)?,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Legacy{torrents:BTreeMap::new()},
        Err(e)=>return Err(e.into())
    };
    ensure!(legacy.torrents.len()<=100_000,"too many records for one migration");
    let dest=state.join("native.sqlite");ensure!(!dest.exists(),"native database exists; aborting to preserve data");
    let temporary=state.join("native-migration.sqlite");
    // create_new prevents overwriting a prior interrupted migration or a symlink.
    let guard=std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    drop(guard);
    let result=(||->Result<usize>{
        let db=Connection::open(&temporary)?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;init_store(&db)?;
        let tx=db.unchecked_transaction()?;
        for(id,e)in &legacy.torrents{
            ensure!(e.is_paused,"pause all legacy torrents before migration");
            ensure!(e.info_hash.len()==40&&e.info_hash.bytes().all(|v|v.is_ascii_hexdigit()&&!v.is_ascii_uppercase()),"invalid legacy hash");
            let folder=e.output_folder.canonicalize()?;
            ensure!(folder.starts_with(root),"download folder outside authorized root");
            let metadata=read_bounded(&state.join(format!("{}.torrent",e.info_hash)),4*1024*1024).context("resolve every magnet's metadata before migration")?;
            let old=librqbit::torrent_from_bytes(&metadata).context("invalid legacy metainfo")?;
            ensure!(old.info_hash.as_string()==e.info_hash,"legacy metainfo hash mismatch");
            let validated=old.info.data.validate()?;
            let old_files:Vec<_>=validated.iter_file_details().map(|d|(d.filename.to_pathbuf(),d.len,d.attrs())).collect();
            let native=TorrentInfo::from_bytes(&metadata)?;
            ensure!(native.info_hash().v1().is_some_and(|v|hex(v.as_ref())==e.info_hash),"native hash mismatch");
            let files=native.files();let indices=visible_indices(&native);
            ensure!(!old_files.iter().any(|(p,_,a)|!safe_rel(p)||a.symlink),"unsafe legacy path");
            ensure!(!files.iter().any(|f|!safe_rel(Path::new(&f.path))||f.flags&8!=0),"unsafe native path");
            let visible:Vec<_>=old_files.iter().enumerate().filter(|(_,(_,_,a))|!a.padding).collect();
            ensure!(visible.len()==indices.len(),"file count changed");
            let matches_at=|base:&Path|->bool{
                indices.iter().zip(visible.iter()).all(|(i,(_, (name,len,_)))|{
                    let f=&files[*i];f.size>=0&&f.size as u64==*len&&base.join(&f.path)==folder.join(name)
                })
            };
            let native_folder=if matches_at(&folder){folder.clone()}else{
                let parent=folder.parent().context("missing parent")?;
                ensure!(parent.starts_with(root)&&matches_at(parent),"native path layout differs; no payload files moved");
                // Avoid escaping a user's individual download root by changing its parent.
                ensure!(folder!=root&&folder.parent()!=Some(root),"cannot broaden personal download scope");
                parent.to_path_buf()
            };
            for i in &indices{no_symlinks(&native_folder,Path::new(&files[*i].path))?;}
            let a=source_params(None,Some(metadata.clone()))?;
            let trackers:HashSet<_>=a.trackers().into_iter().map(|(url,_)|url).collect();
            ensure!(trackers==e.trackers,"tracker configuration differs; resolve it before migration");
            let chosen=e.only_files.as_ref();
            if let Some(ids)=chosen{ensure!(!ids.is_empty()&&ids.iter().all(|i|*i<old_files.len()),"invalid legacy file selection")}
            let priorities:Vec<u8>=visible.iter().map(|(i,_)|if chosen.is_none_or(|ids|ids.contains(i)){4}else{0}).collect();
            ensure!(priorities.iter().any(|v|*v>0),"no selected real files");
            tx.execute("INSERT INTO transfers(id,hash,meta,folder,paused,down,up,file_priorities) VALUES(?1,?2,?3,?4,1,0,0,?5)",params![id,e.info_hash,metadata,native_folder.to_str().context("invalid folder")?,serde_json::to_string(&priorities)?])?;
        }
        tx.commit()?;drop(db);
        std::fs::OpenOptions::new().read(true).write(true).open(&temporary)?.sync_all()?;
        // Same directory, no existing target. The daemon's exclusive lock prevents competing migration.
        ensure!(!dest.exists(),"native database appeared during migration");
        std::fs::rename(&temporary,&dest)?;
        Ok(legacy.torrents.len())
    })();
    if result.is_err(){let _=std::fs::remove_file(&temporary);}
    result
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn migrates_real_v1_metadata_without_touching_payload(){
        let d=tempfile::tempdir().unwrap();let root=d.path().join("downloads");let state=d.path().join("resume");
        std::fs::create_dir(&root).unwrap();std::fs::create_dir(&state).unwrap();
        let file=root.join("data.bin");std::fs::write(&file,b"original payload").unwrap();
        let (meta,hash)=super::super::create_metainfo(&file,"v1",vec![],16384,false).unwrap();
        std::fs::write(state.join(format!("{hash}.torrent")),&meta).unwrap();
        let session=serde_json::json!({"torrents":{"0":{"info_hash":hash,"trackers":[],"output_folder":root,"only_files":[0],"is_paused":true}}});
        let old=serde_json::to_vec(&session).unwrap();std::fs::write(state.join("session.json"),&old).unwrap();
        assert_eq!(migrate_librqbit(&root,&state).unwrap(),1);
        let db=Connection::open(state.join("native.sqlite")).unwrap();
        let row=db.query_row("SELECT id,hash,paused,file_priorities FROM transfers",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,bool>(2)?,r.get::<_,String>(3)?))).unwrap();
        assert_eq!(row,(0,hash,true,"[4]".into()));
        assert_eq!(std::fs::read(file).unwrap(),b"original payload");assert_eq!(std::fs::read(state.join("session.json")).unwrap(),old);
        assert!(migrate_librqbit(&root,&state).is_err());
    }
    #[test]fn missing_metadata_fails_without_publishing(){
        let d=tempfile::tempdir().unwrap();let root=d.path().join("downloads");let state=d.path().join("resume");std::fs::create_dir(&root).unwrap();std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("session.json"),serde_json::to_vec(&serde_json::json!({"torrents":{"0":{"info_hash":"a".repeat(40),"trackers":[],"output_folder":root,"only_files":null,"is_paused":true}}})).unwrap()).unwrap();
        assert!(migrate_librqbit(&root,&state).is_err());assert!(!state.join("native.sqlite").exists());assert!(!state.join("native-migration.sqlite").exists());
    }
}
