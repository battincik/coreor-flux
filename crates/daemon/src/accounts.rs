use rusqlite::{Connection,OptionalExtension,params};
use serde::Serialize;
#[derive(Clone,Debug,Serialize)]
pub struct User{pub id:i64,pub username:String,pub role:String,pub enabled:bool}
pub fn migrate(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS users(id INTEGER PRIMARY KEY AUTOINCREMENT,username TEXT NOT NULL UNIQUE,password TEXT NOT NULL,role TEXT NOT NULL CHECK(role IN ('admin','operator','viewer')),enabled INTEGER NOT NULL DEFAULT 1); CREATE TABLE IF NOT EXISTS torrent_owners(hash TEXT PRIMARY KEY,user_id INTEGER NOT NULL REFERENCES users(id)); INSERT OR IGNORE INTO users(username,password,role) SELECT 'admin',value,'admin' FROM settings WHERE key='password';")
}
pub fn valid_name(s:&str)->bool{(3..=48).contains(&s.len())&&s.bytes().all(|b|b.is_ascii_lowercase()||b.is_ascii_digit()||b==b'-'||b==b'_')}
pub fn role_valid(s:&str)->bool{matches!(s,"admin"|"operator"|"viewer")}
fn row(r:&rusqlite::Row<'_>)->rusqlite::Result<User>{Ok(User{id:r.get(0)?,username:r.get(1)?,role:r.get(2)?,enabled:r.get(3)?})}
pub fn list(db:&Connection)->rusqlite::Result<Vec<User>>{let mut s=db.prepare("SELECT id,username,role,enabled FROM users ORDER BY id")?;s.query_map([],row)?.collect()}
pub fn by_id(db:&Connection,id:i64)->rusqlite::Result<Option<User>>{db.query_row("SELECT id,username,role,enabled FROM users WHERE id=?1",[id],row).optional()}
pub fn credential(db:&Connection,name:&str)->rusqlite::Result<Option<(User,String)>>{db.query_row("SELECT id,username,role,enabled,password FROM users WHERE username=?1",[name],|r|Ok((row(r)?,r.get(4)?))).optional()}
pub fn create(db:&Connection,name:&str,hash:&str,role:&str)->rusqlite::Result<i64>{db.execute("INSERT INTO users(username,password,role) VALUES(?1,?2,?3)",params![name,hash,role])?;Ok(db.last_insert_rowid())}
pub fn disable(db:&Connection,id:i64)->rusqlite::Result<bool>{Ok(db.execute("UPDATE users SET enabled=0 WHERE id=?1 AND username!='admin'",[id])?>0)}
pub fn owner(db:&Connection,hash:&str)->rusqlite::Result<Option<i64>>{db.query_row("SELECT user_id FROM torrent_owners WHERE hash=?1",[hash],|r|r.get(0)).optional()}
pub fn claim(db:&Connection,hash:&str,id:i64)->rusqlite::Result<()>{db.execute("INSERT OR IGNORE INTO torrent_owners(hash,user_id) VALUES(?1,?2)",params![hash,id])?;Ok(())}
pub fn remove_owner(db:&Connection,hash:&str)->rusqlite::Result<()>{db.execute("DELETE FROM torrent_owners WHERE hash=?1",[hash])?;Ok(())}
#[cfg(test)]mod tests{use super::*;#[test]fn migration_and_ownership(){let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL); INSERT INTO settings VALUES('password','old-hash');").unwrap();migrate(&db).unwrap();migrate(&db).unwrap();let admin=credential(&db,"admin").unwrap().unwrap().0;let other=create(&db,"alice","hash","operator").unwrap();claim(&db,"abc",other).unwrap();claim(&db,"abc",admin.id).unwrap();assert_eq!(owner(&db,"abc").unwrap(),Some(other));assert!(!disable(&db,admin.id).unwrap());assert!(disable(&db,other).unwrap());assert!(!by_id(&db,other).unwrap().unwrap().enabled);assert!(!valid_name("../x"));assert!(valid_name("alice"));}}

pub fn recover_primary(db:&Connection,hash:&str)->rusqlite::Result<()>{
    let tx=db.unchecked_transaction()?;
    let id:i64=tx.query_row("SELECT id FROM users WHERE username='admin'",[],|r|r.get(0))?;
    tx.execute("UPDATE users SET password=?1,enabled=1,role='admin' WHERE id=?2",params![hash,id])?;
    tx.execute("UPDATE settings SET value=?1 WHERE key='password'",[hash])?;
    for sql in ["DELETE FROM mfa WHERE user_id=?1","DELETE FROM mfa_pending WHERE user_id=?1","DELETE FROM mfa_recovery WHERE user_id=?1","DELETE FROM api_keys WHERE user_id=?1"]{tx.execute(sql,[id])?;}
    tx.execute("INSERT INTO settings(key,value) VALUES('remote_disabled','1') ON CONFLICT(key) DO UPDATE SET value='1'",[])?;
    super::audit::record(&tx,Some(id),"primary_admin_recovered")?;tx.commit()
}
#[cfg(test)]mod recovery_tests{use super::*;#[test]fn offline_recovery_revokes_credentials(){let db=Connection::open_in_memory().unwrap();db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);INSERT INTO settings VALUES('password','old');").unwrap();migrate(&db).unwrap();super::super::mfa::migrate(&db).unwrap();super::super::api_keys::migrate(&db).unwrap();super::super::audit::migrate(&db).unwrap();let id=credential(&db,"admin").unwrap().unwrap().0.id;db.execute("INSERT INTO mfa VALUES(?1,X'AB',-1)",[id]).unwrap();recover_primary(&db,"new").unwrap();assert_eq!(credential(&db,"admin").unwrap().unwrap().1,"new");assert!(!super::super::mfa::enabled(&db,id).unwrap());assert_eq!(db.query_row("SELECT value FROM settings WHERE key='remote_disabled'",[],|r|r.get::<_,String>(0)).unwrap(),"1");}}
