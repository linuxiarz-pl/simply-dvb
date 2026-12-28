//! EPG: storing EIT from the broadcast, periodically walking the muxes (grabber),
//! importing external XMLTV sources and exporting XMLTV.

use crate::app::State;
use crate::db::{eit_rank, now, Channel, EpgSource, NewEpg};
use crate::ts::si::EpgItem;
use crate::ts::tables::genre_name;
use crate::tuner::Priority;
use anyhow::{bail, Context, Result};
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Per-tune bookkeeping, shared by batches from the same reader. A different
/// tuning session must never inherit a previous session's successful EIT data.
#[derive(Default)]
pub struct EpgSession {
    schedule_saved: AtomicBool,
    last_marked: AtomicI64,
    /// Some EIT data of this session could not be stored. The reader skips sections it
    /// has already seen (same CRC), so they will not come again in this session: the
    /// mux must not count as refreshed, a later grab (fresh session) fills the hole.
    store_failed: AtomicBool,
}

pub struct EpgBatch {
    pub mux_id: i64,
    pub items: Vec<EpgItem>,
    pub session: Arc<EpgSession>,
    /// The reader has stayed tuned for at least the configured collection time.
    pub mature: bool,
}

impl EpgSession {
    fn should_mark(&self, mature: bool, new_schedule: bool, at: i64) -> bool {
        let last = self.last_marked.load(Ordering::Relaxed);
        mature
            && self.schedule_saved.load(Ordering::Relaxed)
            && !self.store_failed.load(Ordering::Relaxed)
            && (last == 0 || (new_schedule && at - last >= 60))
    }
}

/// Stores EIT events in the database (service -> channel mapping).
/// Only successful writes of actual-mux schedule data can mark EPG refreshed.
pub async fn writer_task(state: State, mut rx: mpsc::UnboundedReceiver<EpgBatch>) {
    let mut map: HashMap<(i64, i64, i64), Vec<(i64, i64)>> = HashMap::new();
    let mut loaded = Instant::now() - Duration::from_secs(3600);
    while let Some(batch) = rx.recv().await {
        if !batch.items.is_empty() && loaded.elapsed() > Duration::from_secs(30) {
            if let Ok(rows) = state.db.service_channel_map().await {
                map.clear();
                for (onid, tsid, sid, ch, mux) in rows {
                    map.entry((onid, tsid, sid)).or_default().push((ch, mux));
                }
                loaded = Instant::now();
            }
        }
        let mut out = Vec::new();
        let mut schedule = false;
        let at = now();
        for it in batch.items {
            let key = (it.onid as i64, it.ts_id as i64, it.service_id as i64);
            let Some(chs) = map.get(&key).or_else(|| {
                // Some broadcasters send a different ONID in the EIT.
                map.iter()
                    .find(|((_, t, s), _)| *t == key.1 && *s == key.2)
                    .map(|(_, v)| v)
            }) else {
                continue;
            };
            let e = &it.event;
            if e.duration <= 0 || e.start + e.duration < at - 3600 {
                continue;
            }
            for &(ch, mux) in chs {
                // EIT p/f and EIT-other remain useful, but do not prove that the
                // tuned multiplex's own schedule has been collected.
                schedule |= mux == batch.mux_id
                    && (0x50..=0x5F).contains(&it.table_id)
                    && e.start + e.duration > at;
                out.push(NewEpg {
                    channel_id: ch,
                    start: e.start,
                    stop: e.start + e.duration,
                    title: e.title.clone(),
                    summary: e.summary.clone(),
                    description: e.description.clone(),
                    genre: e.genre.and_then(genre_name).unwrap_or("").to_string(),
                    rating: e.rating.map(|r| r as i64),
                    rank: eit_rank(it.table_id),
                });
            }
        }
        if !out.is_empty() {
            let began = Instant::now();
            // The batch cannot be fetched again from the reader, so a transient
            // "database is locked" (scan, XMLTV import, cleanup) must not lose it.
            let ota_first = state.settings.read().unwrap().xmltv_fill_only;
            let mut res = state.db.upsert_epg(&out, EpgSource::Ota, ota_first).await;
            for delay in [1u64, 2, 4, 8] {
                let Err(e) = &res else { break };
                tracing::debug!("storing EPG failed, retrying in {delay} s: {e:#}");
                tokio::time::sleep(Duration::from_secs(delay)).await;
                res = state.db.upsert_epg(&out, EpgSource::Ota, ota_first).await;
            }
            let ms = began.elapsed().as_millis();
            if ms > 300 {
                tracing::warn!("storing {} EPG events took {ms} ms", out.len());
            } else {
                tracing::debug!("stored {} EPG events ({ms} ms)", out.len());
            }
            match res {
                Ok(n) => {
                    state.epg_status.lock().unwrap().ota_events_written += n as u64;
                    // XMLTV priority can legitimately make n == 0.
                    if schedule {
                        batch.session.schedule_saved.store(true, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "storing EPG ({} events, mux #{}): {e:#}; the mux will be grabbed again",
                        out.len(),
                        batch.mux_id
                    );
                    batch.session.store_failed.store(true, Ordering::Relaxed);
                    if let Err(e) = state.db.clear_mux_epg_time(batch.mux_id).await {
                        tracing::warn!("marking EPG due again: {e:#}");
                    }
                    continue;
                }
            }
        }
        if batch.session.should_mark(batch.mature, schedule, now()) {
            match state.db.set_mux_epg_time(batch.mux_id).await {
                Ok(()) => {
                    let at = now();
                    batch.session.last_marked.store(at, Ordering::Relaxed);
                    state.epg_status.lock().unwrap().last_grab = Some(at);
                    tracing::debug!("EPG: schedule refreshed for mux #{}", batch.mux_id);
                }
                Err(e) => tracing::warn!("marking EPG refreshed: {e:#}"),
            }
        }
    }
}

const EPG_POLL: Duration = Duration::from_secs(60);
const EPG_RETRY: Duration = Duration::from_secs(15 * 60);

/// Walk the due muxes in one pass, oldest first. The allocator already knows how
/// to reuse a lingering idle tuner and how to yield to viewing/recording.
/// Failed or empty grabs get a per-mux retry delay, not a new full EPG interval.
pub async fn grabber_task(state: State) {
    let mut last_cleanup = Instant::now();
    let mut retry_after: HashMap<i64, Instant> = HashMap::new();
    // Immediately check for stale/missing EPG at server startup.
    let mut wait = Duration::ZERO;
    loop {
        let manual = tokio::select! {
            _ = tokio::time::sleep(wait) => false,
            _ = state.epg_wakeup.notified() => true,
        };
        wait = EPG_POLL;
        if state.shutting_down.load(Ordering::Relaxed) {
            return;
        }
        if manual {
            retry_after.clear();
        }
        retry_after.retain(|_, until| *until > Instant::now());
        let s = state.settings();
        if last_cleanup.elapsed() > Duration::from_secs(3600) {
            let _ = state
                .db
                .epg_cleanup(s.epg_keep_past_hours as i64 * 3600)
                .await;
            last_cleanup = Instant::now();
        }
        if !s.epg_ota_enabled || s.epg_grab_interval_hours == 0 {
            continue;
        }
        let Ok(muxes) = state.db.epg_muxes().await else {
            continue;
        };
        for mux in muxes {
            if state.shutting_down.load(Ordering::Relaxed) {
                return;
            }
            let s = state.settings();
            if !s.epg_ota_enabled
                || s.epg_grab_interval_hours == 0
                || state.scan.progress.lock().unwrap().running
            {
                break;
            }
            let interval = s.epg_grab_interval_hours as i64 * 3600;
            // Re-read freshness: a mux may have been refreshed by a viewer while
            // earlier muxes were being collected in this pass.
            let Ok(Some(current)) = state.db.mux(mux.id).await else {
                continue;
            };
            if !current.enabled
                || current.last_epg.is_some_and(|t| now() - t < interval)
                || retry_after
                    .get(&mux.id)
                    .is_some_and(|t| *t > Instant::now())
                || state.tuners.is_tuned(mux.id)
            {
                // A tuned mux is handled by the passive EIT reader, not by a false
                // timestamp update or another tuner reservation.
                continue;
            }
            state.epg_status.lock().unwrap().grabbing_mux = Some(mux.id);
            match state
                .tuners
                .subscribe_pids(&current, Priority::Background, Some(vec![]))
                .await
            {
                Ok(mut sub) => {
                    tracing::info!("EPG: grabbing from {}", current.params().describe());
                    let dwell = Duration::from_secs(s.epg_grab_seconds as u64);
                    let deadline = tokio::time::Instant::now() + dwell;
                    let mut check = tokio::time::interval(Duration::from_secs(1));
                    let completed = loop {
                        tokio::select! {
                            biased;
                            _ = tokio::time::sleep_until(deadline) => {
                                break !sub.active.is_stopped();
                            }
                            _ = check.tick() => {
                                let settings = state.settings();
                                if sub.active.is_stopped()
                                    || state.shutting_down.load(Ordering::Relaxed)
                                    || !settings.epg_ota_enabled
                                    || settings.epg_grab_interval_hours == 0
                                {
                                    break false;
                                }
                            }
                            chunk = sub.recv() => {
                                // Drain TS so the broadcast ring does not retain it.
                                // The independent reader thread parses and saves EIT.
                                if chunk.is_none() {
                                    break false;
                                }
                            }
                        }
                    };
                    let active = sub.active.clone();
                    drop(sub);
                    state.tuners.release_if_unused(&active);
                    // The writer records actual EPG success after the reader flushes
                    // its final batch. An interrupted/empty grab remains due.
                    let delay = if completed { EPG_RETRY } else { EPG_POLL };
                    retry_after.insert(mux.id, Instant::now() + delay);
                    tracing::debug!(
                        "EPG: finished mux #{} (window completed: {})",
                        mux.id,
                        completed
                    );
                }
                Err(e) => {
                    let unavailable = e.to_string().starts_with("no free tuner")
                        || e.to_string().starts_with("no DVB adapters");
                    let delay = if unavailable { EPG_POLL } else { EPG_RETRY };
                    retry_after.insert(mux.id, Instant::now() + delay);
                    if unavailable {
                        tracing::debug!("EPG: deferred {}: {e:#}", current.params().describe());
                    } else {
                        tracing::info!("EPG: skipped {}: {e:#}", current.params().describe());
                    }
                    // A different delivery system may still have a free adapter.
                }
            }
            state.epg_status.lock().unwrap().grabbing_mux = None;
        }
    }
}

/// Periodic XMLTV import.
pub async fn xmltv_task(state: State) {
    let mut last: Option<Instant> = None;
    loop {
        let s = state.settings();
        let due = s.xmltv_interval_hours > 0
            && !s.xmltv_sources.iter().all(|x| !x.enabled)
            && last.is_none_or(|t| {
                t.elapsed() > Duration::from_secs(s.xmltv_interval_hours as u64 * 3600)
            });
        if due {
            last = Some(Instant::now());
            import_all(&state).await;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(300)) => {}
            _ = state.xmltv_wakeup.notified() => { last = None; }
        }
    }
}

pub async fn import_all(state: &State) {
    let sources = state.settings().xmltv_sources;
    let mut results = Vec::new();
    for src in sources.iter().filter(|s| s.enabled) {
        match import_url(state, &src.url).await {
            Ok((ch, ev)) => results.push(format!("{}: {ch} channels, {ev} programmes", src.url)),
            Err(e) => results.push(format!("{}: error {e:#}", src.url)),
        }
    }
    let mut st = state.epg_status.lock().unwrap();
    st.last_xmltv = Some(now());
    st.xmltv_result = results.join("\n");
}

/// Response body up to `max` bytes; `None` when it is longer.
pub async fn read_limited(resp: &mut reqwest::Response, max: usize) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > max {
            return Ok(None);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Some(out))
}

pub async fn import_url(state: &State, url: &str) -> Result<(usize, usize)> {
    let mut resp = state
        .http
        .get(url)
        .send()
        .await
        .context("downloading XMLTV")?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    // the limit applies while downloading and unpacking, not after the memory is gone
    const MAX: usize = 200 * 1024 * 1024;
    let Some(body) = read_limited(&mut resp, MAX).await? else {
        bail!("XMLTV file too large");
    };
    let xml = if body.starts_with(&[0x1F, 0x8B]) {
        let mut s = String::new();
        flate2::read::MultiGzDecoder::new(&body[..])
            .take(MAX as u64 + 1)
            .read_to_string(&mut s)
            .context("decompressing gzip")?;
        if s.len() > MAX {
            bail!("XMLTV file too large");
        }
        s
    } else {
        String::from_utf8(body)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    };
    import_xml(state, xml).await
}

#[derive(Debug, Default)]
pub struct XmltvData {
    pub channels: Vec<(String, Vec<String>)>,
    pub programmes: Vec<XmltvProgramme>,
}

#[derive(Debug, Default, Clone)]
pub struct XmltvProgramme {
    pub channel: String,
    pub start: i64,
    pub stop: i64,
    pub title: String,
    pub desc: String,
    pub sub_title: String,
    pub category: String,
}

/// XMLTV time format: "YYYYMMDDHHMMSS +HHMM".
pub fn parse_xmltv_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (dt, off) = match s.split_once(' ') {
        Some((a, b)) => (a, Some(b.trim())),
        None => (s, None),
    };
    let dt = if dt.len() >= 14 {
        &dt[..14]
    } else if dt.len() == 12 {
        dt
    } else {
        return None;
    };
    let fmt = if dt.len() == 14 {
        "%Y%m%d%H%M%S"
    } else {
        "%Y%m%d%H%M"
    };
    let mut t = crate::clock::parse_utc(dt, fmt)?;
    if let Some(o) = off {
        let (sign, digits) = match o.as_bytes().first() {
            Some(b'+') => (1, &o[1..]),
            Some(b'-') => (-1, &o[1..]),
            _ => (1, o),
        };
        if digits.len() == 4 {
            let h: i64 = digits[..2].parse().ok()?;
            let m: i64 = digits[2..].parse().ok()?;
            t -= sign * (h * 3600 + m * 60);
        }
    }
    Some(t)
}

pub fn parse_xmltv(xml: &str) -> Result<XmltvData> {
    parse_xmltv_part(xml, true, |_, _| true)
}

/// Reads the channels (when wanted) and the programmes `keep(channel, stop)` asks for.
/// Public guides hold hundreds of channels; only the few used here should cost memory.
fn parse_xmltv_part(
    xml: &str,
    with_channels: bool,
    keep: impl Fn(&str, i64) -> bool,
) -> Result<XmltvData> {
    let mut r = Reader::from_str(xml);
    let mut data = XmltvData::default();
    let mut cur_chan: Option<(String, Vec<String>)> = None;
    let mut cur_prog: Option<XmltvProgramme> = None;
    let mut field: Option<String> = None;
    let mut text = String::new();
    loop {
        match r.read_event()? {
            Event::Start(e) if e.name().as_ref() == b"channel" => {
                if !with_channels {
                    r.read_to_end(e.name())?;
                    continue;
                }
                cur_chan = Some((attr(&e, b"id").unwrap_or_default(), vec![]));
            }
            Event::Start(e) if e.name().as_ref() == b"programme" => {
                let mut p = XmltvProgramme {
                    channel: attr(&e, b"channel").unwrap_or_default(),
                    ..Default::default()
                };
                p.start = attr(&e, b"start")
                    .and_then(|s| parse_xmltv_time(&s))
                    .unwrap_or(0);
                p.stop = attr(&e, b"stop")
                    .and_then(|s| parse_xmltv_time(&s))
                    .unwrap_or(0);
                if !keep(&p.channel, p.stop) {
                    r.read_to_end(e.name())?;
                    continue;
                }
                cur_prog = Some(p);
            }
            Event::Start(e) => {
                field = Some(String::from_utf8_lossy(e.name().as_ref()).into_owned());
                text.clear();
            }
            Event::Text(t) => {
                if field.is_some() {
                    text.push_str(&t.decode().unwrap_or_default());
                }
            }
            Event::CData(t) => {
                if field.is_some() {
                    text.push_str(&String::from_utf8_lossy(&t));
                }
            }
            Event::GeneralRef(g) => {
                if field.is_some() {
                    if let Ok(Some(c)) = g.resolve_char_ref() {
                        text.push(c);
                    } else if let Some(v) = g
                        .decode()
                        .ok()
                        .and_then(|n| quick_xml::escape::resolve_predefined_entity(&n))
                    {
                        text.push_str(v);
                    }
                }
            }
            Event::End(e) => match e.name().as_ref() {
                b"channel" => {
                    if let Some(c) = cur_chan.take() {
                        data.channels.push(c);
                    }
                }
                b"programme" => {
                    if let Some(p) = cur_prog.take() {
                        if p.start > 0 && p.stop > p.start && !p.title.is_empty() {
                            data.programmes.push(p);
                        }
                    }
                }
                _ => {
                    let txt = text.trim().to_string();
                    match (field.as_deref(), &mut cur_chan, &mut cur_prog) {
                        (Some("display-name"), Some(c), _) => c.1.push(txt),
                        (Some("title"), _, Some(p)) if p.title.is_empty() => p.title = txt,
                        (Some("sub-title"), _, Some(p)) if p.sub_title.is_empty() => {
                            p.sub_title = txt
                        }
                        (Some("desc"), _, Some(p)) if p.desc.is_empty() => p.desc = txt,
                        (Some("category"), _, Some(p)) if p.category.is_empty() => p.category = txt,
                        _ => {}
                    }
                    field = None;
                    text.clear();
                }
            },
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(data)
}

fn attr(e: &quick_xml::events::BytesStart, name: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .and_then(|a| {
            a.normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })
}

/// Channel name normalization for comparisons ("TVP 1 HD" == "tvp1").
pub fn norm_name(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut t: String = lower
        .chars()
        .map(|c| match c {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            c => c,
        })
        .filter(|c| c.is_alphanumeric())
        .collect();
    for suf in ["uhd", "fhd", "hd", "sd", "pl"] {
        if t.len() > suf.len() + 1 && t.ends_with(suf) {
            t.truncate(t.len() - suf.len());
            break;
        }
    }
    t
}

pub fn map_xmltv_channels(
    channels: &[Channel],
    xml_channels: &[(String, Vec<String>)],
) -> HashMap<String, Vec<i64>> {
    let mut map: HashMap<String, Vec<i64>> = HashMap::new();
    for c in channels {
        if !c.epg_id.is_empty() {
            map.entry(c.epg_id.clone()).or_default().push(c.id);
            continue;
        }
        let n = norm_name(&c.name);
        if let Some((id, _)) = xml_channels
            .iter()
            .find(|(id, names)| names.iter().any(|x| norm_name(x) == n) || norm_name(id) == n)
        {
            map.entry(id.clone()).or_default().push(c.id);
        }
    }
    map
}

/// Remembers the channel list from XMLTV imports (suggestions for "EPG ID" in the panel).
async fn remember_channels(state: &State, chans: &[(String, Vec<String>)]) {
    let mut all: Vec<(String, Vec<String>)> = state
        .db
        .get_setting("xmltv_channels")
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for (id, names) in chans {
        match all.iter_mut().find(|(i, _)| i == id) {
            Some(e) => e.1 = names.clone(),
            None => all.push((id.clone(), names.clone())),
        }
    }
    all.sort_by_key(|a| a.0.to_lowercase());
    all.truncate(20_000);
    if let Ok(j) = serde_json::to_string(&all) {
        let _ = state.db.set_setting("xmltv_channels", &j).await;
    }
}

pub async fn xmltv_channels(state: &State) -> Vec<(String, Vec<String>)> {
    state
        .db
        .get_setting("xmltv_channels")
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Imports an XMLTV document. Returns (channels matched, programmes stored).
pub async fn import_xml(state: &State, xml: String) -> Result<(usize, usize)> {
    let channels = state.db.channels().await?;
    // tens of megabytes of XML: not on the threads that serve the streams
    let (chans, map, programmes) = tokio::task::spawn_blocking(move || -> Result<_> {
        let chans = parse_xmltv_part(&xml, true, |_, _| false)?.channels;
        let map = map_xmltv_channels(&channels, &chans);
        let horizon = now() - 6 * 3600;
        let programmes = parse_xmltv_part(&xml, false, |ch, stop| {
            stop >= horizon && map.contains_key(ch)
        })?
        .programmes;
        Ok((chans, map, programmes))
    })
    .await??;
    remember_channels(state, &chans).await;
    let ota_first = state.settings().xmltv_fill_only;
    let matched: usize = map.values().map(|v| v.len()).sum();
    let mut stored = 0;
    for part in programmes.chunks(1000) {
        let mut events = Vec::with_capacity(part.len());
        for p in part {
            for &ch in map.get(&p.channel).into_iter().flatten() {
                events.push(NewEpg {
                    channel_id: ch,
                    start: p.start,
                    stop: p.stop,
                    title: p.title.clone(),
                    summary: p.sub_title.clone(),
                    description: p.desc.clone(),
                    genre: p.category.clone(),
                    rating: None,
                    rank: 3,
                });
            }
        }
        stored += state
            .db
            .upsert_epg(&events, EpgSource::Xmltv, ota_first)
            .await?;
    }
    Ok((matched, stored))
}

fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => {}
            c => o.push(c),
        }
    }
    o
}

fn xmltv_time(t: i64) -> String {
    crate::clock::utc(t, "%Y%m%d%H%M%S +0000")
}

/// Generates XMLTV for enabled channels.
pub async fn export_xmltv(state: &State, base: &str, query: &str) -> Result<String> {
    let channels: Vec<Channel> = state
        .db
        .channels()
        .await?
        .into_iter()
        .filter(|c| c.enabled)
        .collect();
    let events = state
        .db
        .epg_range(None, now() - 3 * 3600, now() + 14 * 86400)
        .await?;
    let mut out = String::with_capacity(64 * 1024 + events.len() * 300);
    out.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE tv SYSTEM \"xmltv.dtd\">\n",
    );
    out.push_str("<tv generator-info-name=\"simply-dvb\">\n");
    for c in &channels {
        out.push_str(&format!(
            "  <channel id=\"{}\">\n    <display-name>{}</display-name>\n",
            xml_escape(&c.xmltv_id()),
            xml_escape(&c.name)
        ));
        out.push_str(&format!("    <display-name>{}</display-name>\n", c.number));
        if !c.icon.is_empty() {
            out.push_str(&format!(
                "    <icon src=\"{}\"/>\n",
                xml_escape(&format!("{base}/icons/{}.png{query}", c.id))
            ));
        }
        out.push_str("  </channel>\n");
    }
    let by_id: HashMap<i64, &Channel> = channels.iter().map(|c| (c.id, c)).collect();
    for e in &events {
        let Some(c) = by_id.get(&e.channel_id) else {
            continue;
        };
        out.push_str(&format!(
            "  <programme start=\"{}\" stop=\"{}\" channel=\"{}\">\n    <title lang=\"pl\">{}</title>\n",
            xmltv_time(e.start),
            xmltv_time(e.stop),
            xml_escape(&c.xmltv_id()),
            xml_escape(&e.title)
        ));
        if !e.summary.is_empty() && e.summary != e.title {
            if e.description.is_empty() {
                out.push_str(&format!(
                    "    <desc lang=\"pl\">{}</desc>\n",
                    xml_escape(&e.summary)
                ));
            } else {
                out.push_str(&format!(
                    "    <sub-title lang=\"pl\">{}</sub-title>\n",
                    xml_escape(&e.summary)
                ));
            }
        }
        if !e.description.is_empty() {
            out.push_str(&format!(
                "    <desc lang=\"pl\">{}</desc>\n",
                xml_escape(&e.description)
            ));
        }
        if !e.genre.is_empty() {
            out.push_str(&format!(
                "    <category lang=\"pl\">{}</category>\n",
                xml_escape(&e.genre)
            ));
        }
        if let Some(r) = e.rating {
            out.push_str(&format!(
                "    <rating system=\"DVB\"><value>{r}</value></rating>\n"
            ));
        }
        out.push_str("  </programme>\n");
    }
    out.push_str("</tv>\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmltv_time_parsing() {
        assert_eq!(
            parse_xmltv_time("20240101120000 +0100"),
            Some(1_704_106_800)
        );
        assert_eq!(
            parse_xmltv_time("20240101110000 +0000"),
            Some(1_704_106_800)
        );
        assert_eq!(parse_xmltv_time("202401011100"), Some(1_704_106_800));
        assert_eq!(parse_xmltv_time("bad"), None);
    }

    #[test]
    fn xmltv_parse_and_names() {
        let xml = r#"<?xml version="1.0"?><tv>
          <channel id="TVP1.pl"><display-name>TVP 1 HD</display-name></channel>
          <programme start="20300101060000 +0100" stop="20300101070000 +0100" channel="TVP1.pl">
            <title lang="pl">Kawa &amp; herbata</title><desc>Opis</desc><category>Magazyn</category></programme>
        </tv>"#;
        let d = parse_xmltv(xml).unwrap();
        assert_eq!(
            d.channels,
            vec![("TVP1.pl".to_string(), vec!["TVP 1 HD".to_string()])]
        );
        assert_eq!(d.programmes.len(), 1);
        assert_eq!(d.programmes[0].title, "Kawa & herbata");
        assert_eq!(d.programmes[0].stop - d.programmes[0].start, 3600);
        // only what is asked for
        let d = parse_xmltv_part(xml, false, |ch, _| ch != "TVP1.pl").unwrap();
        assert!(d.channels.is_empty() && d.programmes.is_empty());
        let d = parse_xmltv_part(xml, false, |ch, _| ch == "TVP1.pl").unwrap();
        assert_eq!(d.programmes.len(), 1);
        assert_eq!(norm_name("TVP 1 HD"), norm_name("tvp1"));
        assert_eq!(norm_name("Polsat Śląsk"), "polsatslask");
        assert_eq!(xml_escape("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&apos;");
    }
}

#[cfg(test)]
mod grabber_tests {
    use super::*;

    #[test]
    fn freshness_requires_schedule_and_full_listening_window() {
        let session = EpgSession::default();
        assert!(!session.should_mark(true, false, 1000));
        session.schedule_saved.store(true, Ordering::Relaxed);
        assert!(!session.should_mark(false, true, 1000));
        assert!(session.should_mark(true, false, 1000));
        session.last_marked.store(1000, Ordering::Relaxed);
        assert!(!session.should_mark(true, true, 1010));
        assert!(!session.should_mark(true, false, 1060));
        assert!(session.should_mark(true, true, 1060));
        assert!(!EpgSession::default().should_mark(true, false, 1060));
    }
}
