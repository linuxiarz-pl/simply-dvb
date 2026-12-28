//! tvheadend compatibility: the same HTTP paths, identifiers (UUID), authentication
//! parameters (`auth=`, `ticket=`, HTTP Basic) and profile names, so apps configured
//! for tvheadend (port 9981) work unchanged.
//!
//! | tvheadend                                   | simply-dvb                       |
//! |---------------------------------------------|-----------------------------------|
//! | `/playlist`, `/playlist/channels(.m3u)`     | playlist of all channels          |
//! | `/playlist/auth/channels`, `/playlist/ticket/channels` | same as above          |
//! | `/playlist/channelid/<id>` (+ number/name/uuid) | single-channel playlist (VLC) |
//! | `/stream/channelid/<id>` (+ channelnumber/channelname/channel/<uuid>) | MPEG-TS |
//! | `/xmltv`, `/xmltv/channels`                 | XMLTV                             |
//! | `/imagecache/<id>`                          | channel icon                      |

use super::public::{self, StreamQuery};
use crate::app::State;
use crate::auth::{self, StreamAccess};
use crate::db::Channel;
use axum::extract::{ConnectInfo, Path, Query, State as AxState};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Channel not found").into_response()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Finds a channel by tvheadend key kind.
pub async fn find_channel(state: &State, kind: &str, key: &str) -> Option<Channel> {
    let key = decode(key);
    let key = key
        .trim_end_matches(".m3u")
        .trim_end_matches(".m3u8")
        .trim_end_matches(".ts");
    let channels = state.db.channels().await.ok()?;
    match kind {
        "channelid" => key
            .parse::<i64>()
            .ok()
            .and_then(|id| channels.into_iter().find(|c| c.id == id)),
        "channelnumber" => {
            let n = key.split('.').next()?.parse::<i64>().ok()?;
            channels
                .into_iter()
                .filter(|c| c.enabled)
                .find(|c| c.number == n)
        }
        "channel" => channels
            .into_iter()
            .find(|c| c.uuid().eq_ignore_ascii_case(key)),
        "channelname" => {
            let k = crate::epg::norm_name(key);
            channels
                .into_iter()
                .filter(|c| c.enabled)
                .find(|c| c.name.eq_ignore_ascii_case(key) || crate::epg::norm_name(&c.name) == k)
        }
        _ => None,
    }
}

fn line_attr(s: &str) -> String {
    s.replace('"', "'").replace(['\n', '\r'], " ")
}

/// Playlist in tvheadend format (links `/stream/channelid/<id>`).
pub fn tvh_m3u(channels: &[Channel], base: &str, auth_q: &str, profile: &str) -> String {
    // Byte-for-byte the attribute set and order of tvheadend 4.2/4.3
    // (`tvg-logo`, `tvg-id`, `tvg-chno`, then the name), so apps that parse the
    // playlist with a fixed layout see no difference. Extra attributes live in /playlist.m3u.
    let mut out = String::from("#EXTM3U\n");
    for c in channels.iter().filter(|c| c.enabled) {
        let logo = if c.icon.is_empty() {
            String::new()
        } else {
            format!(
                " tvg-logo=\"{base}/imagecache/{}{}\"",
                c.id,
                if auth_q.is_empty() {
                    String::new()
                } else {
                    format!("?{auth_q}")
                }
            )
        };
        out.push_str(&format!(
            "#EXTINF:-1{logo} tvg-id=\"{}\" tvg-chno=\"{}\",{}\n",
            line_attr(&c.xmltv_id()),
            c.number,
            c.name.replace(['\n', '\r'], " ")
        ));
        let mut q = vec![];
        if !auth_q.is_empty() {
            q.push(auth_q.to_string());
        }
        q.push(format!("profile={profile}"));
        out.push_str(&format!(
            "{base}/stream/channelid/{}?{}\n",
            c.id,
            q.join("&")
        ));
    }
    out
}

/// tvheadend-style authentication parameter (`auth=<token>`; `ticket=` for a panel user,
/// whose cookie does not reach VLC; `share=` for a public channel link).
fn auth_param(a: &StreamAccess, q: &StreamQuery) -> String {
    match a {
        StreamAccess::Token(t) => format!("auth={}", t.token),
        StreamAccess::Share(_) => q
            .share_param()
            .map(|s| format!("share={s}"))
            .unwrap_or_default(),
        _ => a.link_query(),
    }
}

fn m3u_response(body: String, filename: &str) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "audio/x-mpegurl; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{}\"", filename.replace('"', "")),
            ),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        body,
    )
        .into_response()
}

/// `/playlist`, `/playlist/channels`, `/playlist/auth/channels` …
pub async fn playlist_all(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<StreamQuery>,
) -> Response {
    let ctx = match public::access(&state, peer, &headers, &q).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if matches!(ctx.access, StreamAccess::Share(_)) {
        return public::unauthorized();
    }
    let profile = q.profile().unwrap_or_else(|_| "pass".into());
    let base = auth::base_url(&state, peer, &headers);
    let channels = state.db.channels().await.unwrap_or_default();
    m3u_response(
        tvh_m3u(&channels, &base, &auth_param(&ctx.access, &q), &profile),
        "channels.m3u",
    )
}

pub async fn playlist_all_sub(
    st: AxState<State>,
    ci: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(_rest): Path<String>,
    q: Query<StreamQuery>,
) -> Response {
    playlist_all(st, ci, headers, q).await
}

pub async fn playlist_all_sub2(
    st: AxState<State>,
    ci: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((_a, _b)): Path<(String, String)>,
    q: Query<StreamQuery>,
) -> Response {
    playlist_all(st, ci, headers, q).await
}

/// `/playlist/channelid/<id>` etc. – single-channel playlist (e.g. to open in VLC).
pub async fn playlist_one(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, key)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    if !matches!(
        kind.as_str(),
        "channelid" | "channelnumber" | "channel" | "channelname"
    ) {
        // e.g. /playlist/auth/channels
        return playlist_all(AxState(state), ConnectInfo(peer), headers, Query(q)).await;
    }
    let ctx = match public::access(&state, peer, &headers, &q).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(c) = find_channel(&state, &kind, &key).await else {
        return not_found();
    };
    if !ctx.access.allows_channel(c.id) {
        return public::unauthorized();
    }
    let profile = q.profile().unwrap_or_else(|_| "pass".into());
    let base = auth::base_url(&state, peer, &headers);
    let body = tvh_m3u(
        std::slice::from_ref(&c),
        &base,
        &auth_param(&ctx.access, &q),
        &profile,
    );
    m3u_response(body, &format!("{}.m3u", crate::recorder::sanitize(&c.name)))
}

/// `/stream/channelid/<id>`, `/stream/channelnumber/<n>`, `/stream/channelname/<name>`, `/stream/channel/<uuid>`.
pub async fn stream(
    AxState(state): AxState<State>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, key)): Path<(String, String)>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let Some(c) = find_channel(&state, &kind, &key).await else {
        return not_found();
    };
    public::ts_stream_id(&state, peer, &headers, c.id, &q).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_decode() {
        assert_eq!(decode("TVP%201%20HD"), "TVP 1 HD");
        assert_eq!(decode("Polsat+News"), "Polsat News");
        assert_eq!(decode("%C5%9Al%C4%85sk"), "Śląsk");
        assert_eq!(decode("100%ąć"), "100%ąć"); // not a byte boundary inside "ą"
    }
}
