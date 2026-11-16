//! Access-list entries: networks (`10.0.0.0/8`), single addresses (`1.2.3.4`) and host
//! names (`home.example.ddns.net`) for dynamic IPs. Host names are resolved in the
//! background every minute; a request is allowed when its address matches one of the
//! currently resolved addresses.

use ipnet::IpNet;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum AclEntry {
    Net(IpNet),
    Host(String),
}

impl AclEntry {
    pub fn parse(s: &str) -> Result<AclEntry, String> {
        let s = s.trim();
        if let Ok(n) = s.parse::<IpNet>() {
            return Ok(AclEntry::Net(n));
        }
        if let Ok(a) = s.parse::<IpAddr>() {
            return Ok(AclEntry::Net(IpNet::from(a)));
        }
        let h = s.trim_end_matches('.').to_ascii_lowercase();
        let valid = !h.is_empty()
            && h.len() <= 253
            && h.contains('.')
            && h.split('.').all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && !l.starts_with('-')
                    && !l.ends_with('-')
                    && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            && !h
                .split('.')
                .next_back()
                .unwrap_or("")
                .chars()
                .all(|c| c.is_ascii_digit());
        if valid {
            Ok(AclEntry::Host(h))
        } else {
            Err(format!("invalid address/network/host name: {s}"))
        }
    }

    pub fn matches(&self, ip: IpAddr) -> bool {
        let ip = normalize(ip);
        match self {
            AclEntry::Net(n) => n.contains(&ip),
            AclEntry::Host(h) => cache()
                .read()
                .unwrap()
                .get(h)
                .is_some_and(|ips| ips.contains(&ip)),
        }
    }
}

impl std::fmt::Display for AclEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AclEntry::Net(n) => write!(f, "{n}"),
            AclEntry::Host(h) => write!(f, "{h}"),
        }
    }
}

impl Serialize for AclEntry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AclEntry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        AclEntry::parse(&s).map_err(serde::de::Error::custom)
    }
}

fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Parses a list separated by commas, spaces or new lines.
pub fn parse_list(s: &str) -> Result<Vec<AclEntry>, String> {
    s.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|x| !x.is_empty())
        .map(AclEntry::parse)
        .collect()
}

pub fn allows(list: &[AclEntry], ip: IpAddr) -> bool {
    list.iter().any(|e| e.matches(ip))
}

/// Resolved host names (shared by all lists).
fn cache() -> &'static RwLock<HashMap<String, Vec<IpAddr>>> {
    static C: OnceLock<RwLock<HashMap<String, Vec<IpAddr>>>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Currently resolved addresses of a host (for the panel).
pub fn resolved(host: &str) -> Option<Vec<IpAddr>> {
    cache().read().unwrap().get(host).cloned()
}

/// Resolves the given host names and updates the cache, logging address changes.
pub async fn refresh<I: IntoIterator<Item = String>>(hosts: I) {
    let mut wanted: Vec<String> = hosts.into_iter().collect();
    wanted.sort();
    wanted.dedup();
    for h in wanted {
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host(format!("{h}:0")),
        )
        .await;
        match res {
            Ok(Ok(addrs)) => {
                let mut ips: Vec<IpAddr> = addrs.map(|a| normalize(a.ip())).collect();
                ips.sort();
                ips.dedup();
                let old = cache().write().unwrap().insert(h.clone(), ips.clone());
                if old.as_ref() != Some(&ips) {
                    tracing::info!(
                        target: "access",
                        "ACL host {h} resolves to {}",
                        ips.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
                    );
                }
            }
            // keep the last known addresses when a lookup fails temporarily
            Ok(Err(e)) => tracing::warn!(target: "access", "ACL host {h}: lookup failed ({e})"),
            Err(_) => tracing::warn!(target: "access", "ACL host {h}: lookup timed out"),
        }
    }
}

/// Host names used anywhere in the access rules (settings and tokens).
pub async fn all_hosts(state: &crate::app::State) -> Vec<String> {
    let s = state.settings();
    let mut out: Vec<String> = s
        .stream_open_cidrs
        .iter()
        .chain(s.panel_allow_cidrs.iter())
        .filter_map(|e| match e {
            AclEntry::Host(h) => Some(h.clone()),
            _ => None,
        })
        .collect();
    for t in state.db.tokens().await.unwrap_or_default() {
        for e in parse_list(&t.allow_cidrs).unwrap_or_default() {
            if let AclEntry::Host(h) = e {
                out.push(h);
            }
        }
    }
    out
}

/// Re-resolves all ACL host names every minute (dynamic IPs / DDNS).
pub async fn resolver_task(state: crate::app::State) {
    loop {
        let hosts = all_hosts(&state).await;
        if !hosts.is_empty() {
            refresh(hosts).await;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = state.acl_refresh.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_entries() {
        assert_eq!(
            AclEntry::parse("10.0.0.0/8").unwrap(),
            AclEntry::Net("10.0.0.0/8".parse().unwrap())
        );
        assert_eq!(
            AclEntry::parse("1.2.3.4").unwrap(),
            AclEntry::Net("1.2.3.4/32".parse().unwrap())
        );
        assert_eq!(
            AclEntry::parse("Home.Example.DDNS.net.").unwrap(),
            AclEntry::Host("home.example.ddns.net".into())
        );
        assert!(AclEntry::parse("bad").is_err());
        assert!(AclEntry::parse("1.2.3.999").is_err());
        assert!(AclEntry::parse("a..b").is_err());
        let l = parse_list("192.168.0.0/16, my.dyndns.org\n2001:db8::/32").unwrap();
        assert_eq!(l.len(), 3);
        // JSON form stays a plain string list (compatible with stored settings)
        assert_eq!(
            serde_json::to_string(&l).unwrap(),
            r#"["192.168.0.0/16","my.dyndns.org","2001:db8::/32"]"#
        );
    }

    #[tokio::test]
    async fn host_matching_uses_resolved_addresses() {
        let e = AclEntry::parse("localhost.localdomain.test").unwrap();
        assert!(!e.matches("127.0.0.1".parse().unwrap()));
        cache().write().unwrap().insert(
            "localhost.localdomain.test".into(),
            vec!["127.0.0.1".parse().unwrap()],
        );
        assert!(e.matches("127.0.0.1".parse().unwrap()));
        assert!(e.matches("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!e.matches("127.0.0.2".parse().unwrap()));
    }
}
