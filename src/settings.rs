//! Application settings edited in the panel (stored in the database as JSON).

pub use crate::acl::AclEntry;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct XmltvSource {
    pub url: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn no() -> bool {
    false
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Server name shown in the panel.
    pub server_name: String,
    /// Public base URL (e.g. https://tv.example.com). Empty = from the Host header.
    pub public_url: String,

    /// Networks/hosts from which streams, M3U and EPG are available without a token.
    /// Host names (DDNS) are resolved every minute.
    pub stream_open_cidrs: Vec<AclEntry>,
    /// Networks/hosts allowed to reach the panel (empty = all).
    pub panel_allow_cidrs: Vec<AclEntry>,
    /// Trusted reverse proxies (for X-Forwarded-For / X-Forwarded-Proto).
    pub trusted_proxies: Vec<IpNet>,
    /// Panel session lifetime (hours).
    pub session_hours: u32,

    /// Target HLS segment length (seconds).
    pub hls_segment_seconds: u32,
    /// Number of segments in the live playlist.
    pub hls_window: u32,
    /// Low-latency HLS: 1-second segments (and keyframes every second when transcoding),
    /// so players start sooner and stay ~2–3 s behind the broadcast instead of ~6–8 s.
    /// Overrides `hls_segment_seconds`.
    pub hls_low_latency: bool,
    /// Idle seconds after which an HLS session is closed.
    pub hls_idle_seconds: u32,
    /// How many seconds a tuner stays tuned after the last client leaves.
    pub tuner_linger_seconds: u32,
    /// Let the kernel pass only the PIDs that clients need instead of the whole
    /// multiplex (much less CPU). Off = always read the whole multiplex.
    pub tuner_pid_filter: bool,
    /// Default M3U format: "hls" or "ts".
    pub m3u_format: String,

    /// Path to ffmpeg (transcoding profiles for browsers).
    pub ffmpeg_path: String,
    /// H.264 profile parameters (video).
    pub ffmpeg_h264_args: String,

    pub epg_ota_enabled: bool,
    /// Interval in hours for walking muxes with enabled channels (0 = passive only).
    pub epg_grab_interval_hours: u32,
    /// Seconds spent collecting EPG on one mux.
    pub epg_grab_seconds: u32,
    /// Hours of past EPG to keep.
    pub epg_keep_past_hours: u32,
    pub xmltv_sources: Vec<XmltvSource>,
    pub xmltv_interval_hours: u32,
    /// XMLTV only fills the gaps in the broadcast EPG instead of replacing it. On for new
    /// installations; a configuration saved by an older version keeps its behaviour.
    #[serde(default = "no")]
    pub xmltv_fill_only: bool,

    /// Icon URL templates: {slug} – the channel name as e.g. "tvp-1-hd".
    pub icon_sources: Vec<String>,

    pub recordings_dir: String,
    pub recording_pre_padding_min: u32,
    pub recording_post_padding_min: u32,
    /// Delete finished recordings older than N days (0 = never).
    pub recordings_keep_days: u32,
    /// Delete the oldest recordings when free space drops below N GiB (0 = disabled).
    pub recordings_min_free_gb: u32,

    pub scan_create_channels: bool,
    pub scan_include_radio: bool,
    pub scan_include_scrambled: bool,
    pub scan_lock_timeout_ms: u32,
    /// Background scan of saved muxes on an idle adapter every N hours (0 = off).
    pub idle_scan_hours: u32,
    /// Minutes all tuners must be idle before a background scan starts.
    pub idle_scan_quiet_minutes: u32,
    /// Background scan follows the NIT to find new muxes.
    pub idle_scan_follow_nit: bool,
    /// Background scan creates channels for new services (otherwise they only appear in "Add from services").
    pub idle_scan_create_channels: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let private = [
            "127.0.0.0/8",
            "::1/128",
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "fc00::/7",
            "fe80::/10",
        ];
        Settings {
            server_name: "simply-dvb".into(),
            public_url: String::new(),
            stream_open_cidrs: private
                .iter()
                .map(|s| AclEntry::Net(s.parse().unwrap()))
                .collect(),
            panel_allow_cidrs: vec![],
            trusted_proxies: vec![],
            session_hours: 24 * 14,
            hls_segment_seconds: 2,
            hls_window: 8,
            hls_low_latency: true,
            hls_idle_seconds: 30,
            tuner_linger_seconds: 8,
            tuner_pid_filter: true,
            m3u_format: "ts".into(),
            ffmpeg_path: "ffmpeg".into(),
            ffmpeg_h264_args: "-vf yadif=0:-1:1,scale=-2:720 -c:v libx264 -preset veryfast -tune zerolatency -crf 23 -g 50 -bf 0 -pix_fmt yuv420p".into(),
            epg_ota_enabled: true,
            epg_grab_interval_hours: 3,
            epg_grab_seconds: 90,
            epg_keep_past_hours: 12,
            xmltv_sources: vec![],
            xmltv_interval_hours: 12,
            xmltv_fill_only: true,
            icon_sources: vec![
                "https://raw.githubusercontent.com/tv-logo/tv-logos/main/countries/poland/{slug}-pl.png".into(),
                "https://raw.githubusercontent.com/tv-logo/tv-logos/main/countries/international/{slug}-int.png".into(),
            ],
            recordings_dir: String::new(),
            recording_pre_padding_min: 2,
            recording_post_padding_min: 5,
            recordings_keep_days: 0,
            recordings_min_free_gb: 0,
            scan_create_channels: true,
            scan_include_radio: true,
            scan_include_scrambled: false,
            scan_lock_timeout_ms: 2500,
            idle_scan_hours: 24,
            idle_scan_quiet_minutes: 10,
            idle_scan_follow_nit: true,
            idle_scan_create_channels: false,
        }
    }
}

impl Settings {
    /// Segment length the live HLS sessions use.
    pub fn hls_segment(&self) -> f64 {
        if self.hls_low_latency {
            1.0
        } else {
            self.hls_segment_seconds as f64
        }
    }

    /// Segments kept in a live playlist: at least ~10 s, so players that start a few
    /// segments behind the live edge (VLC, TVs) still have room.
    pub fn hls_window_len(&self) -> usize {
        let min = (10.0 / self.hls_segment()).ceil() as usize;
        (self.hls_window as usize).max(min)
    }

    pub fn validate(&mut self) -> Result<(), String> {
        if !(1..=10).contains(&self.hls_segment_seconds) {
            return Err("HLS segment length must be 1–10 s".into());
        }
        if !(3..=60).contains(&self.hls_window) {
            return Err("HLS window must be 3–60 segments".into());
        }
        self.hls_idle_seconds = self.hls_idle_seconds.clamp(10, 600);
        self.session_hours = self.session_hours.clamp(1, 24 * 365);
        self.epg_grab_seconds = self.epg_grab_seconds.clamp(10, 600);
        self.scan_lock_timeout_ms = self.scan_lock_timeout_ms.clamp(500, 15_000);
        self.idle_scan_hours = self.idle_scan_hours.min(24 * 30);
        self.idle_scan_quiet_minutes = self.idle_scan_quiet_minutes.clamp(1, 24 * 60);
        if self.m3u_format != "hls" && self.m3u_format != "ts" {
            return Err("M3U format: hls or ts".into());
        }
        self.public_url = self.public_url.trim().trim_end_matches('/').to_string();
        if !self.public_url.is_empty()
            && !(self.public_url.starts_with("http://") || self.public_url.starts_with("https://"))
        {
            return Err("public URL must start with http:// or https://".into());
        }
        self.ffmpeg_path = self.ffmpeg_path.trim().to_string();
        check_ffmpeg_path(&self.ffmpeg_path)?;
        check_ffmpeg_args(&self.ffmpeg_h264_args)?;
        for s in &self.xmltv_sources {
            if !(s.url.starts_with("http://") || s.url.starts_with("https://")) {
                return Err(format!("invalid XMLTV URL: {}", s.url));
            }
        }
        Ok(())
    }
}

/// The panel may choose which ffmpeg runs, not which program: `ffmpeg`, `ffmpeg7` or an
/// absolute path to one (e.g. /usr/lib/jellyfin-ffmpeg/ffmpeg).
fn check_ffmpeg_path(p: &str) -> Result<(), String> {
    let path = std::path::Path::new(p);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let plain = path
        .components()
        .all(|c| !matches!(c, std::path::Component::ParentDir));
    if name.starts_with("ffmpeg") && plain && (p == name || path.is_absolute()) {
        Ok(())
    } else {
        Err("ffmpeg path: the program must be called ffmpeg (a name or a full path)".into())
    }
}

/// Encoder options only: nothing that opens further files or addresses. Hardware devices
/// under /dev/dri are allowed.
fn check_ffmpeg_args(args: &str) -> Result<(), String> {
    const FLAGS: [&str; 6] = ["-an", "-sn", "-dn", "-vn", "-shortest", "-copyts"];
    const DENIED: [&str; 12] = [
        "-i",
        "-y",
        "-n",
        "-f",
        "-report",
        "-progress",
        "-attach",
        "-passlogfile",
        "-vstats",
        "-vstats_file",
        "-sdp_file",
        "-stats_enc_post",
    ];
    // filters and sources that read or write files
    const FILES: [&str; 6] = ["movie=", "file=", "filename=", "file:", "://", "subtitles="];
    let bad = |a: &str| Err(format!("ffmpeg arguments: {a} is not allowed"));
    let mut value_expected = false;
    for a in crate::pipeline::shell_split(args) {
        let option = a.len() > 1
            && a.starts_with('-')
            && !a[1..].starts_with(|c: char| c.is_ascii_digit() || c == '.');
        if option {
            if a.starts_with("-/")
                || a.starts_with("-filter_script")
                || a.starts_with("-dump_attachment")
                || a.starts_with("-stats_")
                || DENIED.contains(&a.as_str())
            {
                return bad(&a);
            }
            value_expected = !FLAGS.contains(&a.as_str());
            continue;
        }
        let device = a.replace("/dev/dri/", "");
        if !value_expected
            || device.starts_with(['/', '.', '~'])
            || device.contains(":/")
            || device.contains("=/")
            || FILES.iter().any(|f| device.contains(f))
        {
            return bad(&a);
        }
        value_expected = false;
    }
    Ok(())
}

/// Anything an address can be checked against (networks or ACL entries incl. host names).
pub trait IpMatch {
    fn matches_ip(&self, ip: IpAddr) -> bool;
}

impl IpMatch for IpNet {
    fn matches_ip(&self, ip: IpAddr) -> bool {
        AclEntry::Net(*self).matches(ip)
    }
}

impl IpMatch for AclEntry {
    fn matches_ip(&self, ip: IpAddr) -> bool {
        self.matches(ip)
    }
}

pub fn ip_in<T: IpMatch>(list: &[T], ip: IpAddr) -> bool {
    list.iter().any(|e| e.matches_ip(ip))
}

/// Parses an access list separated by commas/spaces: networks, single addresses
/// (= /32 or /128) and host names (DDNS, resolved in the background).
pub fn parse_cidrs(s: &str) -> Result<Vec<AclEntry>, String> {
    crate::acl::parse_list(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_acl() {
        let mut s = Settings::default();
        assert!(s.validate().is_ok());
        assert!(ip_in(&s.stream_open_cidrs, "192.168.1.20".parse().unwrap()));
        assert!(ip_in(
            &s.stream_open_cidrs,
            "::ffff:10.1.2.3".parse().unwrap()
        ));
        assert!(!ip_in(&s.stream_open_cidrs, "8.8.8.8".parse().unwrap()));
        let nets = parse_cidrs("1.2.3.4, 10.0.0.0/8").unwrap();
        assert!(ip_in(&nets, "1.2.3.4".parse().unwrap()));
        assert!(parse_cidrs("zly").is_err());
        assert!(parse_cidrs("tv.example.ddns.net").is_ok());
        // missing JSON fields are filled with defaults
        let p: Settings = serde_json::from_str(r#"{"server_name":"x"}"#).unwrap();
        assert_eq!(p.hls_window, 8);
        assert!(!p.xmltv_fill_only && Settings::default().xmltv_fill_only);
    }

    #[test]
    fn ffmpeg_settings_cannot_run_or_open_something_else() {
        for p in [
            "ffmpeg",
            "ffmpeg7",
            "/usr/bin/ffmpeg",
            "/usr/lib/jellyfin-ffmpeg/ffmpeg",
        ] {
            assert!(check_ffmpeg_path(p).is_ok(), "{p}");
        }
        for p in ["", "sh", "/bin/sh", "./ffmpeg", "x/ffmpeg", "/a/../ffmpeg"] {
            assert!(check_ffmpeg_path(p).is_err(), "{p}");
        }
        for a in [
            Settings::default().ffmpeg_h264_args.as_str(),
            "",
            "-vaapi_device /dev/dri/renderD128 -vf format=nv12,hwupload -c:v h264_vaapi -qp 23",
            "-init_hw_device vaapi=va:/dev/dri/renderD128 -c:v h264_vaapi -an",
            "-vf fps=30000/1001,scale=iw/2:-2 -c:v libx264 -bf -1",
        ] {
            assert!(check_ffmpeg_args(a).is_ok(), "{a}");
        }
        for a in [
            "-i /etc/passwd",
            "-c:v copy out.ts",
            "-an out.ts",
            "-c:v copy -y",
            "-map /var/lib/simply-dvb/simply-dvb.db",
            "-vf movie=/etc/passwd",
            "-vf drawtext=textfile=/etc/passwd",
            "-vf subtitles=x.srt",
            "-progress http://evil.example/",
            "-metadata url=http://evil.example/",
            "-filter_script:v x",
        ] {
            assert!(check_ffmpeg_args(a).is_err(), "{a}");
        }
    }
}
