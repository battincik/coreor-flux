//! Weekly transfer rate windows, expressed in UTC to avoid DST ambiguity.
use flux_engine::SpeedLimits;
use serde::{Serialize,Deserialize};
use std::time::{SystemTime,UNIX_EPOCH};
#[derive(Debug,Clone,Copy,Serialize,Deserialize,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
pub struct SpeedSchedule{pub enabled:bool,pub weekdays:u8,pub start_minute:u16,pub end_minute:u16,pub limits:SpeedLimits}
impl Default for SpeedSchedule{fn default()->Self{Self{enabled:false,weekdays:127,start_minute:0,end_minute:360,limits:SpeedLimits::default()}}}
impl SpeedSchedule{
    pub fn validate(self)->anyhow::Result<()>{
        anyhow::ensure!(self.weekdays>0&&self.weekdays<=127&&self.start_minute<1440&&self.end_minute<1440&&self.start_minute!=self.end_minute,"invalid weekly schedule");
        self.limits.config()?;Ok(())
    }
    pub fn active(self,unix:u64)->bool{
        if !self.enabled{return false}
        let day=((unix/86400+3)%7) as u8;
        let minute=((unix%86400)/60) as u16;
        let selected=|d:u8|self.weekdays&(1<<d)!=0;
        if self.start_minute<self.end_minute{selected(day)&&minute>=self.start_minute&&minute<self.end_minute}
        else{(selected(day)&&minute>=self.start_minute)||(selected((day+6)%7)&&minute<self.end_minute)}
    }
    pub fn effective(self,base:SpeedLimits)->SpeedLimits{
        let now=SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if self.active(now){self.limits}else{base}
    }
}
#[cfg(test)]mod tests{
    use super::*;
    // Unix epoch is Thursday, day mask Monday=1.
    #[test]fn window_edges(){let s=SpeedSchedule{enabled:true,weekdays:8,start_minute:60,end_minute:120,..Default::default()};assert!(!s.active(3599));assert!(s.active(3600));assert!(s.active(7199));assert!(!s.active(7200));assert!(!s.active(86400+3600));}
    #[test]fn overnight_uses_start_day(){let s=SpeedSchedule{enabled:true,weekdays:8,start_minute:1380,end_minute:120,..Default::default()};assert!(s.active(23*3600));assert!(s.active(86400+3600));assert!(!s.active(86400+7200));assert!(!s.active(3600));}
    #[test]fn invalid_and_disabled(){assert!(SpeedSchedule{weekdays:0,..Default::default()}.validate().is_err());assert!(SpeedSchedule{end_minute:0,..Default::default()}.validate().is_err());assert!(!SpeedSchedule::default().active(1));}
}
