//! JSON API of the admin panel.

use super::{ApiError, ApiResult, CurrentUser};
use crate::app::State;
use crate::auth::{self, SESSION_COOKIE};
use crate::db::{now, AccessToken, Channel, Service};
use crate::dvb::{DeliverySystem, TuneParams};
use crate::scanjob::{self, ScanRequest};
use crate::settings::{parse_cidrs, Settings};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path, Query, State as AxState};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;

type Js = Json<Value>;

fn ok() -> ApiResult<Value> {
    Ok(Json(json!({"ok": true})))
}

// ------------------------------------------------------------ session

fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .chars()
        .take(160)
        .collect()
}

pub async fn info(AxState(state): AxState<State>) -> Js {
    let s = state.settings();
    Json(json!({
        "name": s.server_name,
        "version": env!("CARGO_PKG_VERSION"),
        "ffmpeg": state.has_ffmpeg(),
    }))
}

#[derive(Deserialize)]
pub struct LoginReq {
    username: String,
    password: String,
}

pub async fn login(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Result<Response, ApiError> {
    let ip = auth::client_ip(&state, peer, &headers);
    if !auth::login_allowed(&state, ip) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed attempts, try again in a few minutes".into(),
        ));
    }
    let user = state.db.user_by_name(req.username.trim()).await?;
    let valid = match &user {
        Some(u) => auth::check_password(&req.password, &u.password_hash).await,
        None => {
            // constant response time
            let _ = auth::check_password(&req.password, "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$Z2V0IG91dCBvZiBoZXJlIHBsZWFzZSBwbGVhc2U").await;
            false
        }
    };
    let Some(user) = user.filter(|_| valid) else {
        auth::login_failed(&state, ip);
        let name: String = req.username.chars().take(64).collect();
        tracing::warn!(target: "access", "failed login {name:?} from {ip}");
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "invalid username or password".into(),
        ));
    };
    auth::login_ok(&state, ip);
    let token = auth::random_token(32);
    let ttl = state.settings().session_hours as i64 * 3600;
    state
        .db
        .create_session(
            &auth::token_hash(&token),
            user.id,
            ttl,
            &ip.to_string(),
            &user_agent(&headers),
        )
        .await?;
    tracing::info!(target: "access", "signed in {} from {ip} ({})", user.username, user_agent(&headers));
    let secure = auth::forwarded_proto(&headers) == Some("https")
        || state.settings().public_url.starts_with("https://");
    let cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl}{}",
        if secure { "; Secure" } else { "" }
    );
    Ok((
        [(header::SET_COOKIE, cookie)],
        Json(json!({"ok": true, "user": user})),
    )
        .into_response())
}

pub async fn logout(
    AxState(state): AxState<State>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(t) = auth::cookie_value(&headers, SESSION_COOKIE) {
        state.db.delete_session(&auth::token_hash(&t)).await?;
    }
    let cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({"ok": true}))).into_response())
}

/// The signed-in user (`authenticated: true`); without a session the panel middleware
/// answers `{"authenticated": false}`.
pub async fn me(Extension(CurrentUser(u)): Extension<CurrentUser>) -> Js {
    let mut v = json!(u);
    v["authenticated"] = json!(true);
    Json(v)
}

fn require_admin(u: &crate::db::User) -> Result<(), ApiError> {
    if u.role == "admin" {
        Ok(())
    } else {
        Err(ApiError::forbidden())
    }
}

/// Short public id of a session (its hash is the database key; the token itself is never stored).
fn session_id(hash: &str) -> String {
    hash.chars().take(16).collect()
}

#[derive(Deserialize)]
pub struct SessionsQuery {
    #[serde(default)]
    all: bool,
}

/// Signed-in browsers of the current user (administrators: of everybody with `?all=1`).
pub async fn my_sessions(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    headers: HeaderMap,
    Query(q): Query<SessionsQuery>,
) -> ApiResult<Value> {
    let current = auth::cookie_value(&headers, SESSION_COOKIE)
        .map(|t| auth::token_hash(&t))
        .unwrap_or_default();
    let filter = if q.all && u.role == "admin" {
        None
    } else {
        Some(u.id)
    };
    let list: Vec<Value> = state
        .db
        .sessions(filter)
        .await?
        .into_iter()
        .map(|s| {
            json!({
                "id": session_id(&s.token_hash),
                "user": s.username,
                "device": crate::clients::device_name(&s.user_agent),
                "user_agent": s.user_agent,
                "ip": s.ip,
                "created": s.created_at,
                "last_seen": if s.last_seen > 0 { s.last_seen } else { s.created_at },
                "expires": s.expires_at,
                "current": s.token_hash == current,
            })
        })
        .collect();
    Ok(Json(json!(list)))
}

/// Signs one browser out (own sessions; administrators: any).
pub async fn end_session(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let owner = if u.role == "admin" { None } else { Some(u.id) };
    let n = state.db.delete_session_prefix(&id, owner).await?;
    if n == 0 {
        return Err(ApiError(StatusCode::NOT_FOUND, "no such session".into()));
    }
    tracing::info!(target: "access", "{} ended session {id}", u.username);
    ok()
}

/// Signs the current user out everywhere except this browser.
pub async fn end_other_sessions(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    let current = auth::cookie_value(&headers, SESSION_COOKIE)
        .map(|t| auth::token_hash(&t))
        .unwrap_or_default();
    let n = state.db.delete_other_sessions(u.id, &current).await?;
    tracing::info!(target: "access", "{} signed out {n} other session(s)", u.username);
    Ok(Json(json!({"ok": true, "ended": n})))
}

/// Downloads a consistent copy of the database (administrators).
pub async fn backup_download(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
) -> Result<Response, ApiError> {
    require_admin(&u)?;
    let dir = state.opts.data_dir.join("backups");
    std::fs::create_dir_all(&dir).map_err(|e| ApiError::bad(e.to_string()))?;
    let name = format!(
        "simply-dvb-{}.db",
        crate::clock::local(now(), "%Y%m%d-%H%M%S")
    );
    let path = dir.join(format!(".download-{name}"));
    let _ = std::fs::remove_file(&path);
    state.db.backup_to(&path).await?;
    let data = tokio::fs::read(&path)
        .await
        .map_err(|e| ApiError::bad(e.to_string()))?;
    let _ = std::fs::remove_file(&path);
    tracing::info!(target: "access", "{} downloaded a database backup ({} bytes)", u.username, data.len());
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.sqlite3".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        data,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct ViewingQuery {
    #[serde(default = "default_days")]
    days: i64,
}

fn default_days() -> i64 {
    7
}

/// Viewing statistics from the watch history (administrators).
pub async fn viewing_stats(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Query(q): Query<ViewingQuery>,
) -> ApiResult<Value> {
    require_admin(&u)?;
    let days = q.days.clamp(1, 366);
    let to = now();
    let from = to - days * 86_400;
    let mut list = state.db.watch_history(from, to).await?;
    // sessions running right now count too
    for c in state.clients.list() {
        if c.kind != "recording" {
            list.push(crate::db::WatchRecord {
                channel_id: Some(c.channel_id),
                channel_name: c.channel_name.clone(),
                kind: c.kind.clone(),
                who: c.who.clone(),
                ip: c.ip.clone(),
                device: crate::clients::device_name(&c.user_agent),
                started: c.started,
                ended: to,
                bytes: c.bytes.load(Ordering::Relaxed) as i64,
            });
        }
    }
    #[derive(Default)]
    struct Agg {
        secs: i64,
        sessions: i64,
        bytes: i64,
    }
    let mut by_channel: HashMap<String, Agg> = HashMap::new();
    let mut by_who: HashMap<String, Agg> = HashMap::new();
    let mut by_device: HashMap<String, Agg> = HashMap::new();
    let mut by_kind: HashMap<String, Agg> = HashMap::new();
    let mut by_hour = [0i64; 24];
    let mut by_day: std::collections::BTreeMap<String, i64> = Default::default();
    let mut total = Agg::default();
    let offset = crate::clock::local_offset(to);
    for w in &list {
        let (a, b) = (w.started.max(from), w.ended.min(to));
        if b <= a {
            continue;
        }
        let secs = b - a;
        for (map, key) in [
            (&mut by_channel, w.channel_name.clone()),
            (
                &mut by_who,
                if w.who.is_empty() {
                    w.ip.clone()
                } else {
                    w.who.clone()
                },
            ),
            (
                &mut by_device,
                if w.device.is_empty() {
                    "?".into()
                } else {
                    w.device.clone()
                },
            ),
            (&mut by_kind, w.kind.clone()),
        ] {
            let e = map.entry(key).or_default();
            e.secs += secs;
            e.sessions += 1;
            e.bytes += w.bytes;
        }
        total.secs += secs;
        total.sessions += 1;
        total.bytes += w.bytes;
        // spread the time over local hours of the day and days
        let mut t = a;
        while t < b {
            let local = t + offset;
            let hour_end = (local / 3600 + 1) * 3600 - offset;
            let seg = hour_end.min(b) - t;
            by_hour[((local / 3600) % 24) as usize] += seg;
            let day = crate::clock::utc(local, "%Y-%m-%d");
            *by_day.entry(day).or_default() += seg;
            t += seg;
        }
    }
    let top = |m: HashMap<String, Agg>, n: usize| {
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1.secs));
        v.into_iter()
            .take(n)
            .map(|(k, a)| json!({"name": k, "seconds": a.secs, "sessions": a.sessions, "bytes": a.bytes}))
            .collect::<Vec<_>>()
    };
    Ok(Json(json!({
        "days": days,
        "total": {"seconds": total.secs, "sessions": total.sessions, "bytes": total.bytes},
        "channels": top(by_channel, 20),
        "users": top(by_who, 20),
        "devices": top(by_device, 20),
        "protocols": top(by_kind, 5),
        "hours": by_hour,
        "per_day": by_day.into_iter().map(|(d, s)| json!({"day": d, "seconds": s})).collect::<Vec<_>>(),
    })))
}

pub async fn viewing_stats_clear(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
) -> ApiResult<Value> {
    require_admin(&u)?;
    let n = state.db.clear_watch_history().await?;
    Ok(Json(json!({"ok": true, "deleted": n})))
}

#[derive(Deserialize)]
pub struct HoldReq {
    mux_id: i64,
    /// 0 = release
    #[serde(default = "default_hold")]
    seconds: u64,
}

fn default_hold() -> u64 {
    90
}

/// Antenna meter: keeps a multiplex tuned (without a viewer) so its signal can be watched
/// while aligning the antenna. The page renews the hold; it ends by itself afterwards.
pub async fn signal_hold(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Json(r): Json<HoldReq>,
) -> ApiResult<Value> {
    require_admin(&u)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(r.seconds.min(600));
    let renewing = {
        let mut m = state.signal_hold.lock().unwrap();
        if r.seconds == 0 {
            m.remove(&r.mux_id);
            return ok();
        }
        m.insert(r.mux_id, deadline).is_some()
    };
    if renewing {
        return ok();
    }
    let mux = state
        .db
        .mux(r.mux_id)
        .await?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such mux".into()))?;
    let mut sub = match state
        .tuners
        .subscribe_pids(&mux, crate::tuner::Priority::Normal, Some(vec![]))
        .await
    {
        Ok(s) => s,
        Err(e) => {
            state.signal_hold.lock().unwrap().remove(&r.mux_id);
            return Err(ApiError::bad(format!("{e:#}")));
        }
    };
    tracing::info!(
        "antenna meter: holding {} for {}",
        mux.params().describe(),
        u.username
    );
    let st = state.clone();
    let id = r.mux_id;
    tokio::spawn(async move {
        loop {
            let until = st.signal_hold.lock().unwrap().get(&id).copied();
            match until {
                Some(t) if t > std::time::Instant::now() => {}
                _ => break,
            }
            if let Ok(None) =
                tokio::time::timeout(std::time::Duration::from_millis(500), sub.recv()).await
            {
                break; // tuner taken over / stopped
            }
        }
        st.signal_hold.lock().unwrap().remove(&id);
        tracing::info!("antenna meter: released mux #{id}");
    });
    ok()
}

#[derive(Deserialize)]
pub struct PairStartReq {
    #[serde(default)]
    device: String,
}

/// TV app: starts a pairing request (no login; the code is confirmed in the panel).
pub async fn pair_start(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(r): Json<PairStartReq>,
) -> ApiResult<Value> {
    let ip = auth::client_ip(&state, peer, &headers).to_string();
    let p = crate::pairing::start(&r.device, &ip).ok_or_else(|| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "too many pairing requests – try again in a few minutes".into(),
        )
    })?;
    // panel link for the QR code: the host the TV used, on the panel port
    let hv = |n: &str| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
    };
    let url = match hv("x-forwarded-host") {
        Some(h) if !h.is_empty() => format!(
            "{}://{h}/#/pair/{}",
            hv("x-forwarded-proto").unwrap_or_else(|| "https".into()),
            p.code
        ),
        _ => {
            let host = hv("host").unwrap_or_else(|| "localhost".into());
            let name = match host.rfind(':') {
                Some(i) if !host.ends_with(']') => host[..i].to_string(),
                _ => host,
            };
            format!("http://{name}:{}/#/pair/{}", state.opts.panel_port, p.code)
        }
    };
    tracing::info!(target: "access", "pairing request {} from {ip} ({})", p.code, p.device);
    Ok(Json(json!({
        "code": p.code,
        "secret": p.secret,
        "expires_in": crate::pairing::TTL.as_secs(),
        "url": url,
    })))
}

#[derive(Deserialize)]
pub struct PairPollQuery {
    secret: String,
}

/// TV app: waits for the confirmation; returns the access token once.
pub async fn pair_poll(
    AxState(state): AxState<State>,
    Query(q): Query<PairPollQuery>,
) -> ApiResult<Value> {
    use crate::pairing::Poll;
    match crate::pairing::poll(&q.secret) {
        Poll::Unknown => Err(ApiError(
            StatusCode::GONE,
            "pairing request expired or unknown".into(),
        )),
        Poll::Pending => Ok(Json(json!({"status": "pending"}))),
        Poll::Done { token, name, login } => Ok(Json(json!({
            "status": "ok",
            "token": token,
            "username": (!login.is_empty()).then_some(login),
            "name": name,
            "server_name": state.settings().server_name,
            "htsp_port": state.opts.htsp_port,
            "http_port": state.opts.stream_port.unwrap_or(state.opts.panel_port),
        }))),
    }
}

/// Panel: what is waiting under a code (after scanning the QR code).
pub async fn pair_info(
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Path(code): Path<String>,
) -> ApiResult<Value> {
    require_admin(&u)?;
    let p = crate::pairing::get(&code).ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "pairing code expired or unknown".into(),
        )
    })?;
    Ok(Json(json!({
        "code": p.code,
        "device": p.device,
        "ip": p.ip,
        "created": p.created_unix,
        "confirmed": p.token.is_some(),
    })))
}

#[derive(Deserialize)]
pub struct PairConfirmReq {
    #[serde(default)]
    name: String,
    #[serde(default)]
    allow_cidrs: String,
}

/// Panel: confirms a pairing – creates an access token for the device.
pub async fn pair_confirm(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Path(code): Path<String>,
    Json(r): Json<PairConfirmReq>,
) -> ApiResult<Value> {
    require_admin(&u)?;
    let p = crate::pairing::get(&code).ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "pairing code expired or unknown".into(),
        )
    })?;
    if p.token.is_some() {
        return Err(ApiError::bad("this device is already paired"));
    }
    resolve_now(&parse_cidrs(&r.allow_cidrs).map_err(ApiError::bad)?).await;
    let mut name = r.name.trim().to_string();
    if name.is_empty() {
        name = p.device.clone();
    }
    // token names are shown in lists – keep them unique
    let existing: Vec<String> = state
        .db
        .tokens()
        .await?
        .into_iter()
        .map(|t| t.name)
        .collect();
    let base = name.clone();
    let mut n = 2;
    while existing.contains(&name) {
        name = format!("{base} ({n})");
        n += 1;
    }
    // pairing hands the TV an access token (no login needed with it)
    let token = auth::random_token(24);
    state
        .db
        .create_token(&name, None, &token, r.allow_cidrs.trim(), true, "token")
        .await?;
    crate::pairing::confirm(&code, token, name.clone(), String::new());
    state.acl_refresh.notify_one();
    tracing::info!(target: "access", "{} paired device {} as token \"{name}\"", u.username, p.device);
    Ok(Json(json!({"ok": true, "name": name})))
}

fn prefs_key(user_id: i64) -> String {
    format!("prefs:user:{user_id}")
}

/// Personal panel settings (language, theme, filters…) kept with the user account so they
/// follow the user to every browser and device.
pub async fn my_prefs(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
) -> ApiResult<Value> {
    let v = state
        .db
        .get_setting(&prefs_key(u.id))
        .await?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}));
    Ok(Json(v))
}

/// Merges the sent keys into the stored profile settings: a string sets a key, `null`
/// removes it, keys not sent stay as they are. Devices send only what they changed, so a
/// browser left open somewhere with old values cannot undo a change made on another one.
pub async fn save_my_prefs(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Json(v): Json<serde_json::Map<String, Value>>,
) -> ApiResult<Value> {
    if v.len() > 32
        || v.iter().any(|(k, x)| {
            !k.starts_with("sdvb-") || k.len() > 40 || !(x.is_string() || x.is_null())
        })
    {
        return Err(ApiError::bad("unexpected preference keys"));
    }
    let key = prefs_key(u.id);
    let mut cur: serde_json::Map<String, Value> = state
        .db
        .get_setting(&key)
        .await?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for (k, x) in v {
        if x.is_null() {
            cur.remove(&k);
        } else {
            cur.insert(k, x);
        }
    }
    if cur.len() > 32 {
        return Err(ApiError::bad("too many preference keys"));
    }
    let s = serde_json::to_string(&cur).map_err(|e| ApiError::bad(e.to_string()))?;
    if s.len() > 32 * 1024 {
        return Err(ApiError::bad("preferences too large"));
    }
    state.db.set_setting(&key, &s).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
pub struct PasswordReq {
    current: String,
    new: String,
}

pub async fn change_password(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    Json(r): Json<PasswordReq>,
) -> ApiResult<Value> {
    if !auth::check_password(&r.current, &u.password_hash).await {
        return Err(ApiError::bad("current password is incorrect"));
    }
    if r.new.chars().count() < 8 {
        return Err(ApiError::bad("password must be at least 8 characters"));
    }
    state
        .db
        .update_user(u.id, Some(&auth::hash_password(&r.new)?), None)
        .await?;
    auth::revoke_view_tickets(u.id);
    ok()
}

// ------------------------------------------------------------ status

pub async fn status(AxState(state): AxState<State>) -> ApiResult<Value> {
    let muxes: HashMap<i64, crate::db::Mux> = state
        .db
        .muxes()
        .await?
        .into_iter()
        .map(|m| (m.id, m))
        .collect();
    let channels = state.db.channels().await?;
    let counts = state.db.status_counts().await?;
    let tuners: Vec<Value> = state
        .tuners
        .status()
        .into_iter()
        .map(|t| {
            let mut v = json!(t);
            if let Some(a) = &t.active {
                if let Some(m) = muxes.get(&a.mux_id) {
                    v["active"]["network_name"] = json!(m.network_name);
                }
            }
            v
        })
        .collect();
    let sessions: Vec<Value> = state
        .hls
        .list()
        .into_iter()
        .filter(|s| !s.done.load(Ordering::Relaxed))
        .map(|s| {
            json!({
                "channel_id": s.channel_id,
                "channel": channels.iter().find(|c| c.id == s.channel_id).map(|c| c.name.clone()),
                "profile": s.profile,
                "adapter": s.adapter.lock().unwrap().clone(),
                "uptime_secs": s.started.elapsed().as_secs(),
                "error": s.error.lock().unwrap().clone(),
            })
        })
        .collect();
    let rec_dir = state.recordings_dir();
    let disk = disk_free(&rec_dir);
    let scan = state.scan.progress.lock().unwrap().clone();
    let epg = state.epg_status.lock().unwrap().clone();
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started.elapsed().as_secs(),
        "tuners": tuners,
        "hls_sessions": sessions,
        "clients": state.clients.list().iter().map(|c| client_json(c)).collect::<Vec<_>>(),
        "counts": {
            "muxes": muxes.len(),
            "services": counts.services,
            "channels": channels.len(),
            "channels_enabled": channels.iter().filter(|c| c.enabled).count(),
            "epg_events": state.db.epg_count().await?,
            "recordings_scheduled": counts.scheduled,
            "recordings_running": counts.recording,
            "recordings_total": counts.recordings,
        },
        "disk": disk,
        "scan": { "running": scan.running, "done": scan.done, "total": scan.total },
        "epg": epg,
        "ffmpeg": state.ffmpeg.lock().unwrap().clone(),
        "load": crate::stats::load_average().map(|l| format!("{:.2} {:.2} {:.2}", l[0], l[1], l[2])),
    })))
}

fn disk_free(path: &std::path::Path) -> Value {
    let mut p = path.to_path_buf();
    while !p.exists() {
        if !p.pop() {
            return Value::Null;
        }
    }
    let Ok(c) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
        return Value::Null;
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Value::Null;
    }
    let total = st.f_blocks as u64 * st.f_frsize as u64;
    let free = st.f_bavail as u64 * st.f_frsize as u64;
    json!({"path": path.to_string_lossy(), "total": total, "free": free})
}

/// Client row for the panel: the raw entry plus derived fields (device name, throughput, duration).
fn client_json(c: &crate::clients::ClientEntry) -> Value {
    let t = now();
    let bytes = c.bytes.load(std::sync::atomic::Ordering::Relaxed);
    let secs = (t - c.started).max(1) as f64;
    let mut v = json!(c);
    v["device"] = json!(crate::clients::device_name(&c.user_agent));
    v["protocol"] = json!(match c.kind.as_str() {
        "hls" => "HLS",
        "ts" => "MPEG-TS",
        "htsp" => "HTSP",
        "recording" => "recording",
        other => other,
    });
    v["duration_secs"] = json!(t - c.started);
    v["avg_bps"] = json!((bytes as f64 * 8.0 / secs) as u64);
    v["idle_secs"] = json!(t - c.last_seen.load(std::sync::atomic::Ordering::Relaxed));
    v
}

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    since: u64,
    category: Option<String>,
    level: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
}

/// Log entries for the Logs page (newest `limit` entries after `since`).
pub async fn logs(Query(q): Query<LogQuery>) -> Js {
    let buf = crate::logbuf::global();
    let entries = buf.query(
        q.since,
        q.category.as_deref().filter(|c| !c.is_empty()),
        q.level.as_deref().filter(|l| !l.is_empty()),
        q.q.as_deref(),
        q.limit.unwrap_or(500).clamp(1, crate::logbuf::KEEP),
    );
    let (counts, last) = buf.summary();
    Json(json!({
        "entries": entries,
        "last_seq": last,
        "categories": crate::logbuf::CATEGORIES.iter().zip(counts).map(|((id, desc), (_, all, bad))| json!({
            "id": id, "description": desc, "count": all, "problems": bad
        })).collect::<Vec<_>>(),
    }))
}

/// Whole log buffer as a text file.
pub async fn logs_download() -> Response {
    let body = crate::logbuf::global().dump();
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"simply-dvb.log\"",
            ),
        ],
        body,
    )
        .into_response()
}

/// Upcoming recordings as a schedule with tuner-conflict detection.
pub async fn recordings_schedule(AxState(state): AxState<State>) -> ApiResult<Value> {
    let t = now();
    let recs: Vec<_> = state
        .db
        .recordings()
        .await?
        .into_iter()
        .filter(|r| {
            (r.status == "scheduled" || r.status == "recording") && r.stop + r.post_padding > t
        })
        .collect();
    let channels = state.db.channels().await?;
    let services = state.db.services(None).await?;
    let mux_of = |channel_id: Option<i64>| -> Option<i64> {
        let c = channels.iter().find(|c| Some(c.id) == channel_id)?;
        services
            .iter()
            .find(|s| Some(s.id) == c.service_id)
            .map(|s| s.mux_id)
    };
    let adapters = state
        .tuners
        .status()
        .iter()
        .filter(|a| a.enabled)
        .count()
        .max(1);
    // every recording's (start, stop) including padding; at each start, count distinct muxes in use
    let mut items: Vec<(i64, i64, Option<i64>, i64)> = recs
        .iter()
        .map(|r| {
            (
                r.start - r.pre_padding,
                r.stop + r.post_padding,
                mux_of(r.channel_id),
                r.id,
            )
        })
        .collect();
    items.sort();
    let mut conflicts = std::collections::HashSet::new();
    for (i, a) in items.iter().enumerate() {
        let overlapping: Vec<&(i64, i64, Option<i64>, i64)> =
            items.iter().filter(|b| b.0 < a.1 && b.1 > a.0).collect();
        let mut muxes: Vec<Option<i64>> = overlapping.iter().map(|b| b.2).collect();
        muxes.sort();
        muxes.dedup();
        if muxes.len() > adapters {
            // later recordings lose (tvheadend-like: first scheduled wins)
            let mut sorted = overlapping.clone();
            sorted.sort_by_key(|b| b.3);
            let mut used: Vec<Option<i64>> = Vec::new();
            for b in sorted {
                if !used.contains(&b.2) {
                    if used.len() >= adapters {
                        conflicts.insert(b.3);
                        continue;
                    }
                    used.push(b.2);
                }
            }
        }
        let _ = i;
    }
    let out: Vec<Value> = recs
        .iter()
        .map(|r| {
            let mut v = json!(r);
            v["mux_id"] = json!(mux_of(r.channel_id));
            v["conflict"] = json!(conflicts.contains(&r.id));
            v
        })
        .collect();
    Ok(Json(
        json!({ "recordings": out, "adapters": adapters, "conflicts": conflicts.len() }),
    ))
}

#[derive(Deserialize)]
pub struct StatsQuery {
    #[serde(default)]
    since: i64,
}

/// Chart history for the overview page (`since` = last sample time already known).
pub async fn stats(AxState(state): AxState<State>, Query(q): Query<StatsQuery>) -> Js {
    Json(json!(state.stats.history(q.since)))
}

pub async fn clients(AxState(state): AxState<State>) -> Js {
    Json(json!(state.clients.list()))
}

// ------------------------------------------------------------ adapters & muxes

pub async fn adapters(AxState(state): AxState<State>) -> Js {
    Json(json!(state.tuners.status()))
}

pub async fn adapters_refresh(AxState(state): AxState<State>) -> ApiResult<Value> {
    let found = state.refresh_adapters().await?;
    Ok(Json(json!({"ok": true, "count": found.len()})))
}

#[derive(Deserialize)]
pub struct AdapterUpdate {
    enabled: bool,
    #[serde(default)]
    priority: i64,
}

pub async fn adapter_update(
    AxState(state): AxState<State>,
    Path(id): Path<String>,
    Json(r): Json<AdapterUpdate>,
) -> ApiResult<Value> {
    state
        .db
        .set_adapter_config(&id, r.enabled, r.priority)
        .await?;
    state.refresh_adapters().await?;
    ok()
}

pub async fn muxes(AxState(state): AxState<State>) -> ApiResult<Value> {
    let muxes = state.db.muxes().await?;
    let services = state.db.services(None).await?;
    let out: Vec<Value> = muxes
        .iter()
        .map(|m| {
            let mut v = json!(m);
            v["services"] = json!(services.iter().filter(|s| s.mux_id == m.id).count());
            v["tuned"] = json!(state.tuners.is_tuned(m.id));
            v["description"] = json!(m.params().describe());
            v["uhf_channel"] = json!(crate::dvb::uhf_channel_of(m.frequency_hz as u64));
            v
        })
        .collect();
    Ok(Json(json!(out)))
}

#[derive(Deserialize)]
pub struct MuxReq {
    delsys: String,
    frequency_mhz: f64,
    #[serde(default = "eight")]
    bandwidth_mhz: u32,
    #[serde(default)]
    plp_id: Option<u32>,
    /// DVB-C: kS/s
    #[serde(default)]
    symbol_rate_ksps: Option<u32>,
    #[serde(default)]
    modulation: Option<String>,
    #[serde(default = "yes")]
    enabled: bool,
}
fn eight() -> u32 {
    8
}
fn yes() -> bool {
    true
}

impl MuxReq {
    fn params(&self) -> Result<TuneParams, ApiError> {
        let delsys = DeliverySystem::parse(&self.delsys)
            .ok_or_else(|| ApiError::bad("system: dvbt, dvbt2 or dvbc"))?;
        if !(40.0..=900.0).contains(&self.frequency_mhz) {
            return Err(ApiError::bad("frequency out of range 40–900 MHz"));
        }
        if ![5, 6, 7, 8].contains(&self.bandwidth_mhz) {
            return Err(ApiError::bad("bandwidth: 5, 6, 7 or 8 MHz"));
        }
        Ok(TuneParams {
            delsys,
            frequency_hz: (self.frequency_mhz * 1_000_000.0).round() as u64,
            bandwidth_hz: self.bandwidth_mhz * 1_000_000,
            plp_id: if delsys.is_cable() { None } else { self.plp_id },
            symbol_rate: delsys
                .is_cable()
                .then(|| self.symbol_rate_ksps.unwrap_or(6900) * 1000),
            modulation: if delsys.is_cable() {
                self.modulation
                    .clone()
                    .filter(|m| m != "auto" && !m.is_empty())
            } else {
                None
            },
        })
    }
}

pub async fn mux_create(AxState(state): AxState<State>, Json(r): Json<MuxReq>) -> ApiResult<Value> {
    let id = state.db.upsert_mux(&r.params()?).await?;
    Ok(Json(json!({"ok": true, "id": id})))
}

pub async fn mux_update(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<MuxReq>,
) -> ApiResult<Value> {
    state.db.update_mux(id, &r.params()?, r.enabled).await?;
    ok()
}

pub async fn mux_delete(AxState(state): AxState<State>, Path(id): Path<i64>) -> ApiResult<Value> {
    state.db.delete_mux(id).await?;
    ok()
}

#[derive(Deserialize)]
pub struct ServicesQuery {
    mux: Option<i64>,
}

pub async fn services(
    AxState(state): AxState<State>,
    Query(q): Query<ServicesQuery>,
) -> ApiResult<Value> {
    let services = state.db.services(q.mux).await?;
    let channels = state.db.channels().await?;
    let out: Vec<Value> = services
        .iter()
        .map(|s| {
            let mut v = service_json(s);
            v["channel_id"] = json!(channels
                .iter()
                .find(|c| c.service_id == Some(s.id))
                .map(|c| c.id));
            v
        })
        .collect();
    Ok(Json(json!(out)))
}

fn service_json(s: &Service) -> Value {
    let streams = s.streams();
    let mut v = json!(s);
    v["streams"] = json!(streams);
    v["video"] = json!(streams
        .iter()
        .find(|x| x.kind.is_video())
        .map(|x| x.kind.label()));
    v["audio"] = json!(streams
        .iter()
        .filter(|x| x.kind.is_audio())
        .map(|x| format!(
            "{}{}",
            x.kind.label(),
            x.lang
                .as_ref()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default()
        ))
        .collect::<Vec<_>>());
    v
}

// ------------------------------------------------------------ skanowanie

pub async fn scan_presets() -> Js {
    Json(json!(crate::dvb::scan::presets()
        .into_iter()
        .map(|(k, v)| json!({"id": k, "name": v}))
        .collect::<Vec<_>>()))
}

pub async fn scan_start(
    AxState(state): AxState<State>,
    Json(r): Json<ScanRequest>,
) -> ApiResult<Value> {
    scanjob::start(&state, r)
        .await
        .map_err(|e| ApiError::bad(format!("{e:#}")))?;
    ok()
}

pub async fn scan_status(AxState(state): AxState<State>) -> Js {
    let mut v = json!(state.scan.progress.lock().unwrap().clone());
    let s = state.settings();
    v["idle_scan"] = json!({
        "enabled": s.idle_scan_hours > 0,
        "every_hours": s.idle_scan_hours,
        "last": scanjob::last_idle_scan(&state).await,
    });
    Json(v)
}

pub async fn scan_cancel(AxState(state): AxState<State>) -> ApiResult<Value> {
    scanjob::stop(&state);
    ok()
}

// ------------------------------------------------------------ channels

/// Briefly plays every enabled channel whose stream list is unknown (scan timed out
/// before its PMT arrived) so the codecs get detected. Runs mux by mux in the
/// background (user priority: it pauses EPG grabbing/idle scans); returns how many channels will be checked.
pub async fn channels_probe(AxState(state): AxState<State>) -> ApiResult<Value> {
    use std::sync::atomic::Ordering;
    if state.probing.load(Ordering::Relaxed) {
        return Ok(Json(
            json!({"ok": true, "running": true, "channels": 0, "muxes": 0}),
        ));
    }
    let services: HashMap<i64, Service> = state
        .db
        .services(None)
        .await?
        .into_iter()
        .map(|s| (s.id, s))
        .collect();
    let mut by_mux: HashMap<i64, Vec<i64>> = HashMap::new();
    for c in state.db.channels().await? {
        let Some(s) = c.service_id.and_then(|id| services.get(&id)) else {
            continue;
        };
        if c.enabled && s.streams().is_empty() {
            by_mux.entry(s.mux_id).or_default().push(c.id);
        }
    }
    let count: usize = by_mux.values().map(|v| v.len()).sum();
    let muxes = by_mux.len();
    if count > 0 {
        state.probing.store(true, Ordering::Relaxed);
        let st = state.clone();
        tokio::spawn(async move {
            for (mux, ids) in by_mux {
                let mut streams = Vec::new();
                for id in ids {
                    match crate::pipeline::open_service(
                        &st,
                        id,
                        "pass",
                        crate::tuner::Priority::Normal,
                    )
                    .await
                    {
                        Ok(s) => streams.push(s),
                        Err(e) => tracing::warn!("stream detection: channel #{id}: {e:#}"),
                    }
                }
                // drain for a few seconds – the PMT repeats at least every 0.5 s
                let until = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
                while tokio::time::Instant::now() < until && !streams.is_empty() {
                    for s in streams.iter_mut() {
                        let _ =
                            tokio::time::timeout(std::time::Duration::from_millis(50), s.rx.recv())
                                .await;
                    }
                }
                tracing::info!("stream detection on mux #{mux} done");
            }
            st.probing.store(false, Ordering::Relaxed);
        });
    }
    Ok(Json(
        json!({"ok": true, "running": count > 0, "channels": count, "muxes": muxes}),
    ))
}

pub async fn channels(AxState(state): AxState<State>) -> ApiResult<Value> {
    let channels = state.db.channels().await?;
    let services: HashMap<i64, Service> = state
        .db
        .services(None)
        .await?
        .into_iter()
        .map(|s| (s.id, s))
        .collect();
    let muxes: HashMap<i64, crate::db::Mux> = state
        .db
        .muxes()
        .await?
        .into_iter()
        .map(|m| (m.id, m))
        .collect();
    let t = now();
    let events = state.db.epg_range(None, t, t + 8 * 3600).await?;
    let mut by_ch: HashMap<i64, Vec<&crate::db::EpgEvent>> = HashMap::new();
    for e in &events {
        by_ch.entry(e.channel_id).or_default().push(e);
    }
    let out: Vec<Value> = channels
        .iter()
        .map(|c| {
            let mut v = json!(c);
            v["uuid"] = json!(c.uuid());
            let svc = c.service_id.and_then(|id| services.get(&id));
            if let Some(s) = svc {
                v["service"] = service_json(s);
                v["kind"] = json!(s.kind);
                if let Some(m) = muxes.get(&s.mux_id) {
                    v["mux"] = json!(m.params().describe());
                    v["mux_id"] = json!(m.id);
                    // the last scan of this mux read its programme list and the service was
                    // not on it: moved away, or put there by a mistaken scan (before 0.1.27)
                    v["missing"] = json!(m.last_scan.is_some_and(|t| s.last_seen < t));
                }
            }
            let evs = by_ch.get(&c.id).cloned().unwrap_or_default();
            v["now"] = json!(evs.iter().find(|e| e.start <= t && e.stop > t));
            v["next"] = json!(evs.iter().find(|e| e.start > t));
            v["icon_url"] = json!(if c.icon.is_empty() {
                Value::Null
            } else {
                json!(format!("/icons/{}.png?v={}", c.id, icon_version(&state, c)))
            });
            v
        })
        .collect();
    Ok(Json(json!(out)))
}

fn icon_version(state: &State, c: &Channel) -> u64 {
    if c.icon == "local" {
        std::fs::metadata(crate::icons::icon_path(state, c.id))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0)
    } else {
        c.icon.len() as u64
    }
}

#[derive(Deserialize)]
pub struct ChannelCreate {
    #[serde(default)]
    service_ids: Vec<i64>,
    #[serde(default)]
    name: Option<String>,
}

pub async fn channel_create(
    AxState(state): AxState<State>,
    Json(r): Json<ChannelCreate>,
) -> ApiResult<Value> {
    let mut ids = Vec::new();
    for sid in r.service_ids {
        let Some(s) = state.db.service(sid).await? else {
            continue;
        };
        if state.db.channel_for_service(sid).await?.is_some() {
            continue;
        }
        let n = state.db.next_channel_number().await?;
        let grp = if s.kind == "radio" { "Radio" } else { "TV" };
        ids.push(
            state
                .db
                .create_channel(n, r.name.as_deref().unwrap_or(&s.name), Some(sid), grp)
                .await?,
        );
    }
    Ok(Json(json!({"ok": true, "ids": ids})))
}

#[derive(Deserialize)]
pub struct ChannelUpdate {
    number: Option<i64>,
    name: Option<String>,
    enabled: Option<bool>,
    grp: Option<String>,
    icon: Option<String>,
    epg_id: Option<String>,
    service_id: Option<Option<i64>>,
}

pub async fn channel_update(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<ChannelUpdate>,
) -> ApiResult<Value> {
    let mut c = state
        .db
        .channel(id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    if let Some(n) = r.number {
        if !(0..=99_999).contains(&n) {
            return Err(ApiError::bad("channel number must be 0–99999"));
        }
        c.number = n;
    }
    if let Some(n) = r.name {
        let n = n.trim().to_string();
        if n.is_empty() || n.len() > 120 {
            return Err(ApiError::bad("channel name must be 1–120 characters"));
        }
        c.name = n;
    }
    if let Some(e) = r.enabled {
        c.enabled = e;
    }
    if let Some(g) = r.grp {
        c.grp = g.trim().chars().take(60).collect();
    }
    if let Some(i) = r.icon {
        let i = i.trim();
        if !(i.is_empty() || i == "local" || i.starts_with("http://") || i.starts_with("https://"))
        {
            return Err(ApiError::bad("icon: http(s) URL or empty"));
        }
        c.icon = i.to_string();
    }
    if let Some(e) = r.epg_id {
        c.epg_id = e.trim().to_string();
    }
    if let Some(s) = r.service_id {
        if let Some(sid) = s {
            state
                .db
                .service(sid)
                .await?
                .ok_or_else(|| ApiError::bad("service does not exist"))?;
        }
        c.service_id = s;
    }
    state.db.update_channel(&c).await?;
    ok()
}

pub async fn channel_delete(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    state.db.delete_channel(id).await?;
    let _ = tokio::fs::remove_file(crate::icons::icon_path(&state, id)).await;
    ok()
}

#[derive(Deserialize)]
pub struct OrderReq {
    ids: Vec<i64>,
}

pub async fn channels_order(
    AxState(state): AxState<State>,
    Json(r): Json<OrderReq>,
) -> ApiResult<Value> {
    state.db.reorder_channels(&r.ids).await?;
    ok()
}

#[derive(Deserialize)]
pub struct MoveReq {
    number: i64,
}

/// Puts a channel under a given number (inline number edit in the channel list).
pub async fn channel_move(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<MoveReq>,
) -> ApiResult<Value> {
    if !(1..=99_999).contains(&r.number) {
        return Err(ApiError::bad("channel numbers go from 1 to 99999"));
    }
    state
        .db
        .channel(id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    state.db.move_channel(id, r.number).await?;
    ok()
}

#[derive(Deserialize)]
pub struct ShareReq {
    enabled: bool,
    #[serde(default)]
    regenerate: bool,
}

pub async fn channel_share(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<ShareReq>,
) -> ApiResult<Value> {
    let mut c = state
        .db
        .channel(id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    if r.regenerate || c.share_token.is_none() {
        c.share_token = Some(auth::random_token(18));
    }
    c.share_enabled = r.enabled;
    state.db.update_channel(&c).await?;
    Ok(Json(
        json!({"ok": true, "token": c.share_token, "enabled": c.share_enabled}),
    ))
}

pub async fn channel_icon_upload(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    body: Bytes,
) -> ApiResult<Value> {
    let mut c = state
        .db
        .channel(id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    crate::icons::save_icon(&state, &mut c, &body)
        .await
        .map_err(|e| ApiError::bad(format!("{e:#}")))?;
    ok()
}

pub async fn channel_icon_delete(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    let mut c = state
        .db
        .channel(id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    c.icon.clear();
    state.db.update_channel(&c).await?;
    let _ = tokio::fs::remove_file(crate::icons::icon_path(&state, id)).await;
    ok()
}

#[derive(Deserialize)]
pub struct IconSearch {
    #[serde(default)]
    ids: Vec<i64>,
    #[serde(default)]
    overwrite: bool,
}

pub async fn icons_search(
    AxState(state): AxState<State>,
    Json(r): Json<IconSearch>,
) -> ApiResult<Value> {
    let channels: Vec<Channel> = state
        .db
        .channels()
        .await?
        .into_iter()
        .filter(|c| r.ids.is_empty() || r.ids.contains(&c.id))
        .filter(|c| c.icon.is_empty() || r.overwrite)
        .collect();
    // a single channel (edit dialog) is answered directly
    if r.ids.len() == 1 {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for mut c in channels {
            match crate::icons::find_icon(&state, &mut c).await {
                Ok(Some(url)) => found.push(json!({"id": c.id, "name": c.name, "url": url})),
                Ok(None) => missing.push(c.name.clone()),
                Err(e) => missing.push(format!("{} ({e:#})", c.name)),
            }
        }
        return Ok(Json(
            json!({"found": found, "missing": missing, "running": false}),
        ));
    }
    // many channels: run in the background (several HTTP lookups per channel) and let the
    // panel poll the progress, so a reverse proxy timeout cannot cut the request off
    {
        let mut job = state.icon_job.lock().unwrap();
        if job.running {
            return Ok(Json(json!(*job)));
        }
        *job = crate::icons::IconJob {
            running: true,
            total: channels.len(),
            ..Default::default()
        };
    }
    let st = state.clone();
    tokio::spawn(async move {
        use futures_util::StreamExt;
        let results = futures_util::stream::iter(channels.into_iter().map(|mut c| {
            let st = st.clone();
            async move {
                let r = crate::icons::find_icon(&st, &mut c).await;
                let mut job = st.icon_job.lock().unwrap();
                job.done += 1;
                match r {
                    Ok(Some(_)) => job.found.push(c.name.clone()),
                    Ok(None) => job.missing.push(c.name.clone()),
                    Err(e) => job.missing.push(format!("{} ({e:#})", c.name)),
                }
            }
        }))
        .buffer_unordered(6)
        .collect::<Vec<()>>();
        results.await;
        st.icon_job.lock().unwrap().running = false;
    });
    Ok(Json(json!(*state.icon_job.lock().unwrap())))
}

/// Progress of the background icon search.
pub async fn icons_search_status(AxState(state): AxState<State>) -> Js {
    Json(json!(*state.icon_job.lock().unwrap()))
}

// ------------------------------------------------------------ EPG

#[derive(Deserialize)]
pub struct EpgQuery {
    from: Option<i64>,
    to: Option<i64>,
    channel: Option<i64>,
}

pub async fn epg(AxState(state): AxState<State>, Query(q): Query<EpgQuery>) -> ApiResult<Value> {
    let from = q.from.unwrap_or_else(|| now() - 3600);
    let to = q.to.unwrap_or(from + 12 * 3600).min(from + 15 * 86400);
    Ok(Json(json!(state.db.epg_range(q.channel, from, to).await?)))
}

pub async fn epg_grab(AxState(state): AxState<State>) -> ApiResult<Value> {
    sqlx::query("UPDATE muxes SET last_epg = NULL")
        .execute(&state.db.pool)
        .await
        .map_err(anyhow::Error::from)?;
    state.epg_wakeup.notify_one();
    ok()
}

pub async fn epg_xmltv(AxState(state): AxState<State>) -> ApiResult<Value> {
    if state.settings().xmltv_sources.iter().all(|s| !s.enabled) {
        return Err(ApiError::bad("no enabled XMLTV sources in settings"));
    }
    crate::epg::import_all(&state).await;
    Ok(Json(json!(state.epg_status.lock().unwrap().clone())))
}

pub async fn epg_status(AxState(state): AxState<State>) -> ApiResult<Value> {
    let st = state.epg_status.lock().unwrap().clone();
    Ok(Json(
        json!({"status": st, "events": state.db.epg_count().await?}),
    ))
}

// ------------------------------------------------------------ recordings

pub async fn recordings(AxState(state): AxState<State>) -> ApiResult<Value> {
    let recs = state.db.recordings().await?;
    let out: Vec<Value> = recs
        .iter()
        .map(|r| {
            let mut v = json!(r);
            v["file_name"] = json!(std::path::Path::new(&r.file)
                .file_name()
                .map(|f| f.to_string_lossy().to_string()));
            v
        })
        .collect();
    Ok(Json(json!(out)))
}

#[derive(Deserialize)]
pub struct RecCreate {
    channel_id: Option<i64>,
    event_id: Option<i64>,
    title: Option<String>,
    start: Option<i64>,
    stop: Option<i64>,
}

pub async fn recording_create(
    AxState(state): AxState<State>,
    Json(r): Json<RecCreate>,
) -> ApiResult<Value> {
    let s = state.settings();
    let (channel_id, title, desc, start, stop) = if let Some(eid) = r.event_id {
        let e = state
            .db
            .epg_event(eid)
            .await?
            .ok_or_else(|| ApiError::not_found("programme does not exist"))?;
        (
            e.channel_id,
            e.title,
            if e.description.is_empty() {
                e.summary
            } else {
                e.description
            },
            e.start,
            e.stop,
        )
    } else {
        let ch = r
            .channel_id
            .ok_or_else(|| ApiError::bad("choose a channel"))?;
        let start = r.start.unwrap_or_else(now);
        let stop = r.stop.ok_or_else(|| ApiError::bad("set the end time"))?;
        (
            ch,
            r.title.unwrap_or_else(|| "Nagranie".into()),
            String::new(),
            start,
            stop,
        )
    };
    if stop <= start || stop.saturating_sub(start) > crate::recorder::MAX_SECS {
        return Err(ApiError::bad("invalid recording time (max. 12 h)"));
    }
    if stop < now() {
        return Err(ApiError::bad("the programme has already ended"));
    }
    let channel = state
        .db
        .channel(channel_id)
        .await?
        .ok_or_else(|| ApiError::not_found("channel does not exist"))?;
    let manual = r.event_id.is_none();
    let pre = if manual {
        0
    } else {
        s.recording_pre_padding_min as i64 * 60
    };
    let post = if manual {
        0
    } else {
        s.recording_post_padding_min as i64 * 60
    };
    let id = state
        .db
        .create_recording(&channel, title.trim(), &desc, start, stop, pre, post)
        .await?;
    state.rec_wakeup.notify_one();
    Ok(Json(json!({"ok": true, "id": id})))
}

#[derive(Deserialize)]
pub struct RecUpdate {
    title: String,
    start: i64,
    stop: i64,
}

pub async fn recording_update(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<RecUpdate>,
) -> ApiResult<Value> {
    let rec = state
        .db
        .recording(id)
        .await?
        .ok_or_else(|| ApiError::not_found("recording does not exist"))?;
    if rec.status != "scheduled" && rec.status != "recording" {
        return Err(ApiError::bad(
            "only scheduled or running recordings can be changed",
        ));
    }
    if r.stop <= r.start || r.stop.saturating_sub(r.start) > crate::recorder::MAX_SECS {
        return Err(ApiError::bad("invalid recording time (max. 12 h)"));
    }
    state
        .db
        .update_recording_times(id, &r.title, r.start, r.stop)
        .await?;
    // the scheduler sleeps until the next start: a start moved earlier must wake it
    state.rec_wakeup.notify_one();
    ok()
}

pub async fn recording_stop(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    if !crate::recorder::stop_recording(&state, id) {
        state.db.set_recording_status(id, "cancelled", "").await?;
    }
    ok()
}

pub async fn recording_delete(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    let rec = state
        .db
        .recording(id)
        .await?
        .ok_or_else(|| ApiError::not_found("recording does not exist"))?;
    crate::recorder::stop_recording(&state, id);
    crate::recorder::remove_recording(&state, &rec).await?;
    ok()
}

// ------------------------------------------------------------ settings

pub async fn settings_get(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
) -> Js {
    let mut s = state.settings();
    if u.role != "admin" {
        // source addresses may carry a login or a key
        for x in &mut s.xmltv_sources {
            x.url = url::Url::parse(&x.url)
                .ok()
                .and_then(|p| Some(format!("{}://{}/…", p.scheme(), p.host_str()?)))
                .unwrap_or_default();
        }
    }
    let mut v = json!(s);
    v["profiles"] = json!(crate::pipeline::PROFILES
        .iter()
        .map(|(k, d)| json!({"id": k, "name": d}))
        .collect::<Vec<_>>());
    v["data_dir"] = json!(state.opts.data_dir);
    // current addresses of DDNS host names used in the access lists
    let mut resolved = serde_json::Map::new();
    for h in crate::acl::all_hosts(&state).await {
        let ips = crate::acl::resolved(&h).unwrap_or_default();
        resolved.insert(
            h,
            json!(ips.iter().map(|i| i.to_string()).collect::<Vec<_>>()),
        );
    }
    v["acl_resolved"] = Value::Object(resolved);
    Json(v)
}

pub async fn settings_put(
    AxState(state): AxState<State>,
    Json(mut s): Json<Settings>,
) -> ApiResult<Value> {
    s.validate().map_err(ApiError::bad)?;
    let acl: Vec<_> = s
        .stream_open_cidrs
        .iter()
        .chain(s.panel_allow_cidrs.iter())
        .cloned()
        .collect();
    resolve_now(&acl).await;
    state.save_settings(s).await?;
    ok()
}

// ------------------------------------------------------------ users

pub async fn users(AxState(state): AxState<State>) -> ApiResult<Value> {
    Ok(Json(json!(state.db.users().await?)))
}

#[derive(Deserialize)]
pub struct UserReq {
    username: Option<String>,
    password: Option<String>,
    role: Option<String>,
}

fn check_role(r: &Option<String>) -> Result<(), ApiError> {
    match r.as_deref() {
        None | Some("admin") | Some("viewer") => Ok(()),
        _ => Err(ApiError::bad("role: admin or viewer")),
    }
}

pub async fn user_create(
    AxState(state): AxState<State>,
    Json(r): Json<UserReq>,
) -> ApiResult<Value> {
    check_role(&r.role)?;
    let name = r.username.unwrap_or_default().trim().to_string();
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || "._-@".contains(c))
    {
        return Err(ApiError::bad("invalid username"));
    }
    let pw = r.password.unwrap_or_default();
    if pw.chars().count() < 8 {
        return Err(ApiError::bad("password must be at least 8 characters"));
    }
    if state.db.user_by_name(&name).await?.is_some() {
        return Err(ApiError::bad("user already exists"));
    }
    let id = state
        .db
        .create_user(
            &name,
            &auth::hash_password(&pw)?,
            r.role.as_deref().unwrap_or("viewer"),
        )
        .await?;
    Ok(Json(json!({"ok": true, "id": id})))
}

pub async fn user_update(
    AxState(state): AxState<State>,
    Extension(CurrentUser(me)): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Json(r): Json<UserReq>,
) -> ApiResult<Value> {
    check_role(&r.role)?;
    if id == me.id && r.role.as_deref().is_some_and(|x| x != "admin") {
        return Err(ApiError::bad(
            "you cannot remove your own administrator role",
        ));
    }
    let hash = match r.password.as_deref().filter(|p| !p.is_empty()) {
        Some(p) if p.chars().count() < 8 => {
            return Err(ApiError::bad("password must be at least 8 characters"))
        }
        Some(p) => Some(auth::hash_password(p)?),
        None => None,
    };
    state
        .db
        .update_user(id, hash.as_deref(), r.role.as_deref())
        .await?;
    if hash.is_some() {
        auth::revoke_view_tickets(id);
    }
    ok()
}

pub async fn user_delete(
    AxState(state): AxState<State>,
    Extension(CurrentUser(me)): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    if id == me.id {
        return Err(ApiError::bad("you cannot delete your own account"));
    }
    state.db.delete_user(id).await?;
    auth::revoke_view_tickets(id);
    ok()
}

// ------------------------------------------------------------ access tokens

pub async fn tokens(AxState(state): AxState<State>) -> ApiResult<Value> {
    Ok(Json(json!(state.db.tokens().await?)))
}

/// A client account (TV or app) as the panel sends it; on update, missing fields stay.
#[derive(Deserialize)]
pub struct TokenReq {
    name: Option<String>,
    /// Login (tvheadend user name). Empty or missing on create: made from the name.
    username: Option<String>,
    /// Own password; missing or empty: generated (create) / unchanged (update).
    password: Option<String>,
    allow_cidrs: Option<String>,
    enabled: Option<bool>,
    can_record: Option<bool>,
    /// On create: "token" (default; the token alone opens access) or "user" (login + password).
    kind: Option<String>,
}

/// Checks an access token / TV user before it is saved: name, login, password and networks.
async fn check_account(state: &State, t: &AccessToken) -> Result<(), ApiError> {
    if t.name.trim().is_empty() {
        return Err(ApiError::bad("enter a name (e.g. Living room TV)"));
    }
    let login = t.username.as_deref().unwrap_or("");
    if t.is_user() && !crate::db::valid_login(login) {
        return Err(ApiError::bad(
            "the login may contain letters, digits and - _ . @ (no spaces)",
        ));
    }
    if t.is_user() && t.token.chars().count() < 8 {
        return Err(ApiError::bad("the password needs at least 8 characters"));
    }
    resolve_now(&parse_cidrs(&t.allow_cidrs).map_err(ApiError::bad)?).await;
    for o in state.db.tokens().await? {
        if o.id == t.id {
            continue;
        }
        if o.name.eq_ignore_ascii_case(t.name.trim()) {
            return Err(ApiError::bad("another token or user already has this name"));
        }
        if o.username
            .as_deref()
            .is_some_and(|u| u.eq_ignore_ascii_case(login))
        {
            return Err(ApiError::bad("another user already has this login"));
        }
        if o.token == t.token {
            return Err(ApiError::bad("choose another password"));
        }
    }
    Ok(())
}

/// Resolves host names of a freshly saved access list so they work immediately.
async fn resolve_now(list: &[crate::acl::AclEntry]) {
    let hosts: Vec<String> = list
        .iter()
        .filter_map(|e| match e {
            crate::acl::AclEntry::Host(h) => Some(h.clone()),
            _ => None,
        })
        .collect();
    if !hosts.is_empty() {
        crate::acl::refresh(hosts).await;
    }
}

pub async fn token_create(
    AxState(state): AxState<State>,
    Json(r): Json<TokenReq>,
) -> ApiResult<Value> {
    let name = r.name.unwrap_or_default().trim().to_string();
    let kind = if r.kind.as_deref() == Some("user") {
        "user"
    } else {
        "token"
    };
    // only a TV user has a login (made from the name when left empty); a token needs none
    let login = if kind == "user" {
        Some(
            match r
                .username
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
            {
                Some(u) => u.to_string(),
                None => {
                    state
                        .db
                        .free_login(&crate::db::login_from_name(&name), None)
                        .await?
                }
            },
        )
    } else {
        None
    };
    let name = if name.is_empty() {
        login.clone().unwrap_or_default()
    } else {
        name
    };
    // a token is always generated; a TV user may choose its password
    let password = match r.password.filter(|p| !p.is_empty() && kind == "user") {
        Some(p) => p,
        None => auth::random_token(24),
    };
    let t = AccessToken {
        id: 0,
        name: name.clone(),
        token: password,
        allow_cidrs: r.allow_cidrs.unwrap_or_default().trim().to_string(),
        enabled: true,
        created_at: 0,
        last_used: None,
        last_ip: None,
        username: login.clone(),
        can_record: r.can_record.unwrap_or(true),
        kind: kind.into(),
    };
    check_account(&state, &t).await?;
    let id = state
        .db
        .create_token(
            &t.name,
            login.as_deref(),
            &t.token,
            &t.allow_cidrs,
            t.can_record,
            kind,
        )
        .await?;
    state.acl_refresh.notify_one();
    Ok(Json(
        json!({"ok": true, "id": id, "token": t.token, "username": login}),
    ))
}

pub async fn token_update(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<TokenReq>,
) -> ApiResult<Value> {
    let mut t = state
        .db
        .token_by_id(id)
        .await?
        .ok_or_else(|| ApiError::not_found("account does not exist"))?;
    if let Some(n) = r.name {
        t.name = n.trim().to_string();
    }
    if let Some(u) = r.username.filter(|_| t.is_user()) {
        t.username = Some(u.trim().to_string());
    }
    // a new password: chosen for a TV user, regenerated for a token
    if let Some(p) = r.password.filter(|p| !p.is_empty()) {
        t.token = if t.is_user() {
            p
        } else {
            auth::random_token(24)
        };
    }
    if let Some(c) = r.allow_cidrs {
        t.allow_cidrs = c.trim().to_string();
    }
    if let Some(e) = r.enabled {
        t.enabled = e;
    }
    if let Some(c) = r.can_record {
        t.can_record = c;
    }
    check_account(&state, &t).await?;
    state.db.update_token(&t).await?;
    state.acl_refresh.notify_one();
    ok()
}

pub async fn token_delete(AxState(state): AxState<State>, Path(id): Path<i64>) -> ApiResult<Value> {
    state.db.delete_token(id).await?;
    ok()
}

/// Ready-made M3U/EPG URLs to copy in the panel.
pub async fn links(
    AxState(state): AxState<State>,
    Extension(CurrentUser(u)): Extension<CurrentUser>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> ApiResult<Value> {
    let base = auth::base_url(&state, peer, &headers);
    let s = state.settings();
    // stream port URL (tvheadend-compatible): same host, port 9981 (unless a public URL is set)
    let stream_base = match state.opts.stream_port {
        Some(port)
            if s.public_url.is_empty()
                && state
                    .stream_port_active
                    .load(std::sync::atomic::Ordering::Relaxed) =>
        {
            // The stream port is plain HTTP (players and TV apps rarely speak TLS to it);
            // only the panel is usually behind an HTTPS proxy – never take its scheme over.
            let rest = base.split_once("://").map(|(_, r)| r).unwrap_or(&base);
            let scheme = "http";
            let host = if rest.starts_with('[') {
                rest.split_once(']')
                    .map(|(h, _)| format!("{h}]"))
                    .unwrap_or(rest.to_string())
            } else {
                rest.split(':').next().unwrap_or(rest).to_string()
            };
            Some(format!("{scheme}://{host}:{port}"))
        }
        _ => None,
    };
    let sb = stream_base.clone().unwrap_or(base.clone());
    let tokens = state.db.tokens().await?;
    let mk = |name: String, q: &str, tq: &str| {
        json!({
            "name": name,
            "m3u": format!("{base}/playlist.m3u{q}"),
            "m3u_hls": format!("{base}/playlist.m3u?format=hls{}", q.replacen('?', "&", 1)),
            "epg": format!("{base}/epg.xml{q}"),
            "tvh_playlist": format!("{sb}/playlist{tq}"),
            "tvh_xmltv": format!("{sb}/xmltv/channels{tq}"),
        })
    };
    let mut list = vec![mk("Local network (no token)".into(), "", "")];
    // links work with access tokens only (a TV user's password never goes into a URL)
    // and only an administrator sees them: a token may allow recording, a viewer may not
    for t in tokens
        .iter()
        .filter(|t| u.role == "admin" && t.enabled && !t.is_user())
    {
        list.push(mk(
            format!("Token: {}", t.name),
            &format!("?token={}", t.token),
            &format!("?auth={}", t.token),
        ));
    }
    Ok(Json(json!({
        "base": base,
        "stream_base": stream_base,
        "stream_port": state.opts.stream_port,
        "stream_port_active": state.stream_port_active.load(std::sync::atomic::Ordering::Relaxed),
        "htsp_port": state.opts.htsp_port,
        "htsp_port_active": state.htsp_port_active.load(std::sync::atomic::Ordering::Relaxed),
        "default_format": s.m3u_format,
        // links follow this fixed address instead of the one the panel is opened at
        "public_url": !s.public_url.is_empty(),
        "links": list,
    })))
}

// ------------------------------------------------------------ recording rules (series)

pub async fn autorecs(AxState(state): AxState<State>) -> ApiResult<Value> {
    Ok(Json(json!(state.db.autorecs().await?)))
}

#[derive(Deserialize)]
pub struct AutoRecReq {
    name: String,
    pattern: String,
    #[serde(default)]
    channel_id: Option<i64>,
    #[serde(default = "yes")]
    enabled: bool,
}

impl AutoRecReq {
    fn check(&self) -> Result<(), ApiError> {
        if self.pattern.trim().is_empty() || self.pattern.len() > 200 {
            return Err(ApiError::bad("enter a title pattern (1–200 characters)"));
        }
        Ok(())
    }
    fn name(&self) -> String {
        let n = self.name.trim();
        if n.is_empty() {
            self.pattern.trim().to_string()
        } else {
            n.chars().take(80).collect()
        }
    }
}

pub async fn autorec_create(
    AxState(state): AxState<State>,
    Json(r): Json<AutoRecReq>,
) -> ApiResult<Value> {
    r.check()?;
    let id = state
        .db
        .create_autorec(&r.name(), r.pattern.trim(), r.channel_id, r.enabled)
        .await?;
    let (created, _) = crate::recorder::run_autorec(&state).await?;
    Ok(Json(json!({"ok": true, "id": id, "scheduled": created})))
}

pub async fn autorec_update(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
    Json(r): Json<AutoRecReq>,
) -> ApiResult<Value> {
    r.check()?;
    state
        .db
        .update_autorec(id, &r.name(), r.pattern.trim(), r.channel_id, r.enabled)
        .await?;
    let (created, _) = crate::recorder::run_autorec(&state).await?;
    Ok(Json(json!({"ok": true, "scheduled": created})))
}

pub async fn autorec_delete(
    AxState(state): AxState<State>,
    Path(id): Path<i64>,
) -> ApiResult<Value> {
    state.db.delete_autorec(id).await?;
    // scheduled (not yet started) recordings from this rule
    sqlx::query(
        "UPDATE recordings SET status = 'cancelled' WHERE autorec_id = ? AND status = 'scheduled'",
    )
    .bind(id)
    .execute(&state.db.pool)
    .await
    .map_err(anyhow::Error::from)?;
    ok()
}

/// Preview: which programmes within the next 48 h match the pattern.
#[derive(Deserialize)]
pub struct AutoRecPreview {
    pattern: String,
    channel_id: Option<i64>,
}

pub async fn autorec_preview(
    AxState(state): AxState<State>,
    Query(q): Query<AutoRecPreview>,
) -> ApiResult<Value> {
    let re = crate::recorder::compile_pattern(&q.pattern);
    let t = now();
    let evs = state.db.epg_range(q.channel_id, t, t + 48 * 3600).await?;
    let m: Vec<_> = evs
        .into_iter()
        .filter(|e| e.start > t && re.is_match(&e.title))
        .take(50)
        .collect();
    Ok(Json(json!(m)))
}

// ------------------------------------------------------------ configuration backup

pub async fn backup(AxState(state): AxState<State>) -> Result<Response, ApiError> {
    let db = &state.db;
    let data = json!({
        "format": "simply-dvb-backup",
        "version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "created": now(),
        "settings": state.settings(),
        "muxes": db.muxes().await?,
        "services": db.services(None).await?,
        "channels": db.channels().await?,
        "autorec": db.autorecs().await?,
        "tokens": db.tokens().await?,
    });
    let name = format!(
        "simply-dvb-backup-{}.json",
        crate::clock::local(now(), "%Y%m%d-%H%M")
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        serde_json::to_string_pretty(&data).map_err(anyhow::Error::from)?,
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct Backup {
    format: String,
    settings: Settings,
    muxes: Vec<crate::db::Mux>,
    services: Vec<Service>,
    channels: Vec<Channel>,
    #[serde(default)]
    autorec: Vec<crate::db::AutoRec>,
    #[serde(default)]
    tokens: Vec<crate::db::AccessToken>,
}

pub async fn restore(AxState(state): AxState<State>, Json(b): Json<Backup>) -> ApiResult<Value> {
    // also accept backups made before the project was renamed
    if b.format != "simply-dvb-backup" && b.format != "simple-dvbt-backup" {
        return Err(ApiError::bad("this is not a simply-dvb backup"));
    }
    let mut settings = b.settings.clone();
    settings.validate().map_err(ApiError::bad)?;
    let mut tx = state.db.pool.begin().await.map_err(anyhow::Error::from)?;
    let e = |x: sqlx::Error| ApiError::from(anyhow::Error::from(x));
    for t in ["autorec", "channels", "services", "muxes", "access_tokens"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {t}")))
            .execute(&mut *tx)
            .await
            .map_err(e)?;
    }
    for m in &b.muxes {
        sqlx::query("INSERT INTO muxes(id, delsys, medium, frequency_hz, bandwidth_hz, plp_id, symbol_rate, modulation, onid, ts_id, network_name, enabled, last_scan, last_epg) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(m.id).bind(&m.delsys).bind(&m.medium).bind(m.frequency_hz).bind(m.bandwidth_hz).bind(m.plp_id).bind(m.symbol_rate).bind(&m.modulation).bind(m.onid)
            .bind(m.ts_id)
            .bind(&m.network_name).bind(m.enabled).bind(m.last_scan).bind(m.last_epg)
            .execute(&mut *tx).await.map_err(e)?;
    }
    for s in &b.services {
        sqlx::query("INSERT INTO services(id, mux_id, sid, name, provider, service_type, kind, lcn, pmt_pid, pcr_pid, streams, scrambled, last_seen) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(s.id).bind(s.mux_id).bind(s.sid).bind(&s.name).bind(&s.provider).bind(s.service_type).bind(&s.kind).bind(s.lcn)
            .bind(s.pmt_pid).bind(s.pcr_pid).bind(&s.streams).bind(s.scrambled).bind(s.last_seen)
            .execute(&mut *tx).await.map_err(e)?;
    }
    for c in &b.channels {
        sqlx::query("INSERT INTO channels(id, number, name, service_id, enabled, grp, icon, epg_id, share_token, share_enabled, created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)")
            .bind(c.id).bind(c.number).bind(&c.name).bind(c.service_id).bind(c.enabled).bind(&c.grp).bind(&c.icon).bind(&c.epg_id)
            .bind(&c.share_token).bind(c.share_enabled).bind(c.created_at)
            .execute(&mut *tx).await.map_err(e)?;
    }
    for a in &b.autorec {
        sqlx::query("INSERT INTO autorec(id, name, pattern, channel_id, enabled, created_at) VALUES(?,?,?,?,?,?)")
            .bind(a.id).bind(&a.name).bind(&a.pattern).bind(a.channel_id).bind(a.enabled).bind(a.created_at)
            .execute(&mut *tx).await.map_err(e)?;
    }
    for t in &b.tokens {
        sqlx::query("INSERT INTO access_tokens(id, name, token, allow_cidrs, enabled, created_at, last_used, username, can_record, kind) VALUES(?,?,?,?,?,?,?,?,?,?)")
            .bind(t.id).bind(&t.name).bind(&t.token).bind(&t.allow_cidrs).bind(t.enabled).bind(t.created_at).bind(t.last_used)
            .bind(t.username.clone()).bind(t.can_record).bind(&t.kind)
            .execute(&mut *tx).await.map_err(e)?;
    }
    tx.commit().await.map_err(e)?;
    state.save_settings(settings).await?;
    Ok(Json(
        json!({"ok": true, "channels": b.channels.len(), "muxes": b.muxes.len()}),
    ))
}

/// Channels known from imported XMLTV sources (e.g. epg.ovh) – for mapping the "EPG ID".
pub async fn xmltv_channels(AxState(state): AxState<State>) -> ApiResult<Value> {
    let list = crate::epg::xmltv_channels(&state).await;
    Ok(Json(json!(list
        .into_iter()
        .map(|(id, names)| json!({"id": id, "names": names}))
        .collect::<Vec<_>>())))
}
