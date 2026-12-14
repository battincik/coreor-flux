//! Local, bounded security event log; never records passwords, tokens, or supplied URLs.
use rusqlite::{Connection,params};
use serde_json::{Value,json};
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS security_events(id INTEGER PRIMARY KEY AUTOINCREMENT,at INTEGER NOT NULL DEFAULT (unixepoch()),actor INTEGER,event TEXT NOT NULL);")
}
pub fn record(db:&Connection,actor:Option<i64>,event:&str)->rusqlite::Result<()>{
    db.execute("INSERT INTO security_events(actor,event) VALUES(?1,?2)",params![actor,event])?;
    db.execute("DELETE FROM security_events WHERE id <= (SELECT MAX(id)-10000 FROM security_events)",[])?;Ok(())
}
pub fn list(db:&Connection,before:i64)->rusqlite::Result<Vec<Value>>{
    let mut q=db.prepare("SELECT id,at,actor,event FROM security_events WHERE id<?1 ORDER BY id DESC LIMIT 100")?;
    q.query_map([before],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"at":r.get::<_,i64>(1)?,"actor":r.get::<_,Option<i64>>(2)?,"event":r.get::<_,String>(3)?})))?.collect()
}
#[cfg(test)]mod tests{use super::*;#[test]fn order_and_pagination(){let db=Connection::open_in_memory().unwrap();migrate(&db).unwrap();migrate(&db).unwrap();record(&db,None,"login_failed").unwrap();record(&db,Some(1),"login_success").unwrap();let rows=list(&db,i64::MAX).unwrap();assert_eq!(rows[0]["event"],"login_success");assert_eq!(list(&db,rows[0]["id"].as_i64().unwrap()).unwrap().len(),1);}}
