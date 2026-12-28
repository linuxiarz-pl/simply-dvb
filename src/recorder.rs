//! Recording: scheduling, writing segments to a single .ts file with an index
//! (played back in the browser as HLS VOD with EXT-X-BYTERANGE).

use crate::app::State;
use crate::clients::NewClient;
use crate::db::{now, Recording};
use crate::pipeline::open_service;
use crate::stream::filter::ServiceFilter;
use crate::stream::segmenter::Segmenter;
use crate::ts::packet::Aligner;
use crate::tuner::Priority;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecIndex {
    /// (offset, length, duration)
    pub segments: Vec<(u64, u64, f64)>,
    pub complete: bool,
}

/// Longest recording (seconds, without padding).
pub const MAX_SECS: i64 = 12 * 3600;

/// Padding in minutes as a client sent it, in seconds and within reason.
pub fn padding_secs(minutes: i64) -> i64 {
    minutes.clamp(0, 180) * 60
}

pub fn index_path(file: &Path) -> PathBuf {
    let mut p = file.as_os_str().to_owned();
    p.push(".idx.json");
    PathBuf::from(p)
}

pub fn sanitize(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let t = t.trim_matches('_').to_string();
    t.chars().take(80).collect()
}

/// Recording scheduler loop.
///
/// Sleeps until the next recording is due instead of polling: it wakes at the start
/// (minus pre-padding) of the next scheduled recording, at once when recordings or rules
/// change (`rec_wakeup`: panel, TV app, HTSP clients), and at least every 5 minutes as a
/// safety net (clock changes, suspend). Recording rules run when the guide changed (at
/// most once a minute, as before) and at least every 15 minutes, because the 48-hour
/// look-ahead window moves with time.
pub async fn scheduler_task(state: State) {
    // recordings interrupted by a restart
    if let Ok(list) = state.db.recordings_by_status("recording").await {
        for r in list {
            let _ = state.db.set_recording_status(r.id, "scheduled", "").await;
        }
    }
    const RULES_MIN_GAP: Duration = Duration::from_secs(60);
    const RULES_MAX_GAP: Duration = Duration::from_secs(15 * 60);
    const SAFETY_WAKE: Duration = Duration::from_secs(300);
    const RETENTION_EVERY: Duration = Duration::from_secs(3600);
    let mut rules_ran: Option<Instant> = None;
    let mut rules_epg = 0u64;
    let mut rules_exist = true;
    // first cleanup shortly after start, as before
    let mut retention_ran = Instant::now() + Duration::from_secs(25) - RETENTION_EVERY;
    let mut woken = false;
    loop {
        let ver = crate::db::epg_version();
        let rules_due = match rules_ran {
            None => true,
            Some(at) => {
                woken
                    || at.elapsed() >= RULES_MAX_GAP
                    || (ver != rules_epg && at.elapsed() >= RULES_MIN_GAP)
            }
        };
        if rules_due {
            match run_autorec(&state).await {
                Ok((_, n)) => rules_exist = n > 0,
                Err(e) => tracing::warn!("recording rules: {e:#}"),
            }
            rules_ran = Some(Instant::now());
            rules_epg = ver;
        }
        if retention_ran.elapsed() >= RETENTION_EVERY {
            retention_ran = Instant::now();
            if let Err(e) = retention(&state).await {
                tracing::warn!("recording cleanup: {e:#}");
            }
        }
        let next = match tick(&state).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("recording scheduler: {e:#}");
                Some(now() + 5)
            }
        };
        // how long to sleep
        let mut wait = SAFETY_WAKE;
        if let Some(at) = next {
            wait = wait.min(Duration::from_secs((at - now()).max(1) as u64));
        }
        if rules_exist {
            // pick up new guide data for the rules within a minute, like before
            let since = rules_ran.map(|t| t.elapsed()).unwrap_or_default();
            wait = wait.min(
                RULES_MIN_GAP
                    .saturating_sub(since)
                    .max(Duration::from_secs(1)),
            );
            wait = wait.min(
                RULES_MAX_GAP
                    .saturating_sub(since)
                    .max(Duration::from_secs(1)),
            );
        }
        woken = tokio::select! {
            _ = tokio::time::sleep(wait) => false,
            _ = state.rec_wakeup.notified() => true,
        };
    }
}

/// Compiles a rule pattern: a regular expression or (if invalid) a plain title fragment.
pub fn compile_pattern(p: &str) -> regex::Regex {
    regex::RegexBuilder::new(p.trim())
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .unwrap_or_else(|_| {
            regex::RegexBuilder::new(&regex::escape(p.trim()))
                .case_insensitive(true)
                .build()
                .unwrap()
        })
}

/// Series recording rules: schedules matching programmes within the next 48 h.
/// Applies the recording rules to the next 48 hours of the guide.
/// Returns (recordings created, active rules).
pub async fn run_autorec(state: &State) -> Result<(usize, usize)> {
    // one run at a time (scheduler and "run now" in the panel), so no duplicates
    static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = RUNNING.lock().await;
    let rules: Vec<_> = state
        .db
        .autorecs()
        .await?
        .into_iter()
        .filter(|r| r.enabled && !r.pattern.trim().is_empty())
        .collect();
    if rules.is_empty() {
        return Ok((0, 0));
    }
    let t = now();
    let events = state.db.epg_range(None, t, t + 48 * 3600).await?;
    let s = state.settings();
    let mut created = 0;
    let rules_len = rules.len();
    for rule in rules {
        let re = compile_pattern(&rule.pattern);
        for e in events
            .iter()
            .filter(|e| e.start > t && rule.channel_id.is_none_or(|c| c == e.channel_id))
        {
            if !re.is_match(&e.title) || state.db.recording_exists(e.channel_id, e.start).await? {
                continue;
            }
            let Some(ch) = state.db.channel(e.channel_id).await? else {
                continue;
            };
            if !ch.enabled {
                continue;
            }
            let desc = if e.description.is_empty() {
                &e.summary
            } else {
                &e.description
            };
            let id = state
                .db
                .create_recording(
                    &ch,
                    &e.title,
                    desc,
                    e.start,
                    e.stop,
                    s.recording_pre_padding_min as i64 * 60,
                    s.recording_post_padding_min as i64 * 60,
                )
                .await?;
            state.db.set_recording_autorec(id, rule.id).await?;
            tracing::info!("rule “{}”: scheduled {} ({})", rule.name, e.title, ch.name);
            created += 1;
        }
    }
    Ok((created, rules_len))
}

/// Deletes old recordings (by age) and the oldest ones when space runs low.
pub async fn retention(state: &State) -> Result<usize> {
    let s = state.settings();
    if s.recordings_keep_days == 0 && s.recordings_min_free_gb == 0 {
        return Ok(0);
    }
    let mut done: Vec<Recording> = state.db.recordings_by_status("completed").await?;
    done.sort_by_key(|r| r.start);
    let mut removed = 0;
    let cutoff = now() - s.recordings_keep_days as i64 * 86400;
    let mut remaining = Vec::new();
    for r in done {
        if s.recordings_keep_days > 0 && r.stop < cutoff {
            remove_recording(state, &r).await?;
            removed += 1;
        } else {
            remaining.push(r);
        }
    }
    if s.recordings_min_free_gb > 0 {
        let need = s.recordings_min_free_gb as u64 * 1024 * 1024 * 1024;
        for r in remaining.into_iter().take(100) {
            match free_space(&state.recordings_dir()) {
                Some(free) if free < need => {
                    remove_recording(state, &r).await?;
                    removed += 1;
                }
                _ => break,
            }
        }
    }
    if removed > 0 {
        tracing::info!("cleanup: deleted {removed} recordings");
    }
    Ok(removed)
}

/// Deletes a recording's files and its database row (stop it first).
pub async fn remove_recording(state: &State, r: &Recording) -> Result<()> {
    if !r.file.is_empty() {
        let p = Path::new(&r.file);
        let _ = tokio::fs::remove_file(p).await;
        let _ = tokio::fs::remove_file(index_path(p)).await;
    }
    state.db.delete_recording(r.id).await
}

/// Free space (bytes) on the directory's file system.
pub fn free_space(path: &Path) -> Option<u64> {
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
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Starts the recordings that are due; returns when the next one is (unix seconds).
async fn tick(state: &State) -> Result<Option<i64>> {
    let t = now();
    let mut next: Option<i64> = None;
    for r in state.db.recordings_by_status("scheduled").await? {
        let begin = r.start - r.pre_padding;
        let end = r.stop + r.post_padding;
        if t < begin {
            next = Some(next.map_or(begin, |n| n.min(begin)));
            continue;
        }
        if t >= end {
            state
                .db
                .set_recording_status(r.id, "failed", "not started before the programme ended")
                .await?;
            continue;
        }
        if t >= begin && !state.recordings_running.lock().unwrap().contains_key(&r.id) {
            let stop = Arc::new(AtomicBool::new(false));
            state
                .recordings_running
                .lock()
                .unwrap()
                .insert(r.id, stop.clone());
            state.db.set_recording_status(r.id, "recording", "").await?;
            let st = state.clone();
            tokio::spawn(async move {
                let id = r.id;
                let res = record(&st, r, stop).await;
                st.recordings_running.lock().unwrap().remove(&id);
                match res {
                    Ok(status) => {
                        let _ = st.db.set_recording_status(id, &status, "").await;
                    }
                    Err(e) => {
                        tracing::warn!("recording {id}: {e:#}");
                        let _ = st
                            .db
                            .set_recording_status(id, "failed", &format!("{e:#}"))
                            .await;
                    }
                }
            });
        }
    }
    Ok(next)
}

/// Stops a running recording.
pub fn stop_recording(state: &State, id: i64) -> bool {
    if let Some(f) = state.recordings_running.lock().unwrap().get(&id) {
        f.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

async fn record(state: &State, r: Recording, stop: Arc<AtomicBool>) -> Result<String> {
    let channel_id = r
        .channel_id
        .ok_or_else(|| anyhow!("the recording’s channel was deleted"))?;
    let end = r.stop + r.post_padding;
    let dir = state.recordings_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let when = chrono::DateTime::from_timestamp(r.start, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d_%H%M")
                .to_string()
        })
        .unwrap_or_default();
    let file = dir.join(format!(
        "{}_{}_{}_{}.ts",
        when,
        sanitize(&r.channel_name),
        sanitize(&r.title),
        r.id
    ));
    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .await?;
    let mut offset = out.metadata().await?.len();
    let idx_path = index_path(&file);
    let mut index: RecIndex = match tokio::fs::read(&idx_path).await {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => RecIndex::default(),
    };
    // keep the index consistent with the file after a restart
    let indexed: u64 = index.segments.last().map(|(o, l, _)| o + l).unwrap_or(0);
    if indexed != offset {
        out.set_len(indexed).await?;
        offset = indexed;
    }
    state
        .db
        .set_recording_file(
            r.id,
            &file.to_string_lossy(),
            offset as i64,
            index.segments.iter().map(|s| s.2).sum(),
        )
        .await?;
    let mut last_err = String::new();
    while now() < end && !stop.load(Ordering::Relaxed) {
        let mut stream = match open_service(state, channel_id, "pass", Priority::Recording).await {
            Ok(s) => s,
            Err(e) => {
                last_err = format!("{e:#}");
                tracing::warn!("recording {}: {last_err}, retrying in 20 s", r.id);
                state
                    .db
                    .set_recording_status(r.id, "recording", &last_err)
                    .await?;
                tokio::time::sleep(Duration::from_secs(20)).await;
                continue;
            }
        };
        let guard = state.clients.register(NewClient {
            kind: "recording",
            channel_id,
            channel_name: &r.channel_name,
            ip: "-",
            user_agent: &r.title,
            who: "recording",
            profile: "pass",
        });
        let mut seg = Segmenter::new(
            ServiceFilter::new(None, None),
            6.0,
            index.segments.len() as u64,
        );
        let mut aligner = Aligner::new();
        let mut dirty = 0;
        loop {
            if now() >= end || stop.load(Ordering::Relaxed) {
                break;
            }
            let chunk = match tokio::time::timeout(Duration::from_secs(2), stream.rx.recv()).await {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(_) => continue,
            };
            let mut segs = Vec::new();
            aligner.push(&chunk, |p| {
                if let Some(s) = seg.push(p) {
                    segs.push(s);
                }
            });
            for s in segs {
                out.write_all(&s.data).await?;
                index
                    .segments
                    .push((offset, s.data.len() as u64, s.duration));
                offset += s.data.len() as u64;
                guard.add_bytes(s.data.len() as u64);
                dirty += 1;
            }
            if dirty >= 1 {
                out.flush().await?;
                tokio::fs::write(&idx_path, serde_json::to_vec(&index)?).await?;
                state
                    .db
                    .set_recording_file(
                        r.id,
                        &file.to_string_lossy(),
                        offset as i64,
                        index.segments.iter().map(|s| s.2).sum(),
                    )
                    .await?;
                dirty = 0;
            }
        }
        if let Some(s) = seg.flush() {
            out.write_all(&s.data).await?;
            index
                .segments
                .push((offset, s.data.len() as u64, s.duration));
            offset += s.data.len() as u64;
        }
        drop(guard);
        if now() < end && !stop.load(Ordering::Relaxed) {
            last_err = "stream interrupted".into();
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
    out.flush().await?;
    index.complete = true;
    tokio::fs::write(&idx_path, serde_json::to_vec(&index)?).await?;
    let dur: f64 = index.segments.iter().map(|s| s.2).sum();
    state
        .db
        .set_recording_file(r.id, &file.to_string_lossy(), offset as i64, dur)
        .await?;
    if index.segments.is_empty() {
        return Err(anyhow!(if last_err.is_empty() {
            "no data".to_string()
        } else {
            last_err
        }));
    }
    Ok("completed".to_string())
}

/// VOD playlist (HLS with byte ranges) for a recording.
pub async fn vod_playlist(rec: &Recording, file_url: &str) -> Result<String> {
    let idx: RecIndex = match tokio::fs::read(index_path(Path::new(&rec.file))).await {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => return Err(anyhow!("recording index missing")),
    };
    let target = idx
        .segments
        .iter()
        .map(|s| s.2)
        .fold(1.0f64, f64::max)
        .ceil() as u64;
    let finished = idx.complete || rec.status != "recording";
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:{}\n",
        if finished { "VOD" } else { "EVENT" }
    );
    for (off, len, dur) in &idx.segments {
        out.push_str(&format!(
            "#EXTINF:{dur:.3},\n#EXT-X-BYTERANGE:{len}@{off}\n{file_url}\n"
        ));
    }
    if finished {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_names() {
        assert_eq!(
            sanitize("Wiadomości: 19:30 / TVP1"),
            "Wiadomości__19_30___TVP1"
        );
        assert_eq!(
            index_path(Path::new("/r/a.ts")),
            PathBuf::from("/r/a.ts.idx.json")
        );
    }
}
