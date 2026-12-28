//! tvheadend JSON API (the subset used by clients such as PVR Live, Sparkle TV and other
//! Android TV "Live Channels" sources): server info, channels, tags, EPG, recordings
//! (list, schedule, cancel, delete) and recording files (`/dvrfile/<uuid>`).
//!
//! Served on the stream port (9981), where tvheadend has it; requests accept parameters
//! both in the query string and as a form body (tvheadend clients use either). Access
//! follows the stream ACL (open networks, token, panel user via HTTP Basic).

use super::public::{self, StreamQuery};
use crate::app::State;
use crate::db::{now, Channel, EpgEvent, Recording};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, RawQuery, State as AxState};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;

/// API version reported in `/api/serverinfo` (tvheadend 4.2.x).
const API_VERSION: i64 = 19;

pub fn routes() -> Router<State> {
    Router::new()
        .route("/api/serverinfo", any(serverinfo))
        .route("/api/config/capabilities", any(capabilities))
        .route("/api/channel/grid", any(channel_grid))
        .route("/api/channel/list", any(channel_list))
        .route("/api/channeltag/grid", any(tag_grid))
        .route("/api/channeltag/list", any(tag_list))
        .route("/api/epg/events/grid", any(epg_grid))
        .route("/api/epg/events/load", any(epg_load))
        .route("/api/simply/lineup", any(lineup))
        .route("/api/dvr/entry/grid", any(dvr_all))
        .route("/api/dvr/entry/grid_upcoming", any(dvr_upcoming))
        .route("/api/dvr/entry/grid_finished", any(dvr_finished))
        .route("/api/dvr/entry/grid_failed", any(dvr_failed))
        .route("/api/dvr/entry/grid_removed", any(empty_grid))
        .route("/api/dvr/entry/create_by_event", any(dvr_create_by_event))
        .route("/api/dvr/entry/create", any(dvr_create))
        .route("/api/dvr/entry/cancel", any(dvr_cancel))
        .route("/api/dvr/entry/stop", any(dvr_cancel))
        .route("/api/dvr/entry/remove", any(dvr_remove))
        .route("/api/dvr/autorec/grid", any(empty_grid))
        .route("/api/dvr/timerec/grid", any(empty_grid))
        .route("/api/dvr/config/grid", any(dvr_config))
        .route("/api/idnode/delete", any(dvr_remove))
        .route("/api/profile/list", any(profile_list))
        .route("/api/status/connections", any(empty_grid))
        .route("/api/status/subscriptions", any(empty_grid))
        .route("/api/status/inputs", any(status_inputs))
        .route("/api/language/list", any(empty_grid))
        .route("/comet/poll", any(comet_poll))
        .route("/dvrfile/{uuid}", get(dvr_file))
}

/// Request parameters from the query string and a form-encoded body.
struct Params(HashMap<String, String>);

impl Params {
    fn new(query: Option<String>, body: &Bytes) -> Self {
        let mut m: HashMap<String, String> = HashMap::new();
        for src in [
            query.unwrap_or_default(),
            String::from_utf8_lossy(body).to_string(),
        ] {
            for (k, v) in url::form_urlencoded::parse(src.as_bytes()) {
                m.insert(k.to_string(), v.to_string());
            }
        }
        Params(m)
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(|s| s.as_str()).filter(|s| !s.is_empty())
    }
    fn i64(&self, k: &str) -> Option<i64> {
        self.get(k).and_then(|v| v.parse().ok())
    }
    fn stream_query(&self) -> StreamQuery {
        serde_json::from_value(json!(self.0)).unwrap_or_default()
    }
    /// `uuid` may be a single value or a JSON list (`["a","b"]`).
    fn uuids(&self) -> Vec<String> {
        let Some(v) = self.get("uuid") else {
            return Vec::new();
        };
        match serde_json::from_str::<Value>(v) {
            Ok(Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
            Ok(Value::String(s)) => vec![s],
            _ => vec![v.to_string()],
        }
    }
}

/// Shared prologue: parameters + stream ACL.
macro_rules! guard {
    ($state:expr, $peer:expr, $headers:expr, $q:expr, $body:expr) => {{
        let p = Params::new($q, &$body);
        if let Err(r) = public::access(&$state, $peer, &$headers, &p.stream_query()).await {
            return r;
        }
        p
    }};
}

/// Did another website make the browser send this? These calls work without a login on the
/// open local network and, like in tvheadend, also as GET – so any page opened at home
/// could otherwise delete recordings with a hidden image. TV apps are not browsers and
/// send none of these headers.
fn foreign_page(headers: &HeaderMap) -> bool {
    use axum::http::header;
    let get = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    if let Some(site) = get("sec-fetch-site") {
        return !matches!(site, "same-origin" | "none");
    }
    let host = get(header::HOST.as_str()).unwrap_or("");
    let same = |u: &str| {
        u.split_once("://")
            .map(|(_, r)| r.split('/').next().unwrap_or(""))
            .is_some_and(|h| h.eq_ignore_ascii_case(host))
    };
    match get("origin").or(get("referer")) {
        Some(from) => !same(from),
        // a browser that hides where the request comes from
        None => get("user-agent").is_some_and(|u| u.starts_with("Mozilla/")),
    }
}

/// Like `guard!`, for requests that change recordings: the account must be allowed to record.
macro_rules! guard_rec {
    ($state:expr, $peer:expr, $headers:expr, $q:expr, $body:expr) => {{
        if foreign_page(&$headers) {
            tracing::warn!(target: "access", "recording request from another website refused ({})", $peer.ip());
            return (
                axum::http::StatusCode::FORBIDDEN,
                Json(json!({"error": "request from another website"})),
            )
                .into_response();
        }
        let p = Params::new($q, &$body);
        match public::access(&$state, $peer, &$headers, &p.stream_query()).await {
            Err(r) => return r,
            Ok(ctx) if !ctx.access.may_record() => {
                tracing::warn!(target: "access", "recording refused for {} – the account may not record", ctx.access.who());
                return (
                    axum::http::StatusCode::FORBIDDEN,
                    Json(json!({"error": "this account may not record"})),
                )
                    .into_response();
            }
            Ok(_) => {}
        }
        p
    }};
}

fn base_url(state: &State, peer: SocketAddr, headers: &HeaderMap) -> String {
    crate::auth::base_url(state, peer, headers)
}

fn rec_uuid(id: i64) -> String {
    format!("{id:032x}")
}

fn rec_id(uuid: &str) -> Option<i64> {
    i64::from_str_radix(uuid.trim_start_matches('0'), 16)
        .ok()
        .or_else(|| (uuid.chars().all(|c| c == '0')).then_some(0))
}

fn tag_uuid(name: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(format!("simply-dvb/tag/{name}").as_bytes());
    d.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn grid(entries: Vec<Value>, p: &Params) -> Json<Value> {
    let total = entries.len();
    let start = p.i64("start").unwrap_or(0).max(0) as usize;
    let limit = p.i64("limit").filter(|l| *l > 0).map(|l| l as usize);
    let page: Vec<Value> = entries
        .into_iter()
        .skip(start)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Json(json!({ "entries": page, "total": total, "totalCount": total }))
}

async fn serverinfo(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let _p = guard!(state, peer, headers, q, body);
    Json(json!({
        "sw_version": format!("4.2.8-simply-dvb-{}", env!("CARGO_PKG_VERSION")),
        "api_version": API_VERSION,
        "name": "Tvheadend",
        "capabilities": CAPABILITIES,
    }))
    .into_response()
}

const CAPABILITIES: [&str; 3] = ["tvadapters", "caclient", "imagecache"];

/// `/api/config/capabilities` – tvheadend returns a plain JSON array of strings.
async fn capabilities(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let _p = guard!(state, peer, headers, q, body);
    Json(json!(CAPABILITIES)).into_response()
}

async fn enabled_channels(state: &State) -> Vec<Channel> {
    state
        .db
        .channels()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.enabled)
        .collect()
}

fn channel_json(c: &Channel, base: &str) -> Value {
    let icon = if c.icon.is_empty() {
        String::new()
    } else {
        format!("imagecache/{}", c.id)
    };
    json!({
        "uuid": c.uuid(),
        "enabled": true,
        "autoname": false,
        "name": c.name,
        "number": c.number,
        "icon": icon,
        "icon_public_url": if icon.is_empty() { String::new() } else { format!("{base}/{icon}") },
        "epgauto": true,
        "epglimit": 0,
        "epggrab": [],
        "dvr_pre_time": 0,
        "dvr_pst_time": 0,
        "epg_running": -1,
        "services": c.service_id.map(|s| vec![format!("{s:032x}")]).unwrap_or_default(),
        "tags": if c.grp.is_empty() { vec![] } else { vec![tag_uuid(&c.grp)] },
        "bouquet": "",
    })
}

async fn channel_grid(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let base = base_url(&state, peer, &headers);
    let list = enabled_channels(&state).await;
    grid(list.iter().map(|c| channel_json(c, &base)).collect(), &p).into_response()
}

async fn channel_list(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let list = enabled_channels(&state).await;
    grid(
        list.iter()
            .map(|c| json!({"key": c.uuid(), "val": c.name}))
            .collect(),
        &p,
    )
    .into_response()
}

fn groups(list: &[Channel]) -> Vec<String> {
    let mut g: Vec<String> = Vec::new();
    for c in list {
        if !c.grp.is_empty() && !g.contains(&c.grp) {
            g.push(c.grp.clone());
        }
    }
    g
}

async fn tag_grid(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let list = enabled_channels(&state).await;
    grid(
        groups(&list)
            .iter()
            .enumerate()
            .map(|(i, g)| {
                json!({
                    "uuid": tag_uuid(g), "enabled": true, "index": i, "name": g,
                    "internal": false, "private": false, "icon": "", "titled_icon": false, "comment": ""
                })
            })
            .collect(),
        &p,
    )
    .into_response()
}

async fn tag_list(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let list = enabled_channels(&state).await;
    grid(
        groups(&list)
            .iter()
            .map(|g| json!({"key": tag_uuid(g), "val": g}))
            .collect(),
        &p,
    )
    .into_response()
}

fn event_json(
    e: &EpgEvent,
    c: &Channel,
    next: Option<i64>,
    dvr: Option<&Recording>,
    base: &str,
) -> Value {
    let mut v = json!({
        "eventId": e.id,
        "episodeId": 0,
        "channelName": c.name,
        "channelUuid": c.uuid(),
        "channelNumber": c.number.to_string(),
        "channelIcon": if c.icon.is_empty() { String::new() } else { format!("{base}/imagecache/{}", c.id) },
        "start": e.start,
        "stop": e.stop,
        "title": e.title,
        "subtitle": "",
        "summary": e.summary,
        "description": if e.description.is_empty() { &e.summary } else { &e.description },
        "genre": crate::htsp::content_type_of(&e.genre).map(|g| vec![g]).unwrap_or_default(),
    });
    if let Some(n) = next {
        v["nextEventId"] = json!(n);
    }
    if let Some(r) = e.rating.filter(|r| *r > 0) {
        v["ageRating"] = json!(r);
    }
    if let Some(r) = dvr {
        v["dvrUuid"] = json!(rec_uuid(r.id));
        v["dvrState"] = json!(if r.status == "recording" {
            "recording"
        } else {
            "scheduled"
        });
    }
    v
}

/// Short programme entry of the lineup.
fn lineup_event(e: &EpgEvent) -> Value {
    let src = if e.summary.is_empty() {
        &e.description
    } else {
        &e.summary
    };
    let mut summary: String = src.chars().take(280).collect();
    if src.chars().count() > 280 {
        summary.push('…');
    }
    json!({
        "id": e.id,
        "title": e.title,
        "start": e.start,
        "stop": e.stop,
        "summary": summary,
        "genre": e.genre,
    })
}

/// `/api/simply/lineup` – simply-dvb extension for client home screens (simply-tv): every
/// enabled channel with the programme now and next, whether it is on a multiplex a tuner has
/// locked right now (watching or previewing it needs no extra tuner), whether it is being
/// recorded, plus the number of idle tuners – all in one request.
async fn lineup(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let _p = guard!(state, peer, headers, q, body);
    let t = now();
    let channels = enabled_channels(&state).await;
    let mux_of: HashMap<i64, i64> = state
        .db
        .services(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id, s.mux_id))
        .collect();
    let (total, free, locked) = state.tuners.summary();
    let events = state
        .db
        .epg_range(None, t, t + 12 * 3600)
        .await
        .unwrap_or_default();
    let mut by_channel: HashMap<i64, Vec<&EpgEvent>> = HashMap::new();
    for e in &events {
        let list = by_channel.entry(e.channel_id).or_default();
        if list.len() < 2 {
            list.push(e);
        }
    }
    let recording: std::collections::HashSet<i64> = state
        .db
        .recordings()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.status == "recording")
        .filter_map(|r| r.channel_id)
        .collect();
    let list: Vec<Value> = channels
        .iter()
        .map(|c| {
            let evs = by_channel.get(&c.id).map(Vec::as_slice).unwrap_or(&[]);
            // the first event may already be the next one when nothing is on air now
            let (now_ev, next_ev) = match evs {
                [a, b, ..] if a.start <= t => (Some(*a), Some(*b)),
                [a, ..] if a.start <= t => (Some(*a), None),
                [a, ..] => (None, Some(*a)),
                [] => (None, None),
            };
            let mux = c.service_id.and_then(|s| mux_of.get(&s).copied());
            json!({
                "id": c.id,
                "uuid": c.uuid(),
                "number": c.number,
                "name": c.name,
                "icon": if c.icon.is_empty() { String::new() } else { format!("imagecache/{}", c.id) },
                "group": c.grp,
                "on_air": mux.is_some_and(|m| locked.contains(&m)),
                "recording": recording.contains(&c.id),
                "now": now_ev.map(lineup_event),
                "next": next_ev.map(lineup_event),
            })
        })
        .collect();
    Json(json!({
        "server_time": t,
        "tuners": { "total": total, "free": free, "locked_muxes": locked.len() },
        "channels": list,
    }))
    .into_response()
}

async fn epg_grid(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let base = base_url(&state, peer, &headers);
    let channels = enabled_channels(&state).await;
    let by_id: HashMap<i64, &Channel> = channels.iter().map(|c| (c.id, c)).collect();
    // "channel" may be a uuid, a name or a number
    let filter = p.get("channel").and_then(|k| {
        channels
            .iter()
            .find(|c| c.uuid() == k || c.name == k || c.number.to_string() == k)
            .map(|c| c.id)
    });
    if p.get("channel").is_some() && filter.is_none() {
        return grid(Vec::new(), &p).into_response();
    }
    let t = now();
    let to = p.i64("stop").or(p.i64("end")).unwrap_or(t + 14 * 86400);
    let from = if p.get("mode") == Some("now") {
        t
    } else {
        p.i64("start_time").unwrap_or(t)
    };
    let mut events = state
        .db
        .epg_range(filter, from, to)
        .await
        .unwrap_or_default();
    if let Some(title) = p.get("title").map(str::to_lowercase) {
        events.retain(|e| e.title.to_lowercase().contains(&title));
    }
    if p.get("mode") == Some("now") {
        events.retain(|e| e.start <= t && e.stop > t);
    }
    let recs = state.db.recordings().await.unwrap_or_default();
    let dvr: HashMap<(i64, i64), &Recording> = recs
        .iter()
        .filter(|r| r.status == "scheduled" || r.status == "recording")
        .filter_map(|r| r.channel_id.map(|c| ((c, r.start), r)))
        .collect();
    let mut out = Vec::with_capacity(events.len());
    for (i, e) in events.iter().enumerate() {
        let Some(c) = by_id.get(&e.channel_id) else {
            continue;
        };
        let next = events
            .get(i + 1)
            .filter(|n| n.channel_id == e.channel_id)
            .map(|n| n.id);
        out.push(event_json(
            e,
            c,
            next,
            dvr.get(&(e.channel_id, e.start)).copied(),
            &base,
        ));
    }
    let total = out.len();
    let mut j = grid(out, &p).0;
    j["totalCount"] = json!(total);
    Json(j).into_response()
}

async fn epg_load(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let base = base_url(&state, peer, &headers);
    let id = p.i64("eventId").unwrap_or(0);
    let Ok(Some(e)) = state.db.epg_event(id).await else {
        return Json(json!({"entries": []})).into_response();
    };
    let Ok(Some(c)) = state.db.channel(e.channel_id).await else {
        return Json(json!({"entries": []})).into_response();
    };
    Json(json!({"entries": [event_json(&e, &c, None, None, &base)]})).into_response()
}

// ---------------------------------------------------------------- recordings

fn dvr_json(r: &Recording, channels: &HashMap<i64, Channel>, base: &str) -> Value {
    let ch = r.channel_id.and_then(|id| channels.get(&id));
    let (status, sched) = match r.status.as_str() {
        "scheduled" => ("Scheduled for recording", "scheduled"),
        "recording" => ("Running", "recording"),
        "completed" => ("Completed OK", "completed"),
        "failed" if r.size > 0 => ("Completed with errors", "completedError"),
        "failed" => ("Recording failed", "completedError"),
        _ => ("Cancelled", "completedRerecord"),
    };
    let start_real = r.start - r.pre_padding;
    let stop_real = r.stop + r.post_padding;
    json!({
        "uuid": rec_uuid(r.id),
        "enabled": true,
        "create": r.created_at,
        "start": r.start,
        "start_extra": r.pre_padding / 60,
        "start_real": start_real,
        "stop": r.stop,
        "stop_extra": r.post_padding / 60,
        "stop_real": stop_real,
        "duration": r.stop - r.start,
        "channel": ch.map(|c| c.uuid()).unwrap_or_default(),
        "channel_icon": ch.filter(|c| !c.icon.is_empty()).map(|c| format!("{base}/imagecache/{}", c.id)).unwrap_or_default(),
        "channelname": r.channel_name,
        "title": {"und": r.title},
        "disp_title": r.title,
        "disp_subtitle": "",
        "disp_description": r.description,
        "description": {"und": r.description},
        "pri": 2,
        "retention": 0,
        "removal": 0,
        "config_name": "default",
        "owner": "simply-dvb",
        "creator": "simply-dvb",
        "filename": r.file,
        "filesize": r.size,
        "errorcode": if r.error.is_empty() { 0 } else { 1 },
        "errors": if r.error.is_empty() { 0 } else { 1 },
        "data_errors": 0,
        "status": status,
        "sched_status": sched,
        "url": if r.file.is_empty() { String::new() } else { format!("dvrfile/{}", rec_uuid(r.id)) },
        "autorec": r.autorec_id.map(|a| a.to_string()).unwrap_or_default(),
        "comment": r.error,
    })
}

async fn dvr_list(
    state: &State,
    peer: SocketAddr,
    headers: &HeaderMap,
    p: &Params,
    keep: fn(&Recording) -> bool,
) -> Response {
    let base = base_url(state, peer, headers);
    let channels: HashMap<i64, Channel> = state
        .db
        .channels()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c.id, c))
        .collect();
    let mut recs: Vec<Recording> = state
        .db
        .recordings()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(keep)
        .collect();
    recs.sort_by_key(|r| r.start);
    grid(
        recs.iter().map(|r| dvr_json(r, &channels, &base)).collect(),
        p,
    )
    .into_response()
}

async fn dvr_all(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    dvr_list(&state, peer, &headers, &p, |_| true).await
}

async fn dvr_upcoming(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    dvr_list(&state, peer, &headers, &p, |r| {
        r.status == "scheduled" || r.status == "recording"
    })
    .await
}

async fn dvr_finished(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    dvr_list(&state, peer, &headers, &p, |r| {
        r.status == "completed" || (r.status == "failed" && r.size > 0)
    })
    .await
}

async fn dvr_failed(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    dvr_list(&state, peer, &headers, &p, |r| {
        r.status == "cancelled" || (r.status == "failed" && r.size == 0)
    })
    .await
}

async fn empty_grid(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let _p = guard!(state, peer, headers, q, body);
    Json(json!({"entries": [], "total": 0, "totalCount": 0})).into_response()
}

async fn dvr_config(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let s = state.settings();
    grid(
        vec![json!({
            "uuid": "00000000000000000000000000000001", "enabled": true, "name": "", "profile": "pass",
            "pre-extra-time": s.recording_pre_padding_min, "post-extra-time": s.recording_post_padding_min,
            "retention-days": s.recordings_keep_days, "comment": "Default profile"
        })],
        &p,
    )
    .into_response()
}

async fn profile_list(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    grid(
        ["pass", "aac", "h264"]
            .iter()
            .map(|k| json!({"key": k, "val": k}))
            .collect(),
        &p,
    )
    .into_response()
}

async fn status_inputs(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    // `?channel=<id>`: only the tuner currently carrying that channel's multiplex
    // (used by the simply-tv player for its tuner overlay)
    let mut only_mux: Option<i64> = None;
    if let Some(id) = p.get("channel").and_then(|v| v.parse::<i64>().ok()) {
        let sid = state
            .db
            .channel(id)
            .await
            .ok()
            .flatten()
            .and_then(|c| c.service_id);
        if let Some(sid) = sid {
            only_mux = state.db.service(sid).await.ok().flatten().map(|s| s.mux_id);
        }
        if only_mux.is_none() {
            only_mux = Some(-1);
        }
    }
    // host load for the player overlay (simply-tv draws a CPU sparkline)
    let host = state.stats.latest();
    let host_cpu = host.as_ref().and_then(|s| s.cpu);
    let host_proc_cpu = host.as_ref().and_then(|s| s.proc_cpu);
    let host_temp = host.as_ref().and_then(|s| s.temp);
    // `?since=<unix s>`: the samples newer than that from the statistics history the
    // server keeps anyway (every 2 s, 15 minutes) – the simply-tv tuner card draws its
    // charts from it, so they show the last minutes at once instead of starting empty
    let hist = p
        .i64("since")
        .map(|since| state.stats.history(since.max(crate::db::now() - 900)));
    let host_hist: Option<Vec<Value>> = hist.as_ref().map(|h| {
        h.samples
            .iter()
            .map(|s| json!([s.t, s.cpu, s.proc_cpu]))
            .collect()
    });
    grid(
        state
            .tuners
            .status()
            .iter()
            .filter(|t| match only_mux {
                Some(m) => t.active.as_ref().is_some_and(|a| a.mux_id == m),
                None => true,
            })
            .map(|t| {
                let a = t.active.as_ref();
                let sig = a.map(|a| &a.signal);
                let tuned = a.and_then(|a| a.tuned.as_ref());
                json!({
                    "uuid": t.id, "input": t.name, "stream": a.map(|a| a.tuning.clone()).unwrap_or_default(),
                    "subs": a.map(|a| a.subscribers).unwrap_or(0),
                    "weight": 0,
                    "signal": sig.and_then(|s| s.strength_pct).map(|v| (v * 655.35) as i64).unwrap_or(0),
                    "signal_scale": 2,
                    "snr": sig.and_then(|s| s.snr_db).map(|v| (v * 1000.0) as i64).unwrap_or(0),
                    "snr_scale": 1,
                    "unc": sig.and_then(|s| s.uncorrected).unwrap_or(0),
                    "bps": a.map(|a| a.bitrate_bps).unwrap_or(0),
                    "te": a.map(|a| a.ts.tei_errors).unwrap_or(0),
                    "cc": a.map(|a| a.ts.cc_errors).unwrap_or(0),
                    // simply-dvb extras (plain units)
                    "adapter": t.id,
                    "delivery_systems": t.delivery_systems,
                    "driver": t.device.driver,
                    "bus": t.device.bus,
                    "locked": sig.map(|s| s.locked).unwrap_or(false),
                    "strength_pct": sig.and_then(|s| s.strength_pct),
                    "strength_dbm": sig.and_then(|s| s.strength_dbm),
                    "snr_db": sig.and_then(|s| s.snr_db),
                    "ber": sig.and_then(|s| s.ber),
                    "modulation": tuned.and_then(|x| x.modulation.clone()),
                    "code_rate": tuned.and_then(|x| x.code_rate.clone()),
                    "guard_interval": tuned.and_then(|x| x.guard_interval.clone()),
                    "transmission_mode": tuned.and_then(|x| x.transmission_mode.clone()),
                    "pid_filtered": a.map(|a| a.pid_filtered).unwrap_or(false),
                    "uptime": a.map(|a| a.uptime_secs).unwrap_or(0),
                    "packets": a.map(|a| a.ts.packets).unwrap_or(0),
                    "status_ms": a.map(|a| a.status_ms),
                    "read_gap_ms": a.map(|a| a.read_gap_ms),
                    "history": hist.as_ref().map(|h| {
                        h.tuners
                            .get(&t.id)
                            .map(|v| {
                                v.iter()
                                    .map(|x| json!([x.t, x.strength, x.snr, x.bitrate]))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    }),
                    "host_history": host_hist,
                    "server_cpu": host_cpu,
                    "server_proc_cpu": host_proc_cpu,
                    "server_temp": host_temp,
                })
            })
            .collect(),
        &p,
    )
    .into_response()
}

/// tvheadend's push channel; clients poll it – answer "nothing new" after a short wait.
async fn comet_poll(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard!(state, peer, headers, q, body);
    let boxid = p.get("boxid").map(String::from).unwrap_or_else(|| {
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).ok();
        b.iter().map(|x| format!("{x:02x}")).collect()
    });
    if p.get("boxid").is_some() {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
    Json(json!({"boxid": boxid, "messages": []})).into_response()
}

#[allow(clippy::too_many_arguments)]
async fn create_recording(
    state: &State,
    channel: &Channel,
    title: &str,
    desc: &str,
    start: i64,
    stop: i64,
    pre_min: Option<i64>,
    post_min: Option<i64>,
) -> Result<i64, String> {
    if stop <= start || stop < now() || stop.saturating_sub(start) > crate::recorder::MAX_SECS {
        return Err("invalid time".into());
    }
    let s = state.settings();
    let pre = crate::recorder::padding_secs(pre_min.unwrap_or(s.recording_pre_padding_min as i64));
    let post =
        crate::recorder::padding_secs(post_min.unwrap_or(s.recording_post_padding_min as i64));
    let id = state
        .db
        .create_recording(channel, title.trim(), desc, start, stop, pre, post)
        .await
        .map_err(|e| e.to_string())?;
    state.rec_wakeup.notify_one();
    tracing::info!(target: "access", "recording scheduled via tvheadend API: {title} ({})", channel.name);
    Ok(id)
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
}

async fn dvr_create_by_event(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard_rec!(state, peer, headers, q, body);
    // event_id may be a number or a JSON list of numbers
    let ids: Vec<i64> = match p.get("event_id").map(serde_json::from_str::<Value>) {
        Some(Ok(Value::Array(a))) => a.iter().filter_map(|x| x.as_i64()).collect(),
        Some(Ok(Value::Number(n))) => n.as_i64().into_iter().collect(),
        _ => p.i64("event_id").into_iter().collect(),
    };
    if ids.is_empty() {
        return bad("event_id required");
    }
    let mut uuids = Vec::new();
    for id in ids {
        let Ok(Some(e)) = state.db.epg_event(id).await else {
            return bad("event does not exist");
        };
        let Ok(Some(c)) = state.db.channel(e.channel_id).await else {
            return bad("channel does not exist");
        };
        let desc = if e.description.is_empty() {
            &e.summary
        } else {
            &e.description
        };
        match create_recording(&state, &c, &e.title, desc, e.start, e.stop, None, None).await {
            Ok(r) => uuids.push(rec_uuid(r)),
            Err(e) => return bad(&e),
        }
    }
    Json(json!({"uuid": uuids})).into_response()
}

async fn dvr_create(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard_rec!(state, peer, headers, q, body);
    let Some(conf) = p
        .get("conf")
        .and_then(|c| serde_json::from_str::<Value>(c).ok())
    else {
        return bad("conf required");
    };
    let key = conf["channel"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| conf["channel"].to_string());
    let channels = state.db.channels().await.unwrap_or_default();
    let Some(c) = channels.iter().find(|c| {
        c.uuid() == key || c.name == key || c.number.to_string() == key || c.id.to_string() == key
    }) else {
        return bad("channel does not exist");
    };
    let title = match &conf["title"] {
        Value::Object(m) => m
            .values()
            .next()
            .and_then(|v| v.as_str())
            .unwrap_or("Recording")
            .to_string(),
        Value::String(s) => s.clone(),
        _ => "Recording".into(),
    };
    let desc = match &conf["description"] {
        Value::Object(m) => m
            .values()
            .next()
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        Value::String(s) => s.clone(),
        _ => String::new(),
    };
    let (Some(start), Some(stop)) = (conf["start"].as_i64(), conf["stop"].as_i64()) else {
        return bad("start and stop required");
    };
    match create_recording(
        &state,
        c,
        &title,
        &desc,
        start,
        stop,
        conf["start_extra"].as_i64(),
        conf["stop_extra"].as_i64(),
    )
    .await
    {
        Ok(id) => Json(json!({"uuid": rec_uuid(id)})).into_response(),
        Err(e) => bad(&e),
    }
}

async fn dvr_cancel(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard_rec!(state, peer, headers, q, body);
    for u in p.uuids() {
        if let Some(id) = rec_id(&u) {
            if !crate::recorder::stop_recording(&state, id) {
                let _ = state.db.set_recording_status(id, "cancelled", "").await;
            }
        }
    }
    Json(json!({})).into_response()
}

async fn dvr_remove(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: Bytes,
) -> Response {
    let p = guard_rec!(state, peer, headers, q, body);
    for u in p.uuids() {
        if let Some(id) = rec_id(&u) {
            crate::recorder::stop_recording(&state, id);
            if let Ok(Some(r)) = state.db.recording(id).await {
                let _ = crate::recorder::remove_recording(&state, &r).await;
                tracing::info!(target: "access", "recording deleted via tvheadend API: {}", r.title);
            }
        }
    }
    Json(json!({})).into_response()
}

/// Recording file by tvheadend uuid (`/dvrfile/<uuid>`), with Range support.
async fn dvr_file(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(uuid): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    let Some(id) = rec_id(uuid.split('.').next().unwrap_or(&uuid)) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    public::recording_file_by_id(&state, peer, &headers, id, q).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rec_uuid_roundtrip() {
        for id in [0, 1, 255, 123456] {
            assert_eq!(rec_id(&rec_uuid(id)), Some(id));
        }
        assert_eq!(rec_id("zz"), None);
    }

    #[test]
    fn other_websites_cannot_change_recordings() {
        let h = |list: &[(&'static str, &'static str)]| {
            let mut m = HeaderMap::new();
            m.insert("host", "10.0.0.2:9981".parse().unwrap());
            for (k, v) in list {
                m.insert(*k, v.parse().unwrap());
            }
            m
        };
        let ff = ("user-agent", "Mozilla/5.0 (X11)");
        assert!(!foreign_page(&h(&[])));
        assert!(!foreign_page(&h(&[("user-agent", "okhttp/4.12")])));
        assert!(!foreign_page(&h(&[
            ff,
            ("referer", "http://10.0.0.2:9981/x")
        ])));
        assert!(!foreign_page(&h(&[ff, ("sec-fetch-site", "same-origin")])));
        assert!(foreign_page(&h(&[ff, ("referer", "http://evil.example/")])));
        assert!(foreign_page(&h(&[ff, ("origin", "null")])));
        assert!(foreign_page(&h(&[ff, ("sec-fetch-site", "cross-site")])));
        assert!(foreign_page(&h(&[ff])));
    }

    #[test]
    fn params_merge_query_and_form() {
        let p = Params::new(
            Some("limit=5&start=1".into()),
            &Bytes::from_static(b"uuid=%5B%22a%22%2C%22b%22%5D&auth=x"),
        );
        assert_eq!(p.i64("limit"), Some(5));
        assert_eq!(p.uuids(), vec!["a", "b"]);
        assert_eq!(p.get("auth"), Some("x"));
    }
}
