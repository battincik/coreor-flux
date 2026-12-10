//! Explicit opt-in queue. Manually running torrents consume slots but are not preempted.
use flux_engine::Torrent;
use rusqlite::{Connection, params, OptionalExtension};
use serde::{Serialize, Deserialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QueueSettings { pub max_downloads:u32, pub max_seeds:u32 }
impl Default for QueueSettings { fn default()->Self{Self{max_downloads:3,max_seeds:5}} }
impl QueueSettings {pub fn valid(self)->bool{self.max_downloads<=10_000&&self.max_seeds<=10_000}}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership { pub priority:i32 }
impl Membership {pub fn valid(self)->bool{(-10..=10).contains(&self.priority)}}
#[derive(Debug, Clone, Copy)]
pub struct Entry {pub priority:i32,pub order:i64}
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS transfer_queue(seq INTEGER PRIMARY KEY AUTOINCREMENT,hash TEXT UNIQUE NOT NULL,priority INTEGER NOT NULL CHECK(priority BETWEEN -10 AND 10));")
}
pub fn settings(db:&Connection)->anyhow::Result<QueueSettings>{
    let raw:Option<String>=db.query_row("SELECT value FROM settings WHERE key='queue_settings'",[],|r|r.get(0)).optional()?;
    let s:QueueSettings=match raw{Some(v)=>serde_json::from_str(&v)?,None=>QueueSettings::default()};
    anyhow::ensure!(s.valid(),"invalid queue configuration");Ok(s)
}
pub fn save_settings(db:&Connection,s:QueueSettings)->anyhow::Result<()>{
    anyhow::ensure!(s.valid(),"invalid queue configuration");
    db.execute("INSERT INTO settings(key,value) VALUES('queue_settings',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[serde_json::to_string(&s)?])?;Ok(())
}
pub fn entries(db:&Connection)->rusqlite::Result<HashMap<String,Entry>>{
    let mut q=db.prepare("SELECT hash,priority,seq FROM transfer_queue")?;
    q.query_map([],|r|Ok((r.get(0)?,Entry{priority:r.get(1)?,order:r.get(2)?})))?.collect()
}
pub fn enqueue(db:&Connection,hash:&str,m:Membership)->rusqlite::Result<()>{
    db.execute("INSERT INTO transfer_queue(hash,priority) VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET priority=excluded.priority",params![hash,m.priority])?;Ok(())
}
pub fn remove(db:&Connection,hash:&str)->rusqlite::Result<()>{
    db.execute("DELETE FROM transfer_queue WHERE hash=?1",[hash])?;Ok(())
}
#[derive(Debug,Default,PartialEq,Eq)]
pub struct Plan {pub pause:Vec<usize>,pub start:Vec<usize>}
pub fn plan(torrents:&[Torrent],queue:&HashMap<String,Entry>,s:QueueSettings)->Plan{
    let mut out=Plan::default();
    for (finished,limit) in [(false,s.max_downloads),(true,s.max_seeds)]{
        let mut jobs:Vec<_>=torrents.iter().filter(|t|t.stats["finished"].as_bool()==Some(finished)&&t.stats["state"]!="error").collect();
        let external=jobs.iter().filter(|t|!t.paused&&!queue.contains_key(&t.hash)).count();
        jobs.retain(|t|queue.contains_key(&t.hash));
        jobs.sort_by_key(|t|{let q=queue[&t.hash];(std::cmp::Reverse(q.priority),q.order,t.id)});
        let capacity=if limit==0{usize::MAX}else{(limit as usize).saturating_sub(external)};
        let selected:HashSet<_>=jobs.iter().take(capacity).map(|t|t.id).collect();
        for t in jobs {if selected.contains(&t.id){if t.paused{out.start.push(t.id)}}else if !t.paused{out.pause.push(t.id)}}
    }
    out
}
#[cfg(test)] mod tests{
    use super::*;
    fn t(id:usize,paused:bool,finished:bool,state:&str)->Torrent{Torrent{id,hash:id.to_string(),name:None,folder:".".into(),paused,stats:serde_json::json!({"finished":finished,"state":state})}}
    fn e(priority:i32,order:i64)->Entry{Entry{priority,order}}
    #[test]fn priority_and_manual_slots(){
        let rows=[t(1,false,false,"live"),t(2,false,false,"live"),t(3,true,false,"paused"),t(4,true,false,"paused")];
        let q=HashMap::from([("2".into(),e(0,1)),("3".into(),e(10,2)),("4".into(),e(10,3))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:2,max_seeds:1}),Plan{pause:vec![2],start:vec![3]});
    }
    #[test]fn separate_seed_slots_and_error(){
        let rows=[t(1,false,true,"live"),t(2,true,true,"paused"),t(3,true,false,"paused"),t(4,true,false,"error")];
        let q=HashMap::from([("1".into(),e(0,1)),("2".into(),e(1,2)),("3".into(),e(0,3)),("4".into(),e(10,4))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:1,max_seeds:1}),Plan{pause:vec![1],start:vec![3,2]});
    }
    #[test]fn unlimited_preserves_manual_pause(){
        let rows=[t(1,true,false,"paused"),t(2,true,false,"paused")];let q=HashMap::from([("2".into(),e(0,1))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:0,max_seeds:0}),Plan{pause:vec![],start:vec![2]});
    }
    #[test]fn sqlite_persistence_and_order(){
        let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);").unwrap();migrate(&db).unwrap();migrate(&db).unwrap();
        save_settings(&db,QueueSettings{max_downloads:2,max_seeds:4}).unwrap();assert_eq!(settings(&db).unwrap().max_downloads,2);
        enqueue(&db,"a",Membership{priority:1}).unwrap();let before=entries(&db).unwrap()["a"].order;
        enqueue(&db,"a",Membership{priority:9}).unwrap();assert_eq!(entries(&db).unwrap()["a"].order,before);
        remove(&db,"a").unwrap();assert!(entries(&db).unwrap().is_empty());
    }
}
