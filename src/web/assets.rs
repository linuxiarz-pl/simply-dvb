//! Panel assets embedded in the binary.

use crate::app::State;
use axum::extract::Path;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;

// Single CSS/JS files with unique names (content hash) – see build.rs.
include!(concat!(env!("OUT_DIR"), "/asset_names.rs"));
const INDEX: &str = include_str!("../../web/index.html");
const CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/app.css"));
const JS: &str = include_str!(concat!(env!("OUT_DIR"), "/app.js"));
const FAVICON: &str = include_str!("../../web/favicon.svg");

fn head_assets() -> String {
    format!(
        r#"<link rel="stylesheet" href="/assets/{CSS_NAME}"><script defer src="/assets/{JS_NAME}"></script>"#
    )
}

/// Assets for the stream port: player files (/watch page) and an info page at "/".
pub fn stream_routes() -> Router<State> {
    Router::new()
        .route("/", get(|| async {
            Html(message_page(
                "simply-dvb",
                "Stream port: /playlist, /playlist.m3u, /xmltv, /epg.xml, /stream/channelid/<id>, /hls/<id>/index.m3u8",
            ))
        }))
        .route("/assets/{file}", get(asset))
        .route("/favicon.ico", get(|| async { svg(FAVICON) }))
}

pub fn routes() -> Router<State> {
    Router::new()
        .route("/", get(index))
        .route("/assets/{file}", get(asset))
        .route("/favicon.ico", get(|| async { svg(FAVICON) }))
}

fn svg(s: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        s,
    )
        .into_response()
}

async fn index() -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("content-security-policy"),
                csp(),
            ),
        ],
        Html(INDEX.replace("__ASSETS__", &head_assets())),
    )
        .into_response()
}

fn csp() -> &'static str {
    "default-src 'self'; img-src 'self' data: https: http:; media-src 'self' blob:; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'self'"
}

async fn asset(Path(file): Path<String>) -> Response {
    let (ct, body) = if file == CSS_NAME {
        ("text/css; charset=utf-8", CSS)
    } else if file == JS_NAME {
        ("application/javascript; charset=utf-8", JS)
    } else if file == "favicon.svg" {
        return svg(FAVICON);
    } else {
        return (StatusCode::NOT_FOUND, "").into_response();
    };
    (
        [
            (header::CONTENT_TYPE, ct),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn message_page(title: &str, msg: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{t}</title>{a}</head>
<body class="bare"><main class="message"><div class="brand-mark">s/d</div><h1>{t}</h1><p>{m}</p></main></body></html>"#,
        t = esc(title),
        m = esc(msg),
        a = head_assets()
    )
}

/// Public single-channel player page (share link).
pub fn watch_page(
    channel_id: i64,
    name: &str,
    token: &str,
    video: &str,
    audio: &str,
    server: &str,
    transcode: bool,
) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{n} – {s}</title><link rel="icon" href="/assets/favicon.svg">{a}</head>
<body class="bare watch">
<header class="watch-head"><div class="brand-mark">s/d</div><div><div class="eyebrow">Live broadcast</div><h1>{n}</h1></div></header>
<main class="watch-main"><div id="player" class="player" data-channel="{id}" data-share="{tok}" data-video="{vc}" data-audio="{ac}" data-transcode="{tc}"></div>
<p class="muted small">Shared by {s}</p></main>
</body></html>"#,
        n = esc(name),
        s = esc(server),
        a = head_assets(),
        id = channel_id,
        tok = esc(token),
        vc = esc(video),
        ac = esc(audio),
        tc = if transcode { 1 } else { 0 }
    )
}
