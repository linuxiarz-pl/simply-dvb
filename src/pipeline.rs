//! Single-service stream: tuner subscription -> service filter -> (optionally ffmpeg).

use crate::app::State;
use crate::db::{Channel, Mux, Service};
use crate::stream::filter::ServiceFilter;
use crate::ts::packet::Aligner;
use crate::tuner::Priority;
use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub const PROFILES: &[(&str, &str)] = &[
    ("pass", "Original (no transcoding)"),
    ("aac", "Video unchanged, audio converted to AAC (browsers)"),
    ("h264", "Full transcoding to H.264 720p + AAC"),
    (
        "h264_480",
        "Full transcoding to H.264 480p + AAC (slow connections)",
    ),
];

pub fn valid_profile(p: &str) -> bool {
    PROFILES.iter().any(|(n, _)| *n == p)
}

/// Maps tvheadend (and own) profile names to simply-dvb profiles.
/// Unknown names → "pass" (compatibility with tvheadend clients that send their own profiles).
pub fn normalize_profile(p: &str) -> &'static str {
    let p = p.trim().to_ascii_lowercase();
    match p.as_str() {
        "aac" | "audio-aac" | "webtv-aac" => "aac",
        "h264"
        | "webtv-h264-aac-mpegts"
        | "webtv-h264-aac-matroska"
        | "webtv-vp8-vorbis-webm"
        | "webtv-h264"
        | "h264-aac"
        | "720p"
        | "h264_720" => "h264",
        "h264_480" | "h264-480" | "480p" | "sd" | "low" => "h264_480",
        _ => "pass",
    }
}

#[derive(Clone)]
pub struct ChannelSource {
    pub channel: Channel,
    pub service: Service,
    pub mux: Mux,
}

pub async fn resolve(state: &State, channel_id: i64) -> Result<ChannelSource> {
    let channel = state
        .db
        .channel(channel_id)
        .await?
        .ok_or_else(|| anyhow!("channel does not exist"))?;
    let sid = channel
        .service_id
        .ok_or_else(|| anyhow!("channel has no service assigned"))?;
    let service = state
        .db
        .service(sid)
        .await?
        .ok_or_else(|| anyhow!("channel service does not exist"))?;
    let mux = state
        .db
        .mux(service.mux_id)
        .await?
        .ok_or_else(|| anyhow!("mux does not exist"))?;
    if !mux.enabled {
        bail!("mux is disabled");
    }
    Ok(ChannelSource {
        channel,
        service,
        mux,
    })
}

/// Tells the tuner which PIDs this client needs whenever the service's PMT changes.
#[derive(Default)]
struct PidFollower {
    last: Option<Vec<u16>>,
}

impl PidFollower {
    fn check(&mut self, filter: &ServiceFilter, sub: &crate::tuner::Subscription) {
        let want = filter.wanted_pids();
        if want != self.last {
            sub.want_pids(want.clone());
            self.last = want;
        }
    }
}

/// Saves the stream list of the played service once its PMT is seen, so the channel
/// list shows codecs even when the scan timed out before the PMT arrived.
struct PmtLearner {
    state: Option<State>,
    service_id: i64,
    known: String,
}

impl PmtLearner {
    fn new(state: &State, service_id: i64, known: &str) -> Self {
        Self {
            state: Some(state.clone()),
            service_id,
            known: known.to_string(),
        }
    }

    fn check(&mut self, filter: &ServiceFilter) {
        let Some(pmt) = filter.pmt.as_ref() else {
            return;
        };
        let Some(state) = self.state.take() else {
            return;
        };
        if pmt.streams.is_empty()
            || serde_json::to_string(&pmt.streams).ok().as_deref() == Some(self.known.as_str())
        {
            return;
        }
        let (pmt, id) = (pmt.clone(), self.service_id);
        tokio::spawn(async move {
            match state.db.set_service_streams(id, &pmt).await {
                Ok(true) => tracing::info!(
                    "service #{id}: streams learned while playing ({})",
                    pmt.streams
                        .iter()
                        .map(|s| s.kind.label())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Ok(false) => {}
                Err(e) => tracing::warn!("saving streams of service #{id}: {e:#}"),
            }
        });
    }
}

struct AbortOnDrop(Vec<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

pub struct ServiceStream {
    pub rx: mpsc::Receiver<Bytes>,
    pub source: ChannelSource,
    pub adapter: String,
    pub error: Arc<Mutex<String>>,
    _tasks: AbortOnDrop,
}

/// Video arguments of the 480p profile: the H.264 arguments with the picture scaled to
/// 480 lines and the bitrate capped for slow connections.
fn args_480(h264_args: &str) -> Vec<String> {
    let mut a = shell_split(h264_args);
    let mut scaled = false;
    for i in 0..a.len() {
        if (a[i] == "-vf" || a[i] == "-filter:v") && i + 1 < a.len() {
            let f = &a[i + 1];
            let new = if let Some(p) = f.find("scale=") {
                let end = f[p..].find(',').map(|e| p + e).unwrap_or(f.len());
                format!("{}scale=-2:480{}", &f[..p], &f[end..])
            } else {
                format!("{f},scale=-2:480")
            };
            a[i + 1] = new;
            scaled = true;
        }
    }
    if !scaled {
        a.splice(0..0, ["-vf".to_string(), "scale=-2:480".to_string()]);
    }
    a.extend(
        ["-maxrate", "1500k", "-bufsize", "3000k"]
            .iter()
            .map(|s| s.to_string()),
    );
    a
}

fn ffmpeg_args(profile: &str, h264_args: &str, keyframe_secs: f64) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-fflags",
        "+genpts+discardcorrupt",
        "-analyzeduration",
        "3000000",
        "-probesize",
        "3000000",
        "-f",
        "mpegts",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0?",
        "-map",
        "0:a:0?",
        "-sn",
        "-dn",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match profile {
        "aac" => a.extend(["-c:v", "copy"].iter().map(|s| s.to_string())),
        "h264_480" => a.extend(args_480(h264_args)),
        _ => a.extend(shell_split(h264_args)),
    }
    if profile != "aac" {
        // keyframes at the HLS segment length, so segments can be cut that short
        a.push("-force_key_frames".into());
        a.push(format!("expr:gte(t,n_forced*{keyframe_secs})"));
    }
    a.extend(
        [
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-ac",
            "2",
            "-f",
            "mpegts",
            "-mpegts_flags",
            "+resend_headers",
            "-muxdelay",
            "0",
            "pipe:1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    a
}

/// Simple argument splitting with single- and double-quote support.
pub fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                has = true;
            }
            None if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            None => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// PAT, PMT, PCR and elementary streams of a service as last seen in its PMT – the same
/// set (sorted) that [`ServiceFilter::wanted_pids`] produces from a matching PMT.
fn initial_pids(svc: &crate::db::Service) -> Vec<u16> {
    let pmt = svc.pmt_pid as u16;
    let mut v = vec![0u16, pmt];
    if let Ok(streams) = serde_json::from_str::<Vec<crate::ts::tables::PmtStream>>(&svc.streams) {
        if !streams.is_empty() {
            if (0..0x2000).contains(&svc.pcr_pid) {
                v.push(svc.pcr_pid as u16);
            }
            v.extend(streams.iter().map(|s| s.pid));
        }
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// Opens the MPEG-TS stream of the selected channel.
pub async fn open_service(
    state: &State,
    channel_id: i64,
    profile: &str,
    prio: Priority,
) -> Result<ServiceStream> {
    if !valid_profile(profile) {
        bail!("unknown profile: {profile}");
    }
    if profile != "pass" && !state.has_ffmpeg() {
        // ffmpeg may have been installed after start – check again before giving up
        state.detect_ffmpeg().await;
        if !state.has_ffmpeg() {
            bail!(
                "ffmpeg is not installed on the server – the “{profile}” transcoding profile is unavailable; play the original stream (pass) or install ffmpeg"
            );
        }
    }
    let source = resolve(state, channel_id).await?;
    let pmt_pid = source.service.pmt_pid as u16;
    // Declare the PIDs known from the scan right away. Adding PIDs to a running demux
    // filter later (once the PMT arrives) makes some tuner bridges drop a few packets,
    // which showed up as dropped frames 2–3 s into playback. The PMT still corrects
    // the list if the broadcaster changed it (see `PidFollower`).
    let mut sub = state
        .tuners
        .subscribe_pids(&source.mux, prio, Some(initial_pids(&source.service)))
        .await?;
    let adapter = sub.adapter.clone();
    let (tx, rx) = mpsc::channel::<Bytes>(512);
    let sid = source.service.sid as u16;
    let error = Arc::new(Mutex::new(String::new()));
    let learn = PmtLearner::new(state, source.service.id, &source.service.streams);

    if profile == "pass" {
        let task = tokio::spawn(async move {
            let mut filter = ServiceFilter::new(Some(sid), Some(pmt_pid)).start_at_keyframe();
            let mut aligner = Aligner::new();
            let mut out = Vec::with_capacity(188 * 400);
            let mut learn = learn;
            let mut follow = PidFollower::default();
            while let Some(chunk) = sub.recv().await {
                aligner.push(&chunk, |p| filter.push(p, &mut out));
                learn.check(&filter);
                follow.check(&filter, &sub);
                if !out.is_empty() {
                    let b = Bytes::from(std::mem::replace(&mut out, Vec::with_capacity(188 * 400)));
                    if tx.send(b).await.is_err() {
                        break;
                    }
                }
            }
        });
        return Ok(ServiceStream {
            rx,
            source,
            adapter,
            error,
            _tasks: AbortOnDrop(vec![task]),
        });
    }

    let s = state.settings();
    let mut child = tokio::process::Command::new(&s.ffmpeg_path)
        .args(ffmpeg_args(profile, &s.ffmpeg_h264_args, s.hls_segment()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "starting ffmpeg ({}) – install ffmpeg or change its path in settings",
                s.ffmpeg_path
            )
        })?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let writer = tokio::spawn(async move {
        let mut filter = ServiceFilter::new(Some(sid), Some(pmt_pid)).start_at_keyframe();
        let mut aligner = Aligner::new();
        let mut out = Vec::with_capacity(188 * 400);
        let mut learn = learn;
        let mut follow = PidFollower::default();
        while let Some(chunk) = sub.recv().await {
            aligner.push(&chunk, |p| filter.push(p, &mut out));
            learn.check(&filter);
            follow.check(&filter, &sub);
            if !out.is_empty() {
                if stdin.write_all(&out).await.is_err() {
                    break;
                }
                out.clear();
            }
        }
    });
    let err2 = error.clone();
    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; 188 * 256];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(child);
    });
    let stderr_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        if !s.trim().is_empty() {
            tracing::warn!("ffmpeg: {}", s.trim());
            let t = s.trim();
            let tail: String = t
                .chars()
                .rev()
                .take(500)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            *err2.lock().unwrap() = tail;
        }
    });
    Ok(ServiceStream {
        rx,
        source,
        adapter,
        error,
        _tasks: AbortOnDrop(vec![writer, reader, stderr_task]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_args() {
        assert_eq!(
            shell_split("-vf scale=-2:'min(720,ih)' -crf 23"),
            vec!["-vf", "scale=-2:min(720,ih)", "-crf", "23"]
        );
        assert_eq!(shell_split("  a  \"b c\" ''"), vec!["a", "b c", ""]);
        assert!(ffmpeg_args("aac", "", 1.0).contains(&"copy".to_string()));
        let a = ffmpeg_args(
            "h264_480",
            "-vf yadif=0:-1:1,scale=-2:720 -c:v libx264",
            1.0,
        );
        assert!(a.contains(&"yadif=0:-1:1,scale=-2:480".to_string()));
        assert!(a.contains(&"1500k".to_string()));
        let a = args_480("-c:v libx264");
        assert_eq!(&a[..2], &["-vf".to_string(), "scale=-2:480".to_string()]);
    }
}
