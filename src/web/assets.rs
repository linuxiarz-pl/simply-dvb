//! Panel assets embedded in the binary.

use crate::app::State;
use axum::extract::Path;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;

// Single CSS/JS files with unique names (content hash) – see build.rs.
include!(concat!(env!("OUT_DIR"), "/asset_names.rs"));
const INDEX: &str = include_str!("../../web/index.html");
const CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/app.css"));
const JS: &str = include_str!(concat!(env!("OUT_DIR"), "/app.js"));
// compressed once at build time (best level), sent as is
const CSS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.css.gz"));
const JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.js.gz"));
const FAVICON: &str = include_str!("../../web/favicon.svg");
const ICON_192: &[u8] = include_bytes!("../../web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../web/icon-512.png");

/// Service worker: makes the panel installable as an app (PWA). It only answers page
/// navigations when the server is unreachable – streams, API calls and assets always go
/// straight to the network.
const SERVICE_WORKER: &str = r#"self.addEventListener('install', function (e) { self.skipWaiting(); });
self.addEventListener('activate', function (e) { e.waitUntil(self.clients.claim()); });
self.addEventListener('fetch', function (e) {
  if (e.request.mode !== 'navigate') return;
  e.respondWith(fetch(e.request).catch(function () {
    return new Response('<!doctype html><meta name=viewport content="width=device-width"><body style="background:#131615;color:#ddd;font:15px sans-serif;padding:24px"><h2>simply-dvb</h2><p>The server is not reachable. Check the connection and try again.</p>', { headers: { 'Content-Type': 'text/html; charset=utf-8' } });
  }));
});
self.addEventListener('notificationclick', function (e) {
  e.notification.close();
  var url = (e.notification.data && e.notification.data.url) || '/';
  e.waitUntil(self.clients.matchAll({ type: 'window' }).then(function (list) {
    for (var i = 0; i < list.length; i++) { if ('focus' in list[i]) { list[i].navigate(url); return list[i].focus(); } }
    return self.clients.openWindow(url);
  }));
});
"#;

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
        .route("/manifest.webmanifest", get(manifest))
        .route(
            "/sw.js",
            get(|| async {
                (
                    [
                        (
                            header::CONTENT_TYPE,
                            "application/javascript; charset=utf-8",
                        ),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    SERVICE_WORKER,
                )
            }),
        )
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

/// Web app manifest: "Add to home screen" opens the panel full screen like an app.
async fn manifest(axum::extract::State(state): axum::extract::State<State>) -> Response {
    let name = state.settings().server_name;
    let body = serde_json::json!({
        "name": name,
        "short_name": name.chars().take(12).collect::<String>(),
        "description": "DVB-T/T2/C TV server",
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "background_color": "#050605",
        "theme_color": "#050605",
        "icons": [
            {"src": "/assets/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any maskable"},
            {"src": "/assets/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any maskable"}
        ],
        "shortcuts": [
            {"name": "TV", "url": "/#/tv"},
            {"name": "TV guide", "url": "/#/epg"},
            {"name": "Recordings", "url": "/#/recordings"}
        ]
    });
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body.to_string(),
    )
        .into_response()
}

async fn index() -> Response {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(INDEX.replace("__ASSETS__", &head_assets())),
    )
        .into_response()
}

pub const CSP: &str =
    "default-src 'self'; img-src 'self' data: https: http:; media-src 'self' blob:; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'self'; base-uri 'self'; form-action 'self'; object-src 'none'";

async fn asset(headers: HeaderMap, Path(file): Path<String>) -> Response {
    let (ct, body, gz) = if file == CSS_NAME {
        ("text/css; charset=utf-8", CSS, CSS_GZ)
    } else if file == JS_NAME {
        ("application/javascript; charset=utf-8", JS, JS_GZ)
    } else if file == "favicon.svg" {
        return svg(FAVICON);
    } else if file == "icon-192.png" || file == "icon-512.png" {
        return (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            if file == "icon-192.png" {
                ICON_192
            } else {
                ICON_512
            },
        )
            .into_response();
    } else {
        return (StatusCode::NOT_FOUND, "").into_response();
    };
    const FOREVER: &str = "public, max-age=31536000, immutable";
    if accepts_gzip(&headers) {
        return (
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, FOREVER),
                (header::CONTENT_ENCODING, "gzip"),
                (header::VARY, "accept-encoding"),
            ],
            gz,
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, ct),
            (header::CACHE_CONTROL, FOREVER),
            (header::VARY, "accept-encoding"),
        ],
        body,
    )
        .into_response()
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',').any(|e| {
                let mut p = e.split(';').map(str::trim);
                p.next() == Some("gzip")
                    && !p.any(|q| matches!(q, "q=0" | "q=0.0" | "q=0.00" | "q=0.000"))
            })
        })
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
<main class="watch-main"><div id="player" class="player" data-channel="{id}" data-share="{tok}" data-video="{vc}" data-audio="{ac}" data-transcode="{tc}" data-title="{n}"></div>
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
