//! Explicit opt-in queue. Manually running torrents consume slots but are not preempted.
use flux_engine::Torrent;
use rusqlite::{Connection, params, OptionalExtension};
use serde::{Serialize, Deserialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QueueSettings { pub max_downloads:u32, pub max_seeds:u32, #[serde(default)] pub seed_minutes:u32, #[serde(default)] pub seed_ratio_milli:u32 }
impl Default for QueueSettings { fn default()->Self{Self{max_downloads:3,max_seeds:5,seed_minutes:0,seed_ratio_milli:0}} }
impl QueueSettings {pub fn valid(self)->bool{self.max_downloads<=10_000&&self.max_seeds<=10_000&&self.seed_minutes<=525_600&&self.seed_ratio_milli<=100_000}}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership { pub priority:i32 }
impl Membership {pub fn valid(self)->bool{(-10..=10).contains(&self.priority)}}
#[derive(Debug, Clone, Copy)]
pub struct Entry {pub priority:i32,pub order:i64,pub seed_ms:i64}
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS transfer_queue(seq INTEGER PRIMARY KEY AUTOINCREMENT,hash TEXT UNIQUE NOT NULL,priority INTEGER NOT NULL CHECK(priority BETWEEN -10 AND 10)); CREATE TABLE IF NOT EXISTS queue_seed_time(hash TEXT PRIMARY KEY REFERENCES transfer_queue(hash) ON DELETE CASCADE,elapsed_ms INTEGER NOT NULL DEFAULT 0);")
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
    let mut q=db.prepare("SELECT q.hash,q.priority,q.seq,COALESCE(s.elapsed_ms,0) FROM transfer_queue q LEFT JOIN queue_seed_time s ON s.hash=q.hash")?;
    q.query_map([],|r|Ok((r.get(0)?,Entry{priority:r.get(1)?,order:r.get(2)?,seed_ms:r.get(3)?})))?.collect()
}
pub fn enqueue(db:&Connection,hash:&str,m:Membership)->rusqlite::Result<()>{
    db.execute("INSERT INTO transfer_queue(hash,priority) VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET priority=excluded.priority",params![hash,m.priority])?;Ok(())
}
pub fn remove(db:&Connection,hash:&str)->rusqlite::Result<()>{
    db.execute("DELETE FROM queue_seed_time WHERE hash=?1",[hash])?;db.execute("DELETE FROM transfer_queue WHERE hash=?1",[hash])?;Ok(())
}
/// Sample only continuous live seeding periods. Never count time spent offline.
#[derive(Default)]
pub struct SeedClock{previous:HashSet<String>,last:Option<std::time::Instant>}
impl SeedClock{
    pub fn sample(&mut self,db:&Connection,rows:&[Torrent],q:&HashMap<String,Entry>)->rusqlite::Result<()>{
        let now=std::time::Instant::now();
        let elapsed=self.last.map(|v|now.duration_since(v).as_millis().min(5000) as i64).unwrap_or(0);
        let active:HashSet<_>=rows.iter().filter(|t|!t.paused&&t.stats["state"]=="live"&&t.stats["finished"]==true&&q.contains_key(&t.hash)).map(|t|t.hash.clone()).collect();
        if elapsed>0{let tx=db.unchecked_transaction()?;for hash in active.intersection(&self.previous){
            tx.execute("INSERT INTO queue_seed_time(hash,elapsed_ms) VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET elapsed_ms=MIN(elapsed_ms+excluded.elapsed_ms,31536000000)",params![hash,elapsed])?;
        }tx.commit()?;}
        self.previous=active;self.last=Some(now);Ok(())
    }
}
pub fn seed_limit_reached(t:&Torrent,e:&Entry,s:QueueSettings)->bool{
    if t.stats["finished"]!=true{return false}
    let bytes=t.stats["progress_bytes"].as_u64().unwrap_or(0) as u128;
    let uploaded=t.stats["lifetime_upload"].as_u64().or_else(||t.stats["uploaded_bytes"].as_u64()).unwrap_or(0) as u128;
    (s.seed_minutes>0&&e.seed_ms>=i64::from(s.seed_minutes)*60_000)||
    (s.seed_ratio_milli>0&&bytes>0&&uploaded*1000>=bytes*u128::from(s.seed_ratio_milli))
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
    fn e(priority:i32,order:i64)->Entry{Entry{priority,order,seed_ms:0}}
    #[test]fn priority_and_manual_slots(){
        let rows=[t(1,false,false,"live"),t(2,false,false,"live"),t(3,true,false,"paused"),t(4,true,false,"paused")];
        let q=HashMap::from([("2".into(),e(0,1)),("3".into(),e(10,2)),("4".into(),e(10,3))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:2,max_seeds:1,..Default::default()}),Plan{pause:vec![2],start:vec![3]});
    }
    #[test]fn separate_seed_slots_and_error(){
        let rows=[t(1,false,true,"live"),t(2,true,true,"paused"),t(3,true,false,"paused"),t(4,true,false,"error")];
        let q=HashMap::from([("1".into(),e(0,1)),("2".into(),e(1,2)),("3".into(),e(0,3)),("4".into(),e(10,4))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:1,max_seeds:1,..Default::default()}),Plan{pause:vec![1],start:vec![3,2]});
    }
    #[test]fn unlimited_preserves_manual_pause(){
        let rows=[t(1,true,false,"paused"),t(2,true,false,"paused")];let q=HashMap::from([("2".into(),e(0,1))]);
        assert_eq!(plan(&rows,&q,QueueSettings{max_downloads:0,max_seeds:0,..Default::default()}),Plan{pause:vec![],start:vec![2]});
    }
    #[test]fn seed_policy(){
        let mut row=t(1,false,true,"live");row.stats["progress_bytes"]=serde_json::json!(100);row.stats["uploaded_bytes"]=serde_json::json!(150);
        assert!(seed_limit_reached(&row,&e(0,1),QueueSettings{seed_ratio_milli:1500,..Default::default()}));
        assert!(!seed_limit_reached(&row,&e(0,1),QueueSettings{seed_ratio_milli:1501,..Default::default()}));
        assert!(seed_limit_reached(&row,&Entry{seed_ms:60_000,..e(0,1)},QueueSettings{seed_minutes:1,..Default::default()}));
        row.stats["finished"]=serde_json::json!(false);assert!(!seed_limit_reached(&row,&e(0,1),QueueSettings{seed_ratio_milli:1000,..Default::default()}));
    }
    #[test]fn ten_thousand_queue_plan(){
        let start=std::time::Instant::now();
        let rows:Vec<_>=(0..10_000).map(|id|t(id,true,id%5==0,"paused")).collect();
        let q:HashMap<_,_>=rows.iter().map(|t|(t.hash.clone(),e((t.id%21)as i32-10,t.id as i64))).collect();
        let p=plan(&rows,&q,QueueSettings{max_downloads:100,max_seeds:50,..Default::default()});
        assert_eq!(p.start.len(),150);assert!(p.pause.is_empty());
        assert_eq!(p.start.iter().copied().collect::<HashSet<_>>().len(),150);
        assert_eq!(p.start.iter().filter(|id|**id%5==0).count(),50);
        println!("FLUX_QUEUE_BENCHMARK records=10000 elapsed_ms={}",start.elapsed().as_millis());
    }
    #[test]fn sqlite_persistence_and_order(){
        let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);").unwrap();migrate(&db).unwrap();migrate(&db).unwrap();
        save_settings(&db,QueueSettings{max_downloads:2,max_seeds:4,..Default::default()}).unwrap();assert_eq!(settings(&db).unwrap().max_downloads,2);
        enqueue(&db,"a",Membership{priority:1}).unwrap();let before=entries(&db).unwrap()["a"].order;
        enqueue(&db,"a",Membership{priority:9}).unwrap();assert_eq!(entries(&db).unwrap()["a"].order,before);
        remove(&db,"a").unwrap();assert!(entries(&db).unwrap().is_empty());
    }
}
