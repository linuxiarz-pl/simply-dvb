//! Panel authentication (sessions, argon2) and stream access control (ACL).

use crate::app::State;
use crate::db::{AccessToken, User};
use crate::settings::{ip_in, parse_cidrs};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::http::{header, HeaderMap};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

pub const SESSION_COOKIE: &str = "sdvb_session";

pub fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("getrandom");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

pub fn hash_password(pw: &str) -> anyhow::Result<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("{e}"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .to_string())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(h) => Argon2::default().verify_password(pw.as_bytes(), &h).is_ok(),
        Err(_) => false,
    }
}

/// `verify_password` off the async threads: argon2 is slow on purpose and would hold up
/// the streams served by the same thread.
pub async fn check_password(pw: &str, hash: &str) -> bool {
    let (pw, hash) = (pw.to_string(), hash.to_string());
    tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
        .await
        .unwrap_or(false)
}

/// Password check for HTTP Basic, which repeats the login with every request (each HLS
/// segment): a success is remembered for five minutes. The key covers the stored hash, so
/// a changed password is asked for at once.
async fn check_basic(user: &User, pw: &str) -> bool {
    type Seen = std::sync::Mutex<std::collections::HashMap<[u8; 32], Instant>>;
    static SEEN: std::sync::OnceLock<Seen> = std::sync::OnceLock::new();
    const TTL: Duration = Duration::from_secs(300);
    let mut h = Sha256::new();
    for part in [&user.id.to_string(), &user.password_hash, pw] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    let key: [u8; 32] = h.finalize().into();
    let seen = SEEN.get_or_init(Default::default);
    if seen
        .lock()
        .unwrap()
        .get(&key)
        .is_some_and(|t| t.elapsed() < TTL)
    {
        return true;
    }
    let ok = check_password(pw, &user.password_hash).await;
    if ok {
        let mut m = seen.lock().unwrap();
        m.retain(|_, t| t.elapsed() < TTL);
        m.insert(key, Instant::now());
    }
    ok
}

pub fn token_hash(token: &str) -> String {
    let d = Sha256::digest(token.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn constant_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Client address, honouring trusted proxies.
pub fn client_ip(state: &State, peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    let peer_ip = peer.ip();
    let s = state.settings.read().unwrap();
    if s.trusted_proxies.is_empty() || !ip_in(&s.trusted_proxies, peer_ip) {
        return peer_ip;
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        // last address outside the trusted proxies (from the right)
        for part in xff.split(',').rev() {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                if !ip_in(&s.trusted_proxies, ip) {
                    return ip;
                }
            }
        }
    }
    if let Some(ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    peer_ip
}

/// Server base URL (for links in M3U/XMLTV).
pub fn base_url(state: &State, peer: SocketAddr, headers: &HeaderMap) -> String {
    let s = state.settings.read().unwrap();
    if !s.public_url.is_empty() {
        return s.public_url.clone();
    }
    let trusted = !s.trusted_proxies.is_empty() && ip_in(&s.trusted_proxies, peer.ip());
    // The scheme only shapes the links this server writes (playlists, EPG, panel links), it
    // grants nothing – so a reverse proxy's word is taken without listing it as trusted:
    // a panel served over https behind a proxy that talks plain http to simply-dvb still
    // gets https links. (The client address, which access rules use, stays trusted-only.)
    let proto = forwarded_proto(headers).unwrap_or("http").to_string();
    let host = trusted
        .then(|| {
            headers
                .get("x-forwarded-host")
                .and_then(|v| v.to_str().ok())
        })
        .flatten()
        .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
        .unwrap_or("localhost")
        .to_string();
    let host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-:[]_".contains(*c))
        .collect();
    format!("{proto}://{host}")
}

/// "https" / "http" as a reverse proxy reports it: X-Forwarded-Proto, Forwarded: proto=,
/// X-Forwarded-Ssl: on or Front-End-Https: on.
pub fn forwarded_proto(headers: &HeaderMap) -> Option<&'static str> {
    let get = |n: &str| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase())
    };
    let pick = |v: &str| match v {
        "https" | "wss" => Some("https"),
        "http" | "ws" => Some("http"),
        _ => None,
    };
    if let Some(v) = get("x-forwarded-proto") {
        // "https, http" when several proxies are chained: the first is the client's
        if let Some(p) = pick(v.split(',').next().unwrap_or("").trim()) {
            return Some(p);
        }
    }
    if let Some(v) = get("forwarded") {
        for part in v.split([';', ',']) {
            if let Some(p) = part.trim().strip_prefix("proto=") {
                if let Some(p) = pick(p.trim_matches('"')) {
                    return Some(p);
                }
            }
        }
    }
    if get("x-forwarded-ssl").as_deref() == Some("on")
        || get("front-end-https").as_deref() == Some("on")
    {
        return Some("https");
    }
    None
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for v in headers.get_all(header::COOKIE) {
        let Ok(s) = v.to_str() else { continue };
        for part in s.split(';') {
            if let Some((k, val)) = part.trim().split_once('=') {
                if k == name {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

pub async fn session_user(state: &State, headers: &HeaderMap) -> Option<User> {
    let token = cookie_value(headers, SESSION_COOKIE)?;
    state
        .db
        .session_user(&token_hash(&token))
        .await
        .ok()
        .flatten()
}

/// Login rate limit: 8 failures per 5 minutes per address.
pub fn login_allowed(state: &State, ip: IpAddr) -> bool {
    let mut m = state.login_failures.lock().unwrap();
    m.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(300));
    m.get(&ip).is_none_or(|(n, _)| *n < 8)
}

pub fn login_failed(state: &State, ip: IpAddr) {
    let mut m = state.login_failures.lock().unwrap();
    let e = m.entry(ip).or_insert((0, Instant::now()));
    e.0 += 1;
    e.1 = Instant::now();
}

/// A correct login clears the address's earlier mistakes.
pub fn login_ok(state: &State, ip: IpAddr) {
    state.login_failures.lock().unwrap().remove(&ip);
}

/// Who obtained access to a stream.
#[derive(Debug, Clone)]
pub enum StreamAccess {
    Network,
    Session(User),
    Token(AccessToken),
    Share(i64),
}

impl StreamAccess {
    /// May schedule, stop or delete recordings through the tvheadend API / HTSP:
    /// the open local network and administrators yes, client accounts if allowed.
    pub fn may_record(&self) -> bool {
        match self {
            StreamAccess::Network => true,
            StreamAccess::Session(u) => u.role == "admin",
            StreamAccess::Token(t) => t.can_record,
            StreamAccess::Share(_) => false,
        }
    }

    pub fn who(&self) -> String {
        match self {
            StreamAccess::Network => "local network".into(),
            StreamAccess::Session(u) => format!("user {}", u.username),
            StreamAccess::Token(t) => format!("token {}", t.name),
            StreamAccess::Share(_) => "public link".into(),
        }
    }

    /// Parameters appended to links (token/share) so the client keeps access.
    pub fn query(&self) -> String {
        match self {
            StreamAccess::Token(t) => format!("token={}", t.token),
            _ => String::new(),
        }
    }

    /// Like [`query`](Self::query), for links that leave the browser (M3U for VLC and
    /// other players): a panel user's cookie does not go with them, so they get a
    /// temporary playback ticket instead.
    pub fn link_query(&self) -> String {
        match self {
            StreamAccess::Session(u) => format!("ticket={}", issue_view_ticket(u.id)),
            _ => self.query(),
        }
    }

    pub fn allows_channel(&self, channel_id: i64) -> bool {
        match self {
            StreamAccess::Share(c) => *c == channel_id,
            _ => true,
        }
    }
}

#[derive(Debug, Default, serde::Deserialize, Clone)]
pub struct AuthQuery {
    pub token: Option<String>,
    pub share: Option<String>,
}

async fn check_token(state: &State, t: &str, ip: IpAddr) -> Option<AccessToken> {
    // an HTSP ticket handed to a signed-in TV user (its password never goes into a URL)
    if let Some(pw) = ticket_password(t) {
        return check_account(state, Some(Login::Ticket), &pw, ip).await;
    }
    check_account(state, None, t, ip).await
}

/// How a password arrived: with a login (HTTP Basic, HTSP) or through an HTSP ticket.
enum Login<'a> {
    Name(&'a str),
    Ticket,
}

type Tickets = std::sync::Mutex<std::collections::HashMap<String, (String, Instant)>>;

fn tickets() -> &'static Tickets {
    static T: std::sync::OnceLock<Tickets> = std::sync::OnceLock::new();
    T.get_or_init(Default::default)
}

/// A short-lived ticket (like tvheadend's) for a TV user signed in over HTSP: the app opens
/// the HTTP stream with `?ticket=` – the user's password never appears in a URL.
pub fn issue_ticket(password: &str) -> String {
    let t = random_token(32);
    let mut m = tickets().lock().unwrap();
    m.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(600));
    m.insert(t.clone(), (password.to_string(), Instant::now()));
    t
}

fn ticket_password(t: &str) -> Option<String> {
    let m = tickets().lock().unwrap();
    m.get(t)
        .filter(|(_, at)| at.elapsed() < Duration::from_secs(600))
        .map(|(pw, _)| pw.clone())
}

/// How long a playback ticket put into a panel user's VLC/M3U links stays valid.
pub const VIEW_TICKET_TTL: Duration = Duration::from_secs(24 * 3600);

type ViewTickets = std::sync::Mutex<std::collections::HashMap<String, (i64, Instant)>>;

fn view_tickets() -> &'static ViewTickets {
    static T: std::sync::OnceLock<ViewTickets> = std::sync::OnceLock::new();
    T.get_or_init(Default::default)
}

/// A playback ticket for a user signed in to the panel: the M3U they download (the VLC
/// button) carries `?ticket=` in its stream links, because VLC has no panel cookie. Valid
/// for [`VIEW_TICKET_TTL`]; one ticket per user is reused while it has more than half of
/// its life left, so every download does not mint a new one.
pub fn issue_view_ticket(user_id: i64) -> String {
    let mut m = view_tickets().lock().unwrap();
    m.retain(|_, (_, at)| at.elapsed() < VIEW_TICKET_TTL);
    if let Some((t, _)) = m
        .iter()
        .find(|(_, (u, at))| *u == user_id && at.elapsed() < VIEW_TICKET_TTL / 2)
    {
        return t.clone();
    }
    let t = random_token(32);
    m.insert(t.clone(), (user_id, Instant::now()));
    t
}

fn view_ticket_user(t: &str) -> Option<i64> {
    let m = view_tickets().lock().unwrap();
    m.get(t)
        .filter(|(_, at)| at.elapsed() < VIEW_TICKET_TTL)
        .map(|(u, _)| *u)
}

/// Forgets a user's playback tickets (password change, user deleted).
pub fn revoke_view_tickets(user_id: i64) {
    view_tickets()
        .lock()
        .unwrap()
        .retain(|_, (u, _)| *u != user_id);
}

/// The panel user behind a playback ticket. The ticket travels in a file, so it opens
/// watching only: recording rights stay with the panel and the user's own login.
async fn view_ticket_access(state: &State, t: &str) -> Option<User> {
    let uid = view_ticket_user(t)?;
    let mut u = state.db.user(uid).await.ok().flatten()?;
    u.role = "viewer".into();
    Some(u)
}

/// Does `user` log in with this entry? An access token opens access on its own (any user
/// name – apps put it in the password field); a TV user needs its login and password.
pub fn login_matches(tok: &AccessToken, user: &str) -> bool {
    if !tok.is_user() {
        return true;
    }
    let u = user.trim();
    tok.username
        .as_deref()
        .is_some_and(|l| l.eq_ignore_ascii_case(u))
}

/// An access token or TV user by password (and login, for HTTP Basic), allowed from `ip`.
async fn check_account(
    state: &State,
    login: Option<Login<'_>>,
    pw: &str,
    ip: IpAddr,
) -> Option<AccessToken> {
    let tok = state.db.token_by_value(pw).await.ok().flatten()?;
    match login {
        Some(Login::Name(u)) if !login_matches(&tok, u) => return None,
        // ?auth= / ?token= carry access tokens; a TV user's password alone is not enough
        None if tok.is_user() => return None,
        _ => {}
    }
    let ok = tok.allow_cidrs.trim().is_empty()
        || parse_cidrs(&tok.allow_cidrs)
            .map(|n| ip_in(&n, ip))
            .unwrap_or(false);
    if !ok {
        return None;
    }
    touch_token(state, &tok, ip).await;
    Some(tok)
}

/// Records that a token was used (and from where). "Last used" is informational: written at
/// most once a minute per token and address – the TV app polls several endpoints every second.
pub async fn touch_token(state: &State, tok: &AccessToken, ip: IpAddr) {
    let due = {
        static SEEN: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<(i64, IpAddr), Instant>>,
        > = std::sync::OnceLock::new();
        let mut m = SEEN.get_or_init(Default::default).lock().unwrap();
        m.retain(|_, t| t.elapsed() < Duration::from_secs(3600));
        let due = m
            .get(&(tok.id, ip))
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        if due {
            m.insert((tok.id, ip), Instant::now());
        }
        due
    };
    if due {
        let _ = state.db.touch_token(tok.id, &ip.to_string()).await;
    }
}

/// The password of an HTTP Basic header (apps put the access token there).
fn basic_password(headers: &HeaderMap) -> Option<(String, String)> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let b = v.strip_prefix("Basic ")?;
    let dec = base64::engine::general_purpose::STANDARD
        .decode(b.trim())
        .ok()?;
    let cred = String::from_utf8_lossy(&dec).to_string();
    let (user, pw) = cred.split_once(':')?;
    Some((user.to_string(), pw.to_string()))
}

/// Checks access to streams / M3U / EPG.
pub async fn stream_access(
    state: &State,
    ip: IpAddr,
    headers: &HeaderMap,
    q: &AuthQuery,
) -> Option<StreamAccess> {
    let open = ip_in(&state.settings.read().unwrap().stream_open_cidrs, ip);
    if let Some(t) = q.token.as_deref().filter(|t| !t.is_empty()) {
        if let Some(u) = view_ticket_access(state, t).await {
            return Some(StreamAccess::Session(u));
        }
        // a token sent from the open local network is still checked (so the panel shows
        // which device uses it), but a wrong or disabled one does not lock the LAN out
        return match check_token(state, t, ip).await {
            Some(tok) => Some(StreamAccess::Token(tok)),
            None if open => Some(StreamAccess::Network),
            None => None,
        };
    }
    if let Some(s) = q.share.as_deref().filter(|s| !s.is_empty()) {
        return match state.db.channel_by_share(s).await {
            Ok(Some(c)) => Some(StreamAccess::Share(c.id)),
            _ => None,
        };
    }
    if open {
        // identify an app that sends its token anyway (HTTP Basic); never required here
        if let Some((user, pw)) = basic_password(headers) {
            if let Some(tok) = check_account(state, Some(Login::Name(&user)), &pw, ip).await {
                return Some(StreamAccess::Token(tok));
            }
        }
        return Some(StreamAccess::Network);
    }
    if let Some(u) = session_user(state, headers).await {
        return Some(StreamAccess::Session(u));
    }
    // HTTP Basic, like tvheadend: a client account's login and password, or a panel user's
    if let Some((user, pw)) = basic_password(headers) {
        // the limit covers TV users too: their passwords are chosen by people
        if !login_allowed(state, ip) {
            return None;
        }
        if let Some(t) = check_account(state, Some(Login::Name(&user)), &pw, ip).await {
            return Some(StreamAccess::Token(t));
        }
        // like tvheadend: user login and password (e.g. Kodi, TVHGuide, IPTV apps)
        if let Ok(Some(u)) = state.db.user_by_name(&user).await {
            if check_basic(&u, &pw).await {
                return Some(StreamAccess::Session(u));
            }
        }
        login_failed(state, ip);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrip() {
        let h = hash_password("secret-password").unwrap();
        assert!(verify_password("secret-password", &h));
        assert!(!verify_password("inne", &h));
        assert!(!verify_password("x", "not-a-hash"));
        assert_eq!(random_token(24).len(), 32);
        assert!(constant_eq("abc", "abc"));
        assert!(!constant_eq("abc", "abd"));
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "a=1; sdvb_session=xyz; b=2".parse().unwrap(),
        );
        assert_eq!(cookie_value(&h, SESSION_COOKIE).as_deref(), Some("xyz"));
    }
}
