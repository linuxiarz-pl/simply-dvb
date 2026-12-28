//! HTSP server (tvheadend's binary protocol, port 9982 by default).
//!
//! Lets clients written for tvheadend connect unchanged: Kodi "Tvheadend HTSP Client",
//! TVHClient, PVR Live, Headent, Movian and others. Implemented: hello/authenticate,
//! asynchronous metadata (tags, channels, EPG, recordings with live updates), EPG queries,
//! live subscriptions (elementary-stream frames as `muxpkt`), HTTP tickets, recording
//! management and file access for playing recordings.
//!
//! Authentication: clients from the "networks without a token" ACL need no credentials;
//! otherwise the password is an access token (tvheadend digest: SHA-1(password + challenge)).

pub mod frames;
pub mod msg;

use crate::app::State;
use crate::clients::NewClient;
use crate::db::{now, Channel, EpgEvent, Recording};
use crate::pipeline::open_service;
use crate::ts::packet::{self, Aligner};
use crate::ts::pes;
use crate::ts::tables::EsKind;
use crate::tuner::Priority;
use anyhow::Result;
use msg::{Msg, Val};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

/// Highest HTSP version answered in `hello` (tvheadend 4.2/4.3 level).
pub const VERSION: i64 = 34;
/// Messages queued per connection before live packets start being dropped.
const QUEUE: usize = 4096;

/// Accepts HTSP connections until `stop` turns true.
pub async fn serve(state: State, listener: TcpListener, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((sock, peer)) => {
                    let st = state.clone();
                    tokio::spawn(async move {
                        if let Err(e) = session(st, sock, peer).await {
                            tracing::debug!("htsp {peer}: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("htsp accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            },
            r = stop.changed() => {
                if r.is_err() || *stop.borrow_and_update() {
                    break;
                }
            }
        }
    }
}

/// Aborts the wrapped task when dropped.
struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
enum Access {
    None,
    Network,
    Token(String),
}

struct Session {
    state: State,
    ip: IpAddr,
    tx: mpsc::Sender<Vec<u8>>,
    challenge: [u8; 32],
    access: Access,
    client: String,
    subs: HashMap<i64, Task>,
    files: HashMap<i64, std::fs::File>,
    next_file: i64,
    meta: Option<Task>,
    refresh: Arc<Notify>,
    /// The signed-in client account may schedule / stop / delete recordings.
    can_record: bool,
    /// Signed in as a TV user (login + password): stream URLs get short-lived tickets.
    user_login: bool,
}

async fn session(state: State, sock: TcpStream, peer: SocketAddr) -> Result<()> {
    let _ = sock.set_nodelay(true);
    let ip = match peer.ip() {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    let (mut rd, mut wr) = sock.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if wr.write_all(&m).await.is_err() {
                break;
            }
        }
    });
    let _writer = Task(writer);
    let mut challenge = [0u8; 32];
    getrandom::fill(&mut challenge).map_err(|e| anyhow::anyhow!("{e}"))?;
    let open = crate::settings::ip_in(&state.settings().stream_open_cidrs, ip);
    let mut s = Session {
        state,
        ip,
        tx,
        challenge,
        access: if open { Access::Network } else { Access::None },
        client: String::new(),
        subs: HashMap::new(),
        files: HashMap::new(),
        next_file: 1,
        meta: None,
        refresh: Arc::new(Notify::new()),
        can_record: true,
        user_login: false,
    };
    tracing::debug!("htsp: connection from {peer}");
    loop {
        let mut len = [0u8; 4];
        if rd.read_exact(&mut len).await.is_err() {
            break;
        }
        let n = u32::from_be_bytes(len) as usize;
        let max = if s.allowed() {
            msg::MAX_MESSAGE
        } else {
            msg::MAX_ANONYMOUS
        };
        if n > max {
            anyhow::bail!("message too large ({n} bytes)");
        }
        let mut body = vec![0u8; n];
        rd.read_exact(&mut body).await?;
        let m = Msg::decode(&body)?;
        let seq = m.get("seq").cloned();
        let method = m.get_str("method").unwrap_or("").to_string();
        let mut reply = match s.handle(&method, &m).await {
            Ok(r) => r,
            Err(e) => Msg::new().str("error", &format!("{e:#}")),
        };
        if let Some(seq) = seq {
            reply = reply.set("seq", seq);
        }
        if s.tx.send(reply.encode()).await.is_err() {
            break;
        }
        // the initial metadata sync starts after the reply to enableAsyncMetadata
        if method == "enableAsyncMetadata" && s.allowed() && s.meta.is_none() {
            let epg = m.get_i64("epg").unwrap_or(0) != 0;
            let max_time = m.get_i64("epgMaxTime").filter(|t| *t > 0);
            let task = tokio::spawn(metadata_task(
                s.state.clone(),
                s.tx.clone(),
                epg,
                max_time,
                s.refresh.clone(),
            ));
            s.meta = Some(Task(task));
        }
    }
    tracing::debug!("htsp: {peer} ({}) disconnected", s.client);
    Ok(())
}

impl Session {
    fn allowed(&self) -> bool {
        !matches!(self.access, Access::None)
    }

    /// Checks a username/digest pair (tvheadend: SHA-1(password + challenge)) against access tokens.
    async fn try_auth(&mut self, m: &Msg) {
        let Some(digest) = m.get_bin("digest") else {
            return;
        };
        let open = matches!(self.access, Access::Network);
        if !open && !crate::auth::login_allowed(&self.state, self.ip) {
            tracing::warn!(target: "access", "HTSP: too many failed logins from {}", self.ip);
            return;
        }
        let Ok(tokens) = self.state.db.tokens().await else {
            return;
        };
        let user = m.get_str("username").unwrap_or("");
        for t in tokens.into_iter().filter(|t| t.enabled) {
            let mut h = Sha1::new();
            h.update(t.token.as_bytes());
            h.update(self.challenge);
            // like tvheadend: login + password (see auth::login_matches for old setups)
            if h.finalize().as_slice() == digest && crate::auth::login_matches(&t, user) {
                let cidr_ok = t.allow_cidrs.trim().is_empty()
                    || crate::settings::parse_cidrs(&t.allow_cidrs)
                        .map(|n| crate::settings::ip_in(&n, self.ip))
                        .unwrap_or(false);
                if cidr_ok {
                    tracing::info!(target: "access", "HTSP: token “{}” accepted from {} ({})", t.name, self.ip, self.client.trim());
                    crate::auth::touch_token(&self.state, &t, self.ip).await;
                    self.can_record = t.can_record;
                    self.user_login = t.is_user();
                    self.access = Access::Token(t.token);
                } else {
                    tracing::warn!(target: "access", "HTSP: token “{}” not allowed from {}", t.name, self.ip);
                }
                return;
            }
        }
        if matches!(self.access, Access::Network) {
            // the open local network does not need a login: keep that access
            tracing::info!(
                target: "access",
                "HTSP: login '{}' from {} not recognised – local network access",
                m.get_str("username").unwrap_or(""),
                self.ip
            );
            return;
        }
        crate::auth::login_failed(&self.state, self.ip);
        tracing::warn!(
            target: "access",
            "HTSP authentication failed for '{}' from {} ({})",
            m.get_str("username").unwrap_or(""),
            self.ip,
            self.client.trim()
        );
    }

    async fn handle(&mut self, method: &str, m: &Msg) -> Result<Msg> {
        // also in the open local network: the token identifies the device (panel: last used)
        if m.get("digest").is_some() && matches!(self.access, Access::None | Access::Network) {
            self.try_auth(m).await;
        }
        match method {
            "hello" => {
                self.client = format!(
                    "{} {}",
                    m.get_str("clientname").unwrap_or("?"),
                    m.get_str("clientversion").unwrap_or("")
                );
                tracing::info!(
                    "htsp: {} from {} (HTSP v{})",
                    self.client.trim(),
                    self.ip,
                    m.get_i64("htspversion").unwrap_or(0)
                );
                return Ok(Msg::new()
                    .int("htspversion", VERSION)
                    .str("servername", "simply-dvb")
                    .str("serverversion", env!("CARGO_PKG_VERSION"))
                    .list(
                        "servercapability",
                        vec![Val::Str("linuxdvb".into()), Val::Str("imagecache".into())],
                    )
                    .bin("challenge", self.challenge.to_vec())
                    .str("webroot", ""));
            }
            "authenticate" => {
                return Ok(if self.allowed() {
                    Msg::new()
                } else {
                    Msg::new().int("noaccess", 1)
                });
            }
            "getSysTime" => {
                let off = chrono::Local::now().offset().local_minus_utc() as i64 / 60;
                return Ok(Msg::new()
                    .int("time", now())
                    .int("timezone", -off)
                    .int("gmtoffset", off));
            }
            _ => {}
        }
        if !self.allowed() {
            return Ok(Msg::new().int("noaccess", 1).str("error", "No access"));
        }
        if !self.can_record
            && matches!(
                method,
                "addDvrEntry"
                    | "updateDvrEntry"
                    | "cancelDvrEntry"
                    | "stopDvrEntry"
                    | "deleteDvrEntry"
                    | "addAutorecEntry"
                    | "updateAutorecEntry"
                    | "deleteAutorecEntry"
                    | "addTimerecEntry"
                    | "updateTimerecEntry"
                    | "deleteTimerecEntry"
            )
        {
            tracing::warn!(target: "access", "HTSP: {method} refused for {} – the account may not record", self.ip);
            return Ok(Msg::new()
                .int("noaccess", 1)
                .str("error", "This account may not record"));
        }
        let st = self.state.clone();
        Ok(match method {
            "enableAsyncMetadata" => Msg::new(),
            "getDiskSpace" => {
                let dir = st.recordings_dir();
                let free = crate::recorder::free_space(&dir).unwrap_or(0);
                Msg::new()
                    .int("freediskspace", free as i64)
                    .int("totaldiskspace", total_space(&dir).unwrap_or(free) as i64)
            }
            "getChannel" => {
                let id = m.get_i64("channelId").unwrap_or(0);
                let snap = Snapshot::load(&st).await?;
                let c = snap
                    .channels
                    .iter()
                    .find(|c| c.id == id)
                    .ok_or_else(|| anyhow::anyhow!("Channel does not exist"))?;
                snap.channel_msg(c)
            }
            "getEvent" => {
                let id = m.get_i64("eventId").unwrap_or(0);
                let e = st
                    .db
                    .epg_event(id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Event does not exist"))?;
                let next = st
                    .db
                    .epg_range(Some(e.channel_id), e.stop, e.stop + 1)
                    .await?
                    .into_iter()
                    .find(|x| x.start >= e.stop);
                event_msg(&e, next.as_ref().map(|n| n.id), &HashMap::new())
            }
            "getEvents" => {
                let t = now();
                let max = m
                    .get_i64("maxTime")
                    .filter(|x| *x > 0)
                    .unwrap_or(t + 14 * 86400);
                let mut list = match (m.get_i64("eventId"), m.get_i64("channelId")) {
                    (Some(eid), _) => match st.db.epg_event(eid).await? {
                        Some(e) => st.db.epg_range(Some(e.channel_id), e.start, max).await?,
                        None => Vec::new(),
                    },
                    (None, Some(ch)) => st.db.epg_range(Some(ch), t, max).await?,
                    (None, None) => st.db.epg_range(None, t - 3600, max).await?,
                };
                if let Some(n) = m.get_i64("numFollowing").filter(|n| *n > 0) {
                    list.truncate(n as usize + 1);
                }
                let dvr = dvr_by_event(&st).await;
                let mut events = Vec::new();
                for (i, e) in list.iter().enumerate() {
                    let next = list
                        .get(i + 1)
                        .filter(|n| n.channel_id == e.channel_id)
                        .map(|n| n.id);
                    events.push(Val::Map(event_msg(e, next, &dvr)));
                }
                Msg::new().list("events", events)
            }
            "epgQuery" => {
                let q = m.get_str("query").unwrap_or("");
                let re = crate::recorder::compile_pattern(q);
                let t = now();
                let list: Vec<EpgEvent> = st
                    .db
                    .epg_range(m.get_i64("channelId"), t, t + 14 * 86400)
                    .await?
                    .into_iter()
                    .filter(|e| re.is_match(&e.title))
                    .take(1000)
                    .collect();
                if m.get_i64("full").unwrap_or(0) == 1 {
                    let dvr = dvr_by_event(&st).await;
                    Msg::new().list(
                        "events",
                        list.iter()
                            .map(|e| Val::Map(event_msg(e, None, &dvr)))
                            .collect(),
                    )
                } else {
                    Msg::new().list("eventIds", list.iter().map(|e| Val::S64(e.id)).collect())
                }
            }
            "getTicket" => {
                let ticket = match &self.access {
                    // a TV user's password never goes into a URL: a ticket for it
                    Access::Token(t) if self.user_login => crate::auth::issue_ticket(t),
                    Access::Token(t) => t.clone(),
                    _ => String::new(),
                };
                let path = if let Some(ch) = m.get_i64("channelId") {
                    format!("/stream/channelid/{ch}")
                } else if let Some(id) = m.get_i64("dvrId") {
                    format!("/recordings/{id}/file")
                } else {
                    anyhow::bail!("channelId or dvrId required");
                };
                Msg::new().str("path", &path).str("ticket", &ticket)
            }
            "getProfiles" => Msg::new().list(
                "profiles",
                [
                    ("pass", "Original stream"),
                    ("aac", "Audio transcoded to AAC"),
                    ("h264", "Transcoded to H.264 720p"),
                ]
                .iter()
                .map(|(n, c)| Val::Map(Msg::new().str("uuid", n).str("name", n).str("comment", c)))
                .collect(),
            ),
            "getDvrConfigs" => Msg::new().list(
                "dvrconfigs",
                vec![Val::Map(
                    Msg::new()
                        .str("uuid", "default")
                        .str("name", "")
                        .str("comment", "Default profile"),
                )],
            ),
            "subscribe" => {
                let sub = m.get_i64("subscriptionId").unwrap_or(0);
                let ch = m.get_i64("channelId").unwrap_or(0);
                self.subs.remove(&sub);
                let task = tokio::spawn(subscription(
                    st.clone(),
                    self.tx.clone(),
                    sub,
                    ch,
                    self.ip,
                    self.client.clone(),
                ));
                self.subs.insert(sub, Task(task));
                Msg::new()
            }
            "unsubscribe" => {
                let sub = m.get_i64("subscriptionId").unwrap_or(0);
                if self.subs.remove(&sub).is_some() {
                    let _ = self
                        .tx
                        .send(
                            Msg::method("subscriptionStop")
                                .int("subscriptionId", sub)
                                .encode(),
                        )
                        .await;
                }
                Msg::new()
            }
            // no timeshift: weight/speed/skip requests are accepted and ignored
            "subscriptionChangeWeight"
            | "subscriptionSpeed"
            | "subscriptionSkip"
            | "subscriptionSeek"
            | "subscriptionLive"
            | "subscriptionFilterStream" => Msg::new(),
            "addDvrEntry" => self.add_dvr(m).await?,
            "updateDvrEntry" => {
                let id = m.get_i64("id").unwrap_or(0);
                let r = st
                    .db
                    .recording(id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Recording does not exist"))?;
                let start = m.get_i64("start").unwrap_or(r.start);
                let stop = m.get_i64("stop").unwrap_or(r.stop);
                if stop <= start || stop.saturating_sub(start) > crate::recorder::MAX_SECS {
                    anyhow::bail!("Invalid time");
                }
                st.db
                    .update_recording_times(id, m.get_str("title").unwrap_or(&r.title), start, stop)
                    .await?;
                st.rec_wakeup.notify_one();
                self.refresh.notify_one();
                Msg::new().int("success", 1)
            }
            "cancelDvrEntry" | "stopDvrEntry" => {
                let id = m.get_i64("id").unwrap_or(0);
                if !crate::recorder::stop_recording(&st, id) {
                    st.db.set_recording_status(id, "cancelled", "").await?;
                }
                self.refresh.notify_one();
                Msg::new().int("success", 1)
            }
            "deleteDvrEntry" => {
                let id = m.get_i64("id").unwrap_or(0);
                crate::recorder::stop_recording(&st, id);
                if let Some(r) = st.db.recording(id).await? {
                    crate::recorder::remove_recording(&st, &r).await?;
                }
                self.refresh.notify_one();
                Msg::new().int("success", 1)
            }
            "fileOpen" => self.file_open(m).await?,
            "fileRead" => {
                let id = m.get_i64("id").unwrap_or(0);
                let size = m.get_i64("size").unwrap_or(0).clamp(0, 4 << 20) as usize;
                let f = self
                    .files
                    .get_mut(&id)
                    .ok_or_else(|| anyhow::anyhow!("Unknown file id"))?;
                if let Some(off) = m.get_i64("offset") {
                    f.seek(SeekFrom::Start(off.max(0) as u64))?;
                }
                let mut buf = vec![0u8; size];
                let mut n = 0;
                while n < size {
                    match f.read(&mut buf[n..])? {
                        0 => break,
                        k => n += k,
                    }
                }
                buf.truncate(n);
                Msg::new().bin("data", buf)
            }
            "fileSeek" => {
                let id = m.get_i64("id").unwrap_or(0);
                let off = m.get_i64("offset").unwrap_or(0);
                let f = self
                    .files
                    .get_mut(&id)
                    .ok_or_else(|| anyhow::anyhow!("Unknown file id"))?;
                let pos = match m.get_str("whence").unwrap_or("SEEK_SET") {
                    "SEEK_CUR" => f.seek(SeekFrom::Current(off))?,
                    "SEEK_END" => f.seek(SeekFrom::End(off))?,
                    _ => f.seek(SeekFrom::Start(off.max(0) as u64))?,
                };
                Msg::new().int("offset", pos as i64)
            }
            "fileStat" => {
                let id = m.get_i64("id").unwrap_or(0);
                let f = self
                    .files
                    .get(&id)
                    .ok_or_else(|| anyhow::anyhow!("Unknown file id"))?;
                let md = f.metadata()?;
                Msg::new()
                    .int("size", md.len() as i64)
                    .int("mtime", mtime(&md))
            }
            "fileClose" => {
                self.files.remove(&m.get_i64("id").unwrap_or(0));
                Msg::new()
            }
            other => {
                tracing::debug!("htsp: unsupported method {other}");
                Msg::new().str("error", "Method not found")
            }
        })
    }

    async fn add_dvr(&mut self, m: &Msg) -> Result<Msg> {
        let st = &self.state;
        let s = st.settings();
        let (channel_id, title, desc, start, stop) = if let Some(eid) = m.get_i64("eventId") {
            let Some(e) = st.db.epg_event(eid).await? else {
                return Ok(Msg::new()
                    .int("success", 0)
                    .str("error", "Event does not exist"));
            };
            let d = if e.description.is_empty() {
                e.summary.clone()
            } else {
                e.description.clone()
            };
            (e.channel_id, e.title, d, e.start, e.stop)
        } else {
            let (Some(ch), Some(start), Some(stop)) = (
                m.get_i64("channelId"),
                m.get_i64("start"),
                m.get_i64("stop"),
            ) else {
                return Ok(Msg::new()
                    .int("success", 0)
                    .str("error", "eventId or channelId, start and stop are required"));
            };
            (
                ch,
                m.get_str("title").unwrap_or("Recording").to_string(),
                m.get_str("description").unwrap_or("").to_string(),
                start,
                stop,
            )
        };
        if stop <= start || stop < now() || stop.saturating_sub(start) > crate::recorder::MAX_SECS {
            return Ok(Msg::new().int("success", 0).str("error", "Invalid time"));
        }
        let Some(channel) = st.db.channel(channel_id).await? else {
            return Ok(Msg::new()
                .int("success", 0)
                .str("error", "Channel does not exist"));
        };
        let pre = m
            .get_i64("startExtra")
            .map(crate::recorder::padding_secs)
            .unwrap_or(s.recording_pre_padding_min as i64 * 60);
        let post = m
            .get_i64("stopExtra")
            .map(crate::recorder::padding_secs)
            .unwrap_or(s.recording_post_padding_min as i64 * 60);
        let id = st
            .db
            .create_recording(&channel, title.trim(), &desc, start, stop, pre, post)
            .await?;
        st.rec_wakeup.notify_one();
        self.refresh.notify_one();
        tracing::info!(
            "htsp: recording scheduled by {}: {title}",
            self.client.trim()
        );
        Ok(Msg::new().int("success", 1).int("id", id))
    }

    async fn file_open(&mut self, m: &Msg) -> Result<Msg> {
        let file = m.get_str("file").unwrap_or("").trim_start_matches('/');
        let path = if let Some(id) = file.strip_prefix("dvrfile/").or(file.strip_prefix("dvr/")) {
            let id: i64 = id.parse().unwrap_or(0);
            let r = self
                .state
                .db
                .recording(id)
                .await?
                .filter(|r| !r.file.is_empty())
                .ok_or_else(|| anyhow::anyhow!("File not found"))?;
            std::path::PathBuf::from(r.file)
        } else if let Some(id) = file.strip_prefix("imagecache/") {
            crate::icons::icon_path(&self.state, id.parse().unwrap_or(0))
        } else {
            anyhow::bail!("File not found");
        };
        if self.files.len() >= 32 {
            anyhow::bail!("Too many open files");
        }
        let f = std::fs::File::open(&path).map_err(|_| anyhow::anyhow!("File not found"))?;
        let md = f.metadata()?;
        let id = self.next_file;
        self.next_file += 1;
        self.files.insert(id, f);
        Ok(Msg::new()
            .int("id", id)
            .int("size", md.len() as i64)
            .int("mtime", mtime(&md)))
    }
}

fn mtime(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn total_space(path: &std::path::Path) -> Option<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        if !p.pop() {
            return None;
        }
    }
    let c = std::ffi::CString::new(p.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_blocks as u64 * st.f_frsize as u64)
}

// ---------------------------------------------------------------- metadata

/// Stable numeric tag id for a channel group name.
fn tag_id(name: &str) -> i64 {
    let d = sha2::Sha256::digest(format!("simply-dvb/tag/{name}").as_bytes());
    (u32::from_be_bytes([d[0], d[1], d[2], d[3]]) & 0x7FFF_FFFF).max(1) as i64
}

/// DVB content type (major category in the top 4 bits) from the stored genre name.
pub fn content_type_of(genre: &str) -> Option<i64> {
    content_type(genre)
}

fn content_type(genre: &str) -> Option<i64> {
    (1..=0xB_u8)
        .find(|g| crate::ts::tables::genre_name(g << 4) == Some(genre))
        .map(|g| (g as i64) << 4)
}

/// Recording id by EPG event (channel + start), for `dvrId` in events.
async fn dvr_by_event(st: &State) -> HashMap<(i64, i64), i64> {
    st.db
        .recordings()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.status == "scheduled" || r.status == "recording")
        .filter_map(|r| r.channel_id.map(|c| ((c, r.start), r.id)))
        .collect()
}

fn event_msg(e: &EpgEvent, next: Option<i64>, dvr: &HashMap<(i64, i64), i64>) -> Msg {
    let mut m = Msg::new()
        .int("eventId", e.id)
        .int("channelId", e.channel_id)
        .int("start", e.start)
        .int("stop", e.stop)
        .str("title", &e.title)
        .str_opt("summary", &e.summary)
        .str_opt("description", &e.description);
    if let Some(ct) = content_type(&e.genre) {
        m = m.int("contentType", ct);
    }
    if let Some(r) = e.rating.filter(|r| *r > 0) {
        m = m.int("ageRating", r);
    }
    if let Some(n) = next {
        m = m.int("nextEventId", n);
    }
    if let Some(d) = dvr.get(&(e.channel_id, e.start)) {
        m = m.int("dvrId", *d);
    }
    m
}

fn dvr_msg(r: &Recording) -> Msg {
    let state = match r.status.as_str() {
        "scheduled" => "scheduled",
        "recording" => "recording",
        "completed" => "completed",
        "failed" if r.size > 0 => "completed",
        _ => "missed",
    };
    let mut m = Msg::new()
        .int("id", r.id)
        .str("idStr", &format!("{:032x}", r.id))
        .int("start", r.start)
        .int("stop", r.stop)
        .int("startExtra", r.pre_padding / 60)
        .int("stopExtra", r.post_padding / 60)
        .int("retention", 0)
        .int("priority", 2)
        .str("state", state)
        .str("title", &r.title)
        .str_opt("description", &r.description)
        .str("channelName", &r.channel_name)
        .int("enabled", 1)
        .str("owner", "simply-dvb")
        .str("creator", "simply-dvb");
    if let Some(c) = r.channel_id {
        m = m.int("channel", c);
    }
    if !r.error.is_empty() {
        m = m.str("error", &r.error);
    }
    if let Some(a) = r.autorec_id {
        m = m.str("autorecId", &a.to_string());
    }
    if !r.file.is_empty() {
        m = m.str("path", &r.file).int("dataSize", r.size).list(
            "files",
            vec![Val::Map(
                Msg::new()
                    .str("filename", &r.file)
                    .int("size", r.size)
                    .int("start", r.start - r.pre_padding)
                    .int("stop", r.stop + r.post_padding),
            )],
        );
    }
    m
}

/// Database view used to build channel and tag messages.
struct Snapshot {
    channels: Vec<Channel>,
    services: HashMap<i64, crate::db::Service>,
    now_next: HashMap<i64, (Option<i64>, Option<i64>)>,
    /// When the next programme starts or ends (a channel's current / next changes then).
    next_change: Option<i64>,
}

impl Snapshot {
    async fn load(st: &State) -> Result<Snapshot> {
        let channels: Vec<Channel> = st
            .db
            .channels()
            .await?
            .into_iter()
            .filter(|c| c.enabled)
            .collect();
        let services = st
            .db
            .services(None)
            .await?
            .into_iter()
            .map(|s| (s.id, s))
            .collect();
        let t = now();
        let mut now_next: HashMap<i64, (Option<i64>, Option<i64>)> = HashMap::new();
        let mut next_change: Option<i64> = None;
        for (id, channel_id, start, stop) in st.db.epg_slots(t, t + 12 * 3600).await? {
            let edge = if start > t { start } else { stop };
            next_change = Some(next_change.map_or(edge, |n| n.min(edge)));
            let entry = now_next.entry(channel_id).or_default();
            if start <= t && stop > t {
                entry.0 = Some(id);
            } else if start > t && entry.1.is_none() {
                entry.1 = Some(id);
            }
        }
        Ok(Snapshot {
            channels,
            services,
            now_next,
            next_change,
        })
    }

    fn channel_msg(&self, c: &Channel) -> Msg {
        let mut m = Msg::new()
            .int("channelId", c.id)
            .str("channelIdStr", &c.uuid())
            .int("channelNumber", c.number)
            .int("channelNumberMinor", 0)
            .str("channelName", &c.name);
        if !c.icon.is_empty() {
            m = m.str("channelIcon", &format!("imagecache/{}", c.id));
        }
        if let Some((now_ev, next_ev)) = self.now_next.get(&c.id) {
            if let Some(n) = now_ev {
                m = m.int("eventId", *n);
            }
            if let Some(n) = next_ev {
                m = m.int("nextEventId", *n);
            }
        }
        if !c.grp.is_empty() {
            m = m.list("tags", vec![Val::S64(tag_id(&c.grp))]);
        }
        if let Some(s) = c.service_id.and_then(|id| self.services.get(&id)) {
            let streams = s.streams();
            let kind = if s.kind == "radio" {
                "Radio"
            } else if streams.iter().any(|x| x.kind == EsKind::Mpeg2Video) {
                "SDTV"
            } else if streams.iter().any(|x| x.kind == EsKind::Hevc) && c.name.contains("UHD") {
                "UHDTV"
            } else {
                "HDTV"
            };
            let mut sm = Msg::new()
                .str("name", &s.name)
                .str("type", kind)
                .str_opt("providername", &s.provider);
            if s.scrambled {
                sm = sm.int("caid", 1).str("caname", "scrambled");
            }
            m = m.list("services", vec![Val::Map(sm)]);
        }
        m
    }

    fn tag_msgs(&self) -> Vec<(i64, Msg)> {
        let mut groups: Vec<(String, Vec<i64>)> = Vec::new();
        for c in &self.channels {
            if c.grp.is_empty() {
                continue;
            }
            match groups.iter_mut().find(|(g, _)| *g == c.grp) {
                Some((_, m)) => m.push(c.id),
                None => groups.push((c.grp.clone(), vec![c.id])),
            }
        }
        groups
            .into_iter()
            .enumerate()
            .map(|(i, (g, members))| {
                let id = tag_id(&g);
                (
                    id,
                    Msg::new()
                        .int("tagId", id)
                        .str("tagIdStr", &format!("{id:032x}"))
                        .str("tagName", &g)
                        .int("tagIndex", i as i64)
                        .list("members", members.into_iter().map(Val::S64).collect()),
                )
            })
            .collect()
    }
}

/// Sends the differences between two keyed message sets as add/update/delete messages.
async fn send_diff(
    tx: &mpsc::Sender<Vec<u8>>,
    prev: &mut HashMap<i64, Vec<u8>>,
    cur: Vec<(i64, Msg)>,
    kind: &str,
    key: &str,
) -> bool {
    let mut seen = HashMap::with_capacity(cur.len());
    for (id, m) in cur {
        let body = m.encode();
        let method = match prev.get(&id) {
            None => Some(format!("{kind}Add")),
            Some(old) if *old != body => Some(format!("{kind}Update")),
            _ => None,
        };
        if let Some(method) = method {
            let mut full = Msg::method(&method);
            full.0.extend(m.0);
            if tx.send(full.encode()).await.is_err() {
                return false;
            }
        }
        seen.insert(id, body);
    }
    for id in prev.keys() {
        if !seen.contains_key(id) {
            let msg = Msg::method(&format!("{kind}Delete")).int(key, *id);
            if tx.send(msg.encode()).await.is_err() {
                return false;
            }
        }
    }
    *prev = seen;
    true
}

/// Initial metadata sync followed by periodic updates (channels, tags, recordings, EPG).
async fn metadata_task(
    st: State,
    tx: mpsc::Sender<Vec<u8>>,
    epg: bool,
    max_time: Option<i64>,
    refresh: Arc<Notify>,
) {
    let mut tags = HashMap::new();
    let mut chans = HashMap::new();
    let mut dvr = HashMap::new();
    let mut events = HashMap::new();
    let mut first = true;
    let mut last_epg = Instant::now() - Duration::from_secs(3600);
    let mut epg_sent_ver = 0u64;
    let mut changes = st.db_changed.subscribe();
    loop {
        let t = now();
        let built = Instant::now();
        // Channels (with their current / next programme), tags and recordings are rebuilt
        // and compared when the database changed (at most every 30 s), when a programme
        // starts or ends, and at once after this client's own changes. That only needs the
        // next few hours of the guide. The whole guide is re-read only when it changed (at
        // most every 5 minutes) and hourly – with a client such as Kodi connected all the
        // time, reading 14 days of EPG every 15 s showed up as regular CPU spikes.
        let Ok(snap) = Snapshot::load(&st).await else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let ok = send_diff(&tx, &mut tags, snap.tag_msgs(), "tag", "tagId").await
            && send_diff(
                &tx,
                &mut chans,
                snap.channels
                    .iter()
                    .map(|c| (c.id, snap.channel_msg(c)))
                    .collect(),
                "channel",
                "channelId",
            )
            .await;
        if !ok {
            return;
        }
        let Ok(recs) = st.db.recordings().await else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        if !send_diff(
            &tx,
            &mut dvr,
            recs.iter().map(|r| (r.id, dvr_msg(r))).collect(),
            "dvrEntry",
            "id",
        )
        .await
        {
            return;
        }
        let ver = crate::db::epg_version();
        let since = last_epg.elapsed();
        if epg
            && (first
                || (ver != epg_sent_ver && since >= Duration::from_secs(300))
                || since >= Duration::from_secs(3600))
        {
            last_epg = Instant::now();
            epg_sent_ver = ver;
            let horizon = max_time.unwrap_or(t + 7 * 86400).min(t + 14 * 86400);
            // a failed read is not an empty guide: that would delete every programme on
            // the client until the next full refresh
            let evs = match st.db.epg_range(None, t - 3600, horizon).await {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("htsp: reading the guide: {e:#}, trying again");
                    epg_sent_ver = 0;
                    last_epg = Instant::now() - Duration::from_secs(3600);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            let enabled: std::collections::HashSet<i64> =
                snap.channels.iter().map(|c| c.id).collect();
            let by_event: HashMap<(i64, i64), i64> = recs
                .iter()
                .filter(|r| r.status == "scheduled" || r.status == "recording")
                .filter_map(|r| r.channel_id.map(|c| ((c, r.start), r.id)))
                .collect();
            let list: Vec<&EpgEvent> = evs
                .iter()
                .filter(|e| enabled.contains(&e.channel_id))
                .collect();
            let msgs: Vec<(i64, Msg)> = list
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let next = list
                        .get(i + 1)
                        .filter(|n| n.channel_id == e.channel_id)
                        .map(|n| n.id);
                    (e.id, event_msg(e, next, &by_event))
                })
                .collect();
            if !send_diff(&tx, &mut events, msgs, "event", "eventId").await {
                return;
            }
        }
        if first {
            first = false;
            if tx
                .send(Msg::method("initialSyncCompleted").encode())
                .await
                .is_err()
            {
                return;
            }
        }
        // Sleep until something can have changed. Changes made through this connection
        // (recordings…) wake the loop at once.
        const MIN_GAP: Duration = Duration::from_secs(30);
        let mut wait = Duration::from_secs(1800);
        if let Some(at) = snap.next_change {
            wait = wait.min(Duration::from_secs((at - now()).max(1) as u64));
        }
        if epg && crate::db::epg_version() != epg_sent_ver {
            // guide changed but was sent less than 5 minutes ago: send it when due
            wait = wait.min(
                Duration::from_secs(300)
                    .saturating_sub(last_epg.elapsed())
                    .max(Duration::from_secs(1)),
            );
        }
        if epg {
            // hourly full EPG refresh (programmes that ended drop out of the window)
            wait = wait.min(
                Duration::from_secs(3600)
                    .saturating_sub(last_epg.elapsed())
                    .max(Duration::from_secs(1)),
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = refresh.notified() => {}
            r = changes.changed() => {
                if r.is_err() {
                    // watcher gone: fall back to the plain timer
                    tokio::time::sleep(MIN_GAP).await;
                }
                // database writes come in bursts (EPG from the air while watching):
                // rebuild at most every 30 s, unless this client changed something
                let since = built.elapsed();
                if since < MIN_GAP {
                    tokio::select! {
                        _ = tokio::time::sleep(MIN_GAP - since) => {}
                        _ = refresh.notified() => {}
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- live streaming

fn stream_type(kind: EsKind) -> Option<&'static str> {
    Some(match kind {
        EsKind::Mpeg2Video => "MPEG2VIDEO",
        EsKind::H264 => "H264",
        EsKind::Hevc => "HEVC",
        EsKind::MpegAudio => "MPEG2AUDIO",
        EsKind::Aac => "AAC",
        EsKind::Ac3 => "AC3",
        EsKind::Eac3 => "EAC3",
        _ => return None,
    })
}

/// One elementary stream being reassembled from TS packets.
struct EsState {
    index: i64,
    kind: EsKind,
    buf: Vec<u8>,
    carry: Vec<u8>,
    last_dts: Option<i64>,
}

/// A frame ready to be sent as `muxpkt`.
struct Packet {
    index: i64,
    pts: i64,
    dts: i64,
    duration: i64,
    key: bool,
    video: bool,
    payload: Vec<u8>,
}

/// 33-bit 90 kHz timestamps -> monotonic microseconds.
#[derive(Default)]
struct Clock {
    last: Option<u64>,
    wraps: i64,
}

impl Clock {
    fn us(&mut self, ts: u64) -> i64 {
        const WRAP: i64 = 1 << 33;
        if let Some(last) = self.last {
            if (last as i64) - (ts as i64) > WRAP / 2 {
                self.wraps += 1;
            } else if (ts as i64) - (last as i64) > WRAP / 2 && self.wraps > 0 {
                // a late packet from before the wrap
                return ((ts as i64) + (self.wraps - 1) * WRAP) * 100 / 9;
            }
        }
        self.last = Some(ts);
        ((ts as i64) + self.wraps * WRAP) * 100 / 9
    }
}

struct Demux {
    streams: HashMap<u16, EsState>,
    clock: Clock,
}

impl Demux {
    fn push(&mut self, p: &[u8], out: &mut Vec<Packet>) {
        let pid = packet::pid(p);
        let Some(payload) = packet::payload(p) else {
            return;
        };
        if !self.streams.contains_key(&pid) {
            return;
        }
        if packet::pusi(p) {
            self.flush(pid, out);
            if let Some(s) = self.streams.get_mut(&pid) {
                s.buf.extend_from_slice(payload);
            }
        } else if let Some(s) = self.streams.get_mut(&pid) {
            if !s.buf.is_empty() {
                s.buf.extend_from_slice(payload);
            }
        }
        // a PES with a known length can be delivered without waiting for the next one
        let complete = self.streams.get(&pid).is_some_and(|s| {
            s.buf.len() >= 6 && {
                let l = u16::from_be_bytes([s.buf[4], s.buf[5]]) as usize;
                l > 0 && s.buf.len() >= 6 + l
            }
        });
        if complete {
            self.flush(pid, out);
        }
    }

    fn flush(&mut self, pid: u16, out: &mut Vec<Packet>) {
        let Some(s) = self.streams.get_mut(&pid) else {
            return;
        };
        if s.buf.is_empty() {
            return;
        }
        let pesb = std::mem::take(&mut s.buf);
        let Some(h) = pes::header_len(&pesb) else {
            return;
        };
        if h >= pesb.len() {
            return;
        }
        let mut end = pesb.len();
        let declared = u16::from_be_bytes([pesb[4], pesb[5]]) as usize;
        if declared > 0 && 6 + declared < end {
            end = 6 + declared;
        }
        let es = &pesb[h..end];
        let pts90 = pes::pts(&pesb);
        let dts90 = pes::dts(&pesb).or(pts90);
        if s.kind.is_video() {
            let (Some(p), Some(d)) = (pts90, dts90) else {
                return;
            };
            let pts = self.clock.us(p);
            let dts = self.clock.us(d);
            let duration = s
                .last_dts
                .map(|l| dts - l)
                .filter(|x| *x > 0 && *x < 200_000)
                .unwrap_or(40_000);
            s.last_dts = Some(dts);
            out.push(Packet {
                index: s.index,
                pts,
                dts,
                duration,
                key: pes::is_keyframe(s.kind, &pesb),
                video: true,
                payload: es.to_vec(),
            });
            return;
        }
        // audio: one packet per frame
        let mut data = std::mem::take(&mut s.carry);
        let carried = data.len();
        data.extend_from_slice(es);
        let (frames, used) = frames::split(s.kind, &data);
        if used < data.len() && data.len() - used < 65_536 {
            s.carry = data[used..].to_vec();
        }
        let Some(p) = pts90 else {
            return;
        };
        let base = self.clock.us(p);
        // frames carried over from the previous PES started before this PES's timestamp
        let mut t = base
            - frames
                .iter()
                .filter(|f| f.start < carried)
                .map(|f| f.duration as i64 * 100 / 9)
                .sum::<i64>();
        for f in frames {
            let d = f.duration as i64 * 100 / 9;
            out.push(Packet {
                index: s.index,
                pts: t,
                dts: t,
                duration: d,
                key: true,
                video: false,
                payload: data[f.start..f.start + f.len].to_vec(),
            });
            t += d;
        }
    }
}

/// Live subscription: tunes the channel and streams elementary-stream frames as `muxpkt`.
async fn subscription(
    st: State,
    tx: mpsc::Sender<Vec<u8>>,
    sub: i64,
    channel_id: i64,
    ip: IpAddr,
    client: String,
) {
    let stop = |status: &str, err: &str| {
        Msg::method("subscriptionStop")
            .int("subscriptionId", sub)
            .str("status", status)
            .str_opt("subscriptionError", err)
            .encode()
    };
    let mut svc = match open_service(&st, channel_id, "pass", Priority::Normal).await {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("{e:#}");
            let code = if msg.contains("no free tuner") {
                "noFreeAdapter"
            } else if msg.contains("no lock") || msg.contains("tuning") {
                "tuningFailed"
            } else {
                "invalidTarget"
            };
            tracing::warn!("htsp: subscription to channel {channel_id} failed: {msg}");
            let _ = tx
                .send(
                    Msg::method("subscriptionStatus")
                        .int("subscriptionId", sub)
                        .str("status", &msg)
                        .str("subscriptionError", code)
                        .encode(),
                )
                .await;
            let _ = tx.send(stop(&msg, code)).await;
            return;
        }
    };
    let guard = st.clients.register(NewClient {
        kind: "htsp",
        channel_id,
        channel_name: &svc.source.channel.name,
        ip: &ip.to_string(),
        user_agent: client.trim(),
        who: "HTSP",
        profile: "pass",
    });
    let mut streams_msg = Vec::new();
    let mut demux = Demux {
        streams: HashMap::new(),
        clock: Clock::default(),
    };
    let mut has_video = false;
    let mut index = 0;
    for s in svc.source.service.streams() {
        let Some(t) = stream_type(s.kind) else {
            continue;
        };
        if demux.streams.contains_key(&s.pid) {
            continue;
        }
        index += 1;
        has_video |= s.kind.is_video();
        let mut m = Msg::new().int("index", index).str("type", t);
        m = m.str("language", s.lang.as_deref().unwrap_or(""));
        if s.kind.is_audio() {
            m = m.int("audio_type", 0);
        }
        streams_msg.push(Val::Map(m));
        demux.streams.insert(
            s.pid,
            EsState {
                index,
                kind: s.kind,
                buf: Vec::new(),
                carry: Vec::new(),
                last_dts: None,
            },
        );
    }
    let src = &svc.source;
    let start = Msg::method("subscriptionStart")
        .int("subscriptionId", sub)
        .list("streams", streams_msg)
        .map(
            "sourceinfo",
            Msg::new()
                .str("adapter", &svc.adapter)
                .str("mux", &src.mux.params().describe())
                .str("network", &src.mux.network_name)
                .str("provider", &src.service.provider)
                .str("service", &src.service.name),
        );
    if tx.send(start.encode()).await.is_err() {
        return;
    }
    tracing::info!(
        "htsp: {} watches {} ({})",
        ip,
        src.channel.name,
        client.trim()
    );
    let adapter = svc.adapter.clone();
    let mut aligner = Aligner::new();
    let mut packets = Vec::new();
    let mut started = !has_video;
    let mut need_key = false;
    let mut drops = 0u32;
    let mut last_status = Instant::now();
    loop {
        let chunk = match tokio::time::timeout(Duration::from_secs(1), svc.rx.recv()).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                let err = svc.error.lock().unwrap().clone();
                let _ = tx
                    .send(stop(if err.is_empty() { "Stream ended" } else { &err }, ""))
                    .await;
                return;
            }
            Err(_) => Default::default(),
        };
        aligner.push(&chunk, |p| demux.push(p, &mut packets));
        for p in packets.drain(..) {
            if !started {
                if !(p.video && p.key) {
                    continue;
                }
                started = true;
            }
            if need_key {
                if !(p.video && p.key) {
                    continue;
                }
                need_key = false;
            }
            let len = p.payload.len() as u64;
            let m = Msg::method("muxpkt")
                .int("subscriptionId", sub)
                .int("frametype", if p.key { 'I' as i64 } else { 'P' as i64 })
                .int("stream", p.index)
                .int("dts", p.dts)
                .int("pts", p.pts)
                .int("duration", p.duration)
                .bin("payload", p.payload);
            match tx.try_send(m.encode()) {
                Ok(()) => guard.add_bytes(len),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // the client cannot keep up: skip to the next keyframe
                    drops += 1;
                    need_key = has_video;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
            }
        }
        if last_status.elapsed() >= Duration::from_secs(1) {
            last_status = Instant::now();
            let sig = st
                .tuners
                .status()
                .into_iter()
                .find(|t| t.id == adapter)
                .and_then(|t| t.active)
                .map(|a| a.signal);
            if let Some(sig) = sig {
                let mut m = Msg::method("signalStatus")
                    .int("subscriptionId", sub)
                    .str("feStatus", if sig.locked { "GOOD" } else { "NONE" });
                if let Some(p) = sig.strength_pct {
                    m = m.int("feSignal", (p * 655.35) as i64);
                }
                if let Some(p) = sig
                    .snr_pct
                    .or(sig.snr_db.map(|d| (d * 100.0 / 30.0).min(100.0)))
                {
                    m = m.int("feSNR", (p * 655.35) as i64);
                }
                if let Some(u) = sig.uncorrected {
                    m = m.int("feUNC", u as i64);
                }
                let _ = tx.try_send(m.encode());
            }
            let _ = tx.try_send(
                Msg::method("queueStatus")
                    .int("subscriptionId", sub)
                    .int("packets", (QUEUE - tx.capacity()) as i64)
                    .int("bytes", 0)
                    .int("Bdrops", 0)
                    .int("Pdrops", drops as i64)
                    .int("Idrops", 0)
                    .encode(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_unwraps_33_bit() {
        let mut c = Clock::default();
        let a = c.us((1u64 << 33) - 90_000); // 1 s before the wrap
        let b = c.us(90_000); // 1 s after
        assert_eq!(b - a, 2_000_000);
        assert_eq!(c.us(0), b - 1_000_000);
    }

    #[test]
    fn tag_ids_are_stable_and_positive() {
        assert_eq!(tag_id("TV"), tag_id("TV"));
        assert_ne!(tag_id("TV"), tag_id("Radio"));
        assert!(tag_id("TV") > 0);
    }

    #[test]
    fn genre_to_content_type() {
        let news = crate::ts::tables::genre_name(0x20).unwrap();
        assert_eq!(content_type(news), Some(0x20));
        assert_eq!(content_type("unknown"), None);
    }
}
