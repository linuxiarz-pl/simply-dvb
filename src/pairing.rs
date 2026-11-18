//! Pairing a TV app with a QR code instead of typing an access token.
//!
//! 1. The TV app calls `POST /api/pair/start` (stream or panel port, no login) and shows a QR
//!    code with the panel link `…/#/pair/<CODE>` plus the code itself.
//! 2. Someone scans it with a phone, signs in to the panel and confirms: the server creates
//!    an access token for the device.
//! 3. The TV app polls `GET /api/pair/poll?secret=…` and receives the token and ports once.
//!
//! The 6-character code only works for a signed-in administrator; the TV identifies itself
//! with a long secret that never leaves the TV. Requests expire after 10 minutes.

use crate::auth::random_token;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const TTL: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 20;
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Clone, Debug)]
pub struct Pairing {
    pub code: String,
    pub secret: String,
    /// Device name the TV app reported (e.g. "Sony BRAVIA VH1").
    pub device: String,
    pub ip: String,
    pub created: Instant,
    pub created_unix: i64,
    /// Set when an administrator confirmed: (password, account name, login).
    pub token: Option<(String, String, String)>,
}

fn store() -> &'static Mutex<HashMap<String, Pairing>> {
    static S: OnceLock<Mutex<HashMap<String, Pairing>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn purge(m: &mut HashMap<String, Pairing>) {
    m.retain(|_, p| p.created.elapsed() < TTL);
}

fn new_code() -> String {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).expect("getrandom");
    b.iter()
        .map(|x| ALPHABET[*x as usize % ALPHABET.len()] as char)
        .collect()
}

/// Starts a pairing request; None when too many are waiting.
pub fn start(device: &str, ip: &str) -> Option<Pairing> {
    let mut m = store().lock().unwrap();
    purge(&mut m);
    if m.len() >= MAX_PENDING || m.values().filter(|p| p.ip == ip).count() >= 3 {
        return None;
    }
    let mut code = new_code();
    while m.contains_key(&code) {
        code = new_code();
    }
    let device: String = device
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect::<String>()
        .trim()
        .to_string();
    let p = Pairing {
        code: code.clone(),
        secret: random_token(24),
        device: if device.is_empty() {
            "TV".into()
        } else {
            device
        },
        ip: ip.to_string(),
        created: Instant::now(),
        created_unix: crate::db::now(),
        token: None,
    };
    m.insert(code, p.clone());
    Some(p)
}

/// Normalizes what a user typed (lower case, spaces, dashes).
pub fn normalize(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn get(code: &str) -> Option<Pairing> {
    let mut m = store().lock().unwrap();
    purge(&mut m);
    m.get(&normalize(code)).cloned()
}

/// Attaches the created token to a waiting request.
pub fn confirm(code: &str, token: String, name: String, login: String) -> bool {
    let mut m = store().lock().unwrap();
    purge(&mut m);
    match m.get_mut(&normalize(code)) {
        Some(p) if p.token.is_none() => {
            p.token = Some((token, name, login));
            true
        }
        _ => false,
    }
}

pub enum Poll {
    Unknown,
    Pending,
    Done {
        token: String,
        name: String,
        login: String,
    },
}

/// The TV asks whether its request was confirmed; a confirmed request is handed out once.
pub fn poll(secret: &str) -> Poll {
    let mut m = store().lock().unwrap();
    purge(&mut m);
    let Some(code) = m
        .iter()
        .find(|(_, p)| p.secret.len() == secret.len() && p.secret == secret)
        .map(|(c, _)| c.clone())
    else {
        return Poll::Unknown;
    };
    if m[&code].token.is_none() {
        return Poll::Pending;
    }
    let p = m.remove(&code).unwrap();
    let (token, name, login) = p.token.unwrap();
    Poll::Done { token, name, login }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_flow() {
        let p = start("Sony BRAVIA\n", "10.0.0.5").unwrap();
        assert_eq!(p.code.len(), 6);
        assert_eq!(p.device, "Sony BRAVIA");
        assert!(matches!(poll(&p.secret), Poll::Pending));
        let typed = format!("{}-{}", &p.code[..3], p.code[3..].to_lowercase());
        assert!(get(&typed).is_some());
        assert!(confirm(&typed, "tok".into(), "TV".into(), "tv".into()));
        assert!(!confirm(&p.code, "x".into(), "y".into(), "z".into()));
        assert!(matches!(poll(&p.secret), Poll::Done { ref token, .. } if token == "tok"));
        // handed out only once
        assert!(matches!(poll(&p.secret), Poll::Unknown));
        assert!(matches!(poll("nope"), Poll::Unknown));
    }
}
