use rusqlite::{Connection, params};
use serde::{Serialize, Deserialize};
use serde_json::Value;

pub fn migrate(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(include_str!("../migrations/002_catalog.sql"))?;
    let has_event={let mut q=db.prepare("PRAGMA table_info(history)")?;let cols=q.query_map([],|r|r.get::<_,String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;cols.iter().any(|c|c=="event")};
    if !has_event{db.execute_batch("ALTER TABLE history ADD COLUMN event TEXT NOT NULL DEFAULT 'removed';")?;}
    db.execute_batch("CREATE TABLE IF NOT EXISTS completion_markers(hash TEXT PRIMARY KEY); CREATE INDEX IF NOT EXISTS history_time_idx ON history(removed_at); CREATE INDEX IF NOT EXISTS history_event_id_idx ON history(event,id DESC);")
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Labels { pub category: String, pub tags: Vec<String> }
impl Labels {
    pub fn normalized(mut self) -> Option<Self> {
        self.category = self.category.trim().to_owned();
        if self.category.len() > 80 || self.category.chars().any(char::is_control) || self.tags.len() > 32 { return None; }
        self.tags = self.tags.into_iter().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
        if self.tags.iter().any(|s| s.len() > 80 || s.chars().any(char::is_control)) { return None; }
        self.tags.sort(); self.tags.dedup(); Some(self)
    }
}
pub fn labels(db: &Connection, hash: &str) -> rusqlite::Result<Labels> {
    use rusqlite::OptionalExtension;
    let row: Option<(String,String)> = db.query_row("SELECT category,tags FROM torrent_labels WHERE hash=?1",[hash],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    match row { Some((category,tags)) => Ok(Labels { category, tags: serde_json::from_str(&tags).map_err(|e|rusqlite::Error::FromSqlConversionFailure(1,rusqlite::types::Type::Text,Box::new(e)))? }), None => Ok(Labels::default()) }
}
pub fn save_labels(db:&Connection,hash:&str,l:&Labels)->rusqlite::Result<()> {
    db.execute("INSERT INTO torrent_labels(hash,category,tags) VALUES(?1,?2,?3) ON CONFLICT(hash) DO UPDATE SET category=excluded.category,tags=excluded.tags",params![hash,l.category,serde_json::to_string(&l.tags).expect("strings serialize")])?; Ok(())
}
pub fn archive(db:&Connection,hash:&str,snapshot:&Value)->rusqlite::Result<()> {
    db.execute("INSERT INTO history(hash,snapshot,removed_at) VALUES(?1,?2,unixepoch())",params![hash,snapshot.to_string()])?; Ok(())
}
pub fn forget_completion_marker(db:&Connection,hash:&str)->rusqlite::Result<()>{db.execute("DELETE FROM completion_markers WHERE hash=?1",[hash])?;Ok(())}
pub fn record_completions(db:&Connection,rows:&[flux_engine::Torrent])->rusqlite::Result<()>{let tx=db.unchecked_transaction()?;for t in rows.iter().filter(|t|t.stats["finished"]==true){if tx.execute("INSERT OR IGNORE INTO completion_markers VALUES(?1)",[&t.hash])?==1{let snapshot=serde_json::to_value(t).map_err(|e|rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;tx.execute("INSERT INTO history(hash,snapshot,removed_at,event) VALUES(?1,?2,unixepoch(),'completed')",params![t.hash,snapshot.to_string()])?;}}tx.commit()}
#[cfg(test)]pub fn history(db:&Connection,before:i64)->rusqlite::Result<Vec<Value>> { search_history(db,before,"","") }
pub fn search_history(db:&Connection,before:i64,query:&str,event:&str)->rusqlite::Result<Vec<Value>> {
    let mut q=db.prepare("SELECT id,hash,snapshot,removed_at,event FROM history WHERE id < ?1 AND (?2='' OR instr(lower(hash),lower(?2))>0 OR instr(lower(coalesce(json_extract(snapshot,'$.name'),'')),lower(?2))>0) AND (?3='' OR event=?3) ORDER BY id DESC LIMIT 100")?;
    q.query_map(params![before,query,event],|r|{let s:String=r.get(2)?;let snapshot:Value=serde_json::from_str(&s).map_err(|e|rusqlite::Error::FromSqlConversionFailure(2,rusqlite::types::Type::Text,Box::new(e)))?;Ok(serde_json::json!({"id":r.get::<_,i64>(0)?,"hash":r.get::<_,String>(1)?,"snapshot":snapshot,"removed_at":r.get::<_,i64>(3)?,"event":r.get::<_,String>(4)?}))})?.collect()
}
pub fn retention(db:&Connection)->rusqlite::Result<(bool,u32)>{
    use rusqlite::OptionalExtension;
    let enabled=db.query_row("SELECT value FROM settings WHERE key='history_enabled'",[],|r|r.get::<_,String>(0)).optional()?.as_deref()!=Some("0");
    let days=db.query_row("SELECT value FROM settings WHERE key='history_days'",[],|r|r.get::<_,String>(0)).optional()?.and_then(|v|v.parse().ok()).unwrap_or(0);
    Ok((enabled,days))
}
pub fn prune(db:&Connection,days:u32)->rusqlite::Result<()>{if days>0{db.execute("DELETE FROM history WHERE removed_at < unixepoch()-?1",[i64::from(days)*86400])?;}Ok(())}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn labels_normalized(){assert_eq!(Labels{category:" Linux ".into(),tags:vec![" a ".into(),"a".into()]}.normalized().unwrap(),Labels{category:"Linux".into(),tags:vec!["a".into()]});assert!(Labels{category:"x".repeat(81),tags:vec![]}.normalized().is_none());}
    #[test] fn history_search(){let db=Connection::open_in_memory().unwrap();migrate(&db).unwrap();archive(&db,"abc",&serde_json::json!({"name":"Alpha"})).unwrap();archive(&db,"xyz",&serde_json::json!({"name":"Beta"})).unwrap();assert_eq!(search_history(&db,i64::MAX,"alp","removed").unwrap().len(),1);assert!(search_history(&db,i64::MAX,"alp","completed").unwrap().is_empty());}
    #[test] fn retention_defaults_and_pruning(){let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);").unwrap();migrate(&db).unwrap();assert_eq!(retention(&db).unwrap(),(true,0));archive(&db,"a",&serde_json::json!({})).unwrap();db.execute("UPDATE history SET removed_at=unixepoch()-172800",[]).unwrap();prune(&db,1).unwrap();assert!(history(&db,i64::MAX).unwrap().is_empty());}
    #[test] fn sqlite_catalog(){let db=Connection::open_in_memory().unwrap();migrate(&db).unwrap();migrate(&db).unwrap();let l=Labels{category:"ISO".into(),tags:vec!["linux".into()]};save_labels(&db,"hash",&l).unwrap();assert_eq!(labels(&db,"hash").unwrap(),l);archive(&db,"hash",&serde_json::json!({"name":"Example"})).unwrap();assert_eq!(history(&db,i64::MAX).unwrap().len(),1);assert!(history(&db,1).unwrap().is_empty());}
}
