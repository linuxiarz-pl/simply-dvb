//! Live HLS sessions: one session per (channel, profile), shared by viewers.

use crate::app::State;
use crate::pipeline::open_service;
use crate::stream::filter::ServiceFilter;
use crate::stream::segmenter::{Segment, Segmenter};
use crate::ts::packet::Aligner;
use crate::tuner::Priority;
use anyhow::{anyhow, Result};
use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub struct HlsSession {
    pub channel_id: i64,
    pub profile: String,
    segs: Mutex<VecDeque<Segment>>,
    notify: Notify,
    last_access: Mutex<Instant>,
    pub error: Mutex<Option<String>>,
    pub done: AtomicBool,
    pub started: Instant,
    pub adapter: Mutex<String>,
    /// Panel players watching (viewer id → last request). A session whose tracked viewers
    /// all left ends right away instead of waiting for the idle timeout.
    viewers: Mutex<HashMap<String, Instant>>,
}

impl HlsSession {
    pub fn touch(&self) {
        *self.last_access.lock().unwrap() = Instant::now();
    }

    pub fn see(&self, viewer: &str) {
        self.viewers
            .lock()
            .unwrap()
            .insert(viewer.to_string(), Instant::now());
    }

    /// Removes a viewer; true when it was the last one (the session can end now).
    fn forget(&self, viewer: &str) -> bool {
        let mut v = self.viewers.lock().unwrap();
        v.remove(viewer).is_some() && v.is_empty()
    }

    fn expire(&self) {
        *self.last_access.lock().unwrap() = Instant::now() - Duration::from_secs(86_400);
    }

    fn idle_for(&self) -> Duration {
        self.last_access.lock().unwrap().elapsed()
    }

    pub fn segment(&self, seq: u64) -> Option<Bytes> {
        self.segs
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.seq == seq)
            .map(|s| s.data.clone())
    }

    pub fn has_segments(&self) -> bool {
        !self.segs.lock().unwrap().is_empty()
    }

    pub fn last_seq(&self) -> Option<u64> {
        self.segs.lock().unwrap().back().map(|s| s.seq)
    }

    /// Waits for the first segment / an error.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            if self.has_segments() {
                return Ok(());
            }
            if let Some(e) = self.error.lock().unwrap().clone() {
                return Err(anyhow!(e));
            }
            if self.done.load(Ordering::Relaxed) {
                return Err(anyhow!("session ended"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(anyhow!("no data from the stream (timed out)"));
            }
            let _ = tokio::time::timeout(left.min(Duration::from_millis(500)), notified).await;
        }
    }

    /// Waits until the segment with the given number is available.
    pub async fn wait_segment(&self, seq: u64, timeout: Duration) -> Option<Bytes> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            if let Some(b) = self.segment(seq) {
                return Some(b);
            }
            if self.last_seq().is_some_and(|l| l >= seq) || self.done.load(Ordering::Relaxed) {
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let _ = tokio::time::timeout(left.min(Duration::from_millis(500)), notified).await;
        }
    }

    /// Live playlist. `suffix` (e.g. "?token=...") is appended to segment URLs.
    pub fn playlist(&self, suffix: &str) -> String {
        let segs = self.segs.lock().unwrap();
        let target = segs
            .iter()
            .map(|s| s.duration)
            .fold(1.0f64, f64::max)
            .ceil() as u64;
        let first = segs.front().map(|s| s.seq).unwrap_or(0);
        let mut out = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for s in segs.iter() {
            out.push_str(&format!(
                "#EXTINF:{:.3},\n{}.ts{}\n",
                s.duration, s.seq, suffix
            ));
        }
        out
    }
}

#[derive(Default)]
pub struct HlsManager {
    sessions: Mutex<HashMap<(i64, String), Arc<HlsSession>>>,
}

impl HlsManager {
    pub fn get(&self, channel_id: i64, profile: &str) -> Option<Arc<HlsSession>> {
        self.sessions
            .lock()
            .unwrap()
            .get(&(channel_id, profile.to_string()))
            .cloned()
    }

    /// Returns an existing session or starts a new one.
    pub fn get_or_start(
        &self,
        state: &State,
        channel_id: i64,
        profile: &str,
        viewer: Option<&str>,
    ) -> Arc<HlsSession> {
        let mut map = self.sessions.lock().unwrap();
        let key = (channel_id, profile.to_string());
        if let Some(v) = viewer {
            // the same player switched channel/profile: its other sessions end now
            for (k, s) in map.iter() {
                if *k != key && s.forget(v) {
                    s.expire();
                }
            }
        }
        if let Some(s) = map.get(&key) {
            if !s.done.load(Ordering::Relaxed) {
                s.touch();
                if let Some(v) = viewer {
                    s.see(v);
                }
                return s.clone();
            }
        }
        let sess = Arc::new(HlsSession {
            channel_id,
            profile: profile.to_string(),
            segs: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            last_access: Mutex::new(Instant::now()),
            error: Mutex::new(None),
            done: AtomicBool::new(false),
            started: Instant::now(),
            adapter: Mutex::new(String::new()),
            viewers: Mutex::new(HashMap::new()),
        });
        if let Some(v) = viewer {
            sess.see(v);
        }
        map.insert(key, sess.clone());
        let st = state.clone();
        let s2 = sess.clone();
        tokio::spawn(async move {
            if let Err(e) = run_session(&st, &s2).await {
                tracing::warn!("HLS channel {}: {e:#}", s2.channel_id);
                *s2.error.lock().unwrap() = Some(format!("{e:#}"));
            }
            s2.done.store(true, Ordering::Relaxed);
            s2.notify.notify_waiters();
        });
        sess
    }

    /// A player stopped: sessions it was the last viewer of end now.
    pub fn leave(&self, viewer: &str) {
        for s in self.sessions.lock().unwrap().values() {
            if s.forget(viewer) {
                s.expire();
                tracing::debug!("HLS channel {}: last viewer left", s.channel_id);
            }
        }
    }

    pub fn reap(&self) {
        self.sessions.lock().unwrap().retain(|_, s| {
            !s.done.load(Ordering::Relaxed) || s.idle_for() < Duration::from_secs(5)
        });
    }

    pub fn list(&self) -> Vec<Arc<HlsSession>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    pub fn stop_all(&self) {
        for s in self.sessions.lock().unwrap().values() {
            *s.last_access.lock().unwrap() = Instant::now() - Duration::from_secs(3600);
        }
    }
}

async fn run_session(state: &State, sess: &Arc<HlsSession>) -> Result<()> {
    let settings = state.settings();
    let idle = Duration::from_secs(settings.hls_idle_seconds as u64);
    let window = settings.hls_window as usize;
    let mut stream = open_service(state, sess.channel_id, &sess.profile, Priority::Normal).await?;
    *sess.adapter.lock().unwrap() = stream.adapter.clone();
    tracing::info!(
        "HLS: starting channel {} ({}) profile {}",
        stream.source.channel.name,
        stream.adapter,
        sess.profile
    );
    let mut segmenter = Segmenter::new(
        ServiceFilter::new(None, None),
        settings.hls_segment_seconds as f64,
        0,
    );
    let mut aligner = Aligner::new();
    let mut last_data = Instant::now();
    loop {
        if sess.idle_for() > idle {
            tracing::info!(
                "HLS: session for channel {} ended (no viewers)",
                stream.source.channel.name
            );
            return Ok(());
        }
        match tokio::time::timeout(Duration::from_secs(1), stream.rx.recv()).await {
            Ok(Some(chunk)) => {
                last_data = Instant::now();
                let mut new = Vec::new();
                aligner.push(&chunk, |p| {
                    if let Some(s) = segmenter.push(p) {
                        new.push(s);
                    }
                });
                if !new.is_empty() {
                    let mut segs = sess.segs.lock().unwrap();
                    for s in new {
                        segs.push_back(s);
                    }
                    while segs.len() > window {
                        segs.pop_front();
                    }
                    drop(segs);
                    sess.notify.notify_waiters();
                }
            }
            Ok(None) => {
                let e = stream.error.lock().unwrap().clone();
                return Err(anyhow!(if e.is_empty() {
                    "stream ended".to_string()
                } else {
                    e
                }));
            }
            Err(_) => {
                if last_data.elapsed() > Duration::from_secs(15) {
                    return Err(anyhow!("no data from the tuner for 15 s"));
                }
            }
        }
    }
}
