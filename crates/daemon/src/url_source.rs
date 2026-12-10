//! Bounded public HTTPS metainfo download. No redirects, proxies or DNS rebinding.
use anyhow::{Context,Result,ensure};
use std::{net::{IpAddr,Ipv4Addr,SocketAddr},time::Duration};
use url::{Url,Host};
const MAX:usize=4*1024*1024;
pub(super) fn permitted(ip:Ipv4Addr)->bool{
    let [a,b,c,_]=ip.octets();
    !matches!(a,0|10|127|224..=255)&&!(a==100&&(64..=127).contains(&b))&&!(a==169&&b==254)&&!(a==172&&(16..=31).contains(&b))&&!(a==192&&(b==168||b==0||b==88&&c==99))&&!(a==198&&(b==18||b==19||b==51&&c==100))&&!(a==203&&b==0&&c==113)
}
fn parse(raw:&str)->Result<Url>{
    ensure!(raw.len()<=8192,"URL too long");
    let u=Url::parse(raw)?;
    ensure!(u.scheme()=="https"&&u.port_or_known_default()==Some(443)&&u.username().is_empty()&&u.password().is_none()&&u.fragment().is_none(),"HTTPS only");
    let Some(Host::Domain(host))=u.host()else{anyhow::bail!("DNS hostname required")};
    ensure!(host.contains('.')&&!host.ends_with('.')&&!host.ends_with(".local")&&!host.ends_with(".localhost")&&!host.ends_with(".internal")&&!host.ends_with(".test")&&!host.ends_with(".home.arpa"),"non-public host");
    Ok(u)
}
pub async fn fetch(raw:&str)->Result<Vec<u8>>{
    let url=parse(raw)?;let host=url.host_str().context("missing host")?;
    let resolved=tokio::time::timeout(Duration::from_secs(5),tokio::net::lookup_host((host,443))).await??;
    let mut addrs=Vec::<SocketAddr>::new();
    for addr in resolved{
        match addr.ip(){IpAddr::V4(ip)=>{ensure!(permitted(ip),"non-public IPv4 address");addrs.push(addr);},IpAddr::V6(_)=>{}}
        ensure!(addrs.len()<=64,"too many addresses");
    }
    ensure!(!addrs.is_empty(),"no public IPv4 address");
    let client=reqwest::Client::builder().https_only(true).no_proxy().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(15)).resolve_to_addrs(host,&addrs).build()?;
    let mut res=client.get(url).send().await?;
    ensure!(res.status().is_success(),"unexpected HTTP status");
    ensure!(res.content_length().is_none_or(|n|n<=MAX as u64),"metainfo too large");
    let mut bytes=Vec::new();
    while let Some(chunk)=res.chunk().await?{ensure!(chunk.len()<=MAX-bytes.len(),"metainfo too large");bytes.extend_from_slice(&chunk);}
    ensure!(bytes.first()==Some(&b'd')&&bytes.last()==Some(&b'e'),"not bencoded metainfo");
    Ok(bytes)
}
#[cfg(test)]mod tests{use super::*;#[test]fn rejects_local_and_special(){for ip in ["127.0.0.1","169.254.169.254","10.0.0.1","172.16.1.1","192.168.0.1","100.64.0.1","198.18.0.1","203.0.113.1","0.0.0.0","224.0.0.1"]{assert!(!permitted(ip.parse().unwrap()),"{ip}");}assert!(permitted("8.8.8.8".parse().unwrap()));}#[test]fn strict_urls(){for u in ["http://example.org/x","https://127.0.0.1/x","https://[::1]/x","https://example.org:8443/x","https://user@example.org/x","https://localhost/x","https://a.local/x","https://example.org/x#foo"]{assert!(parse(u).is_err(),"{u}");}assert!(parse("https://example.org/x.torrent").is_ok());}}
