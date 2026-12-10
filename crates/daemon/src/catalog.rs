use rusqlite::{Connection, params};
use serde::{Serialize, Deserialize};
use serde_json::Value;

pub fn migrate(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(include_str!("../migrations/002_catalog.sql"))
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
pub fn history(db:&Connection,before:i64)->rusqlite::Result<Vec<Value>> {
    let mut q=db.prepare("SELECT id,hash,snapshot,removed_at FROM history WHERE id < ?1 ORDER BY id DESC LIMIT 100")?;
    q.query_map([before],|r|{let s:String=r.get(2)?;let snapshot:Value=serde_json::from_str(&s).map_err(|e|rusqlite::Error::FromSqlConversionFailure(2,rusqlite::types::Type::Text,Box::new(e)))?;Ok(serde_json::json!({"id":r.get::<_,i64>(0)?,"hash":r.get::<_,String>(1)?,"snapshot":snapshot,"removed_at":r.get::<_,i64>(3)?}))})?.collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn labels_normalized(){assert_eq!(Labels{category:" Linux ".into(),tags:vec![" a ".into(),"a".into()]}.normalized().unwrap(),Labels{category:"Linux".into(),tags:vec!["a".into()]});assert!(Labels{category:"x".repeat(81),tags:vec![]}.normalized().is_none());}
    #[test] fn sqlite_catalog(){let db=Connection::open_in_memory().unwrap();migrate(&db).unwrap();migrate(&db).unwrap();let l=Labels{category:"ISO".into(),tags:vec!["linux".into()]};save_labels(&db,"hash",&l).unwrap();assert_eq!(labels(&db,"hash").unwrap(),l);archive(&db,"hash",&serde_json::json!({"name":"Example"})).unwrap();assert_eq!(history(&db,i64::MAX).unwrap().len(),1);assert!(history(&db,1).unwrap().is_empty());}
}
