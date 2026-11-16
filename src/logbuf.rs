//! In-memory log buffer for the panel's "Logs" page.
//!
//! A `tracing` layer keeps the last few thousand events in a ring buffer, each tagged with
//! a category derived from its target (module path or an explicit `target:`), so the panel
//! can show application, tuner, streaming, access, EPG and recording logs separately.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Entries kept in memory.
pub const KEEP: usize = 4000;

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    /// Monotonic sequence number (clients fetch entries newer than the last one they saw).
    pub seq: u64,
    /// Unix time with milliseconds.
    pub t_ms: i64,
    pub level: &'static str,
    pub category: &'static str,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
pub struct LogBuffer {
    entries: Mutex<VecDeque<Entry>>,
    seq: AtomicU64,
}

static GLOBAL: OnceLock<LogBuffer> = OnceLock::new();

/// The process-wide buffer (installed by [`layer`]).
pub fn global() -> &'static LogBuffer {
    GLOBAL.get_or_init(LogBuffer::default)
}

/// Category names in display order with a short description.
pub const CATEGORIES: &[(&str, &str)] = &[
    ("app", "Application: start-up, settings, panel, API"),
    (
        "tuner",
        "Tuners and devices: adapters, tuning, lock, scanning",
    ),
    (
        "stream",
        "Streaming: HLS, MPEG-TS, HTSP, transcoding, clients",
    ),
    (
        "access",
        "Access: logins, tokens, allowed and denied requests",
    ),
    ("epg", "EPG: over-the-air grabbing, XMLTV imports"),
    (
        "recorder",
        "Recording: schedule, running recordings, cleanup",
    ),
    ("system", "System: HTTP server, libraries"),
];

/// Maps a tracing target to a category.
pub fn category(target: &str) -> &'static str {
    let t = target.strip_prefix("simply_dvb::").unwrap_or(target);
    let head = t.split("::").next().unwrap_or(t);
    match head {
        "access" | "auth" => "access",
        "dvb" | "tuner" | "scanjob" | "scan" => "tuner",
        "hls" | "pipeline" | "htsp" | "clients" | "stream" => "stream",
        "epg" | "icons" => "epg",
        "recorder" => "recorder",
        "simply_dvb" | "app" | "web" | "settings" | "db" | "main" | "stats" => "app",
        _ if target.starts_with("simply_dvb") => "app",
        _ => "system",
    }
}

impl LogBuffer {
    pub fn push(&self, level: Level, target: &str, message: String) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let e = Entry {
            seq,
            t_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            level: match level {
                Level::ERROR => "error",
                Level::WARN => "warn",
                Level::INFO => "info",
                Level::DEBUG => "debug",
                Level::TRACE => "trace",
            },
            category: category(target),
            target: target.to_string(),
            message,
        };
        let mut g = self.entries.lock().unwrap();
        g.push_back(e);
        while g.len() > KEEP {
            g.pop_front();
        }
    }

    /// Entries after `since` (0 = all), optionally filtered; newest last, at most `limit`.
    pub fn query(
        &self,
        since: u64,
        category: Option<&str>,
        min_level: Option<&str>,
        text: Option<&str>,
        limit: usize,
    ) -> Vec<Entry> {
        let rank = |l: &str| match l {
            "error" => 4,
            "warn" => 3,
            "info" => 2,
            "debug" => 1,
            _ => 0,
        };
        let min = min_level.map(rank).unwrap_or(0);
        let text = text.map(|t| t.to_lowercase()).filter(|t| !t.is_empty());
        let g = self.entries.lock().unwrap();
        let mut out: Vec<Entry> = g
            .iter()
            .rev()
            .filter(|e| e.seq > since)
            .filter(|e| category.is_none_or(|c| c == e.category))
            .filter(|e| rank(e.level) >= min)
            .filter(|e| {
                text.as_ref().is_none_or(|t| {
                    e.message.to_lowercase().contains(t) || e.target.contains(t.as_str())
                })
            })
            .take(limit)
            .cloned()
            .collect();
        out.reverse();
        out
    }

    /// Number of entries per category and the latest sequence number.
    pub fn summary(&self) -> (Vec<(&'static str, usize, usize)>, u64) {
        let g = self.entries.lock().unwrap();
        let counts = CATEGORIES
            .iter()
            .map(|(c, _)| {
                let all = g.iter().filter(|e| e.category == *c).count();
                let bad = g
                    .iter()
                    .filter(|e| e.category == *c && (e.level == "warn" || e.level == "error"))
                    .count();
                (*c, all, bad)
            })
            .collect();
        (counts, self.seq.load(Ordering::Relaxed))
    }

    /// Plain-text dump (for the download button).
    pub fn dump(&self) -> String {
        let g = self.entries.lock().unwrap();
        let mut s = String::with_capacity(g.len() * 100);
        for e in g.iter() {
            let t = chrono::DateTime::from_timestamp_millis(e.t_ms)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S%.3f")
                        .to_string()
                })
                .unwrap_or_default();
            s.push_str(&format!(
                "{t} {:5} [{}] {}: {}\n",
                e.level.to_uppercase(),
                e.category,
                e.target,
                e.message
            ));
        }
        s
    }
}

struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

/// The tracing layer feeding the buffer.
pub struct BufferLayer;

impl<S: Subscriber> Layer<S> for BufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut v = MessageVisitor {
            message: String::new(),
            fields: Vec::new(),
        };
        event.record(&mut v);
        let mut msg = v.message;
        if !v.fields.is_empty() {
            if !msg.is_empty() {
                msg.push(' ');
            }
            msg.push_str(&v.fields.join(" "));
        }
        global().push(*event.metadata().level(), event.metadata().target(), msg);
    }
}

/// Creates the layer (call once when installing the subscriber).
pub fn layer() -> BufferLayer {
    BufferLayer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_and_query() {
        assert_eq!(category("simply_dvb::tuner"), "tuner");
        assert_eq!(category("simply_dvb::dvb::linux"), "tuner");
        assert_eq!(category("access"), "access");
        assert_eq!(category("simply_dvb::htsp"), "stream");
        assert_eq!(category("hyper_util::client"), "system");
        assert_eq!(category("simply_dvb"), "app");
        let b = LogBuffer::default();
        b.push(Level::INFO, "simply_dvb::epg", "import done".into());
        b.push(Level::WARN, "simply_dvb::tuner", "no lock".into());
        b.push(Level::INFO, "access", "signed in admin".into());
        assert_eq!(b.query(0, None, None, None, 100).len(), 3);
        assert_eq!(b.query(0, Some("tuner"), None, None, 100).len(), 1);
        assert_eq!(b.query(0, None, Some("warn"), None, 100).len(), 1);
        assert_eq!(b.query(0, None, None, Some("ADMIN"), 100).len(), 1);
        assert_eq!(b.query(2, None, None, None, 100).len(), 1);
        let (counts, last) = b.summary();
        assert_eq!(last, 3);
        assert_eq!(counts.iter().find(|c| c.0 == "tuner").unwrap().2, 1);
        assert!(b.dump().contains("[access]"));
    }
}
