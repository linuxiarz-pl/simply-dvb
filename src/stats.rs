//! Live statistics for the overview charts: a sampler task stores a short history
//! (ring buffer) of system, streaming and per-tuner metrics.

use crate::app::State;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

/// Sampling interval in seconds.
pub const INTERVAL: u64 = 2;
/// Number of samples kept (15 minutes).
pub const KEEP: usize = 450;

#[derive(Debug, Clone, Serialize, Default)]
pub struct Sample {
    pub t: i64,
    /// System CPU usage (all cores), percent.
    pub cpu: Option<f64>,
    /// CPU used by this process, percent of one core.
    pub proc_cpu: Option<f64>,
    /// Used memory, percent of total.
    pub mem: Option<f64>,
    /// Resident memory of this process, bytes.
    pub rss: Option<u64>,
    /// Highest thermal zone temperature, °C.
    pub temp: Option<f64>,
    /// System load averages over 1, 5 and 15 minutes.
    pub load1: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    /// Bytes/s sent to stream clients (TS + HLS).
    pub out_bps: f64,
    /// Bytes/s written by recordings.
    pub rec_bps: f64,
    /// Bytes/s sent per protocol (only this application's traffic).
    pub out_ts_bps: f64,
    pub out_hls_bps: f64,
    pub out_htsp_bps: f64,
    /// Bytes/s received from all tuned multiplexes.
    pub tuner_in_bps: f64,
    pub clients: usize,
    pub hls_sessions: usize,
    pub tuners_active: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TunerSample {
    pub t: i64,
    pub bitrate: u64,
    pub strength: Option<f64>,
    pub strength_dbm: Option<f64>,
    pub snr: Option<f64>,
    /// Uncorrected blocks since the previous sample.
    pub unc: Option<u64>,
    /// Bit error rate (after inner FEC), when the driver reports it.
    pub ber: Option<f64>,
    /// Continuity errors / transport-error packets since the previous sample.
    pub cc: u64,
    pub tei: u64,
    pub clients: usize,
    pub locked: bool,
}

#[derive(Default)]
pub struct Stats {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    samples: VecDeque<Sample>,
    tuners: HashMap<String, VecDeque<TunerSample>>,
}

#[derive(Serialize)]
pub struct History {
    pub interval: u64,
    pub samples: Vec<Sample>,
    pub tuners: HashMap<String, Vec<TunerSample>>,
}

impl Stats {
    /// Samples newer than `since` (unix seconds); everything when `since` is 0.
    pub fn history(&self, since: i64) -> History {
        let g = self.inner.lock().unwrap();
        History {
            interval: INTERVAL,
            samples: g.samples.iter().filter(|s| s.t > since).cloned().collect(),
            tuners: g
                .tuners
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.iter().filter(|s| s.t > since).cloned().collect(),
                    )
                })
                .collect(),
        }
    }

    /// The newest system sample (CPU, memory, temperature …), if the sampler has run.
    pub fn latest(&self) -> Option<Sample> {
        self.inner.lock().unwrap().samples.back().cloned()
    }

    fn push(&self, s: Sample, tuners: Vec<(String, TunerSample)>) {
        let mut g = self.inner.lock().unwrap();
        g.samples.push_back(s);
        while g.samples.len() > KEEP {
            g.samples.pop_front();
        }
        for (id, ts) in tuners {
            let q = g.tuners.entry(id).or_default();
            q.push_back(ts);
            while q.len() > KEEP {
                q.pop_front();
            }
        }
    }
}

/// System metrics through the `sysinfo` crate (portable, no hand-parsed /proc files).
struct SysProbe {
    sys: sysinfo::System,
    comps: sysinfo::Components,
    pid: Option<sysinfo::Pid>,
}

impl SysProbe {
    fn new() -> Self {
        let mut p = SysProbe {
            sys: sysinfo::System::new(),
            comps: sysinfo::Components::new_with_refreshed_list(),
            pid: sysinfo::get_current_pid().ok(),
        };
        // first refresh = baseline for the CPU/network deltas
        p.refresh();
        p
    }

    fn refresh(&mut self) {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        if let Some(pid) = self.pid {
            self.sys.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                false,
                ProcessRefreshKind::nothing().with_cpu().with_memory(),
            );
        }
        self.comps.refresh(false);
    }

    /// Whole-system CPU use (%).
    fn cpu(&self) -> Option<f64> {
        Some(self.sys.global_cpu_usage() as f64).filter(|v| v.is_finite())
    }

    /// CPU use of this process (% of one core).
    fn proc_cpu(&self) -> Option<f64> {
        self.pid
            .and_then(|p| self.sys.process(p))
            .map(|p| p.cpu_usage() as f64)
    }

    fn rss(&self) -> Option<u64> {
        self.pid
            .and_then(|p| self.sys.process(p))
            .map(|p| p.memory())
    }

    fn mem_used_pct(&self) -> Option<f64> {
        let total = self.sys.total_memory() as f64;
        let avail = self.sys.available_memory() as f64;
        (total > 0.0).then_some((total - avail) * 100.0 / total)
    }

    /// Hottest sensor (°C).
    fn temperature(&self) -> Option<f64> {
        self.comps
            .iter()
            .filter_map(|c| c.temperature())
            .map(|t| t as f64)
            .filter(|c| (0.0..150.0).contains(c))
            .fold(None, |best: Option<f64>, c| {
                Some(best.map_or(c, |b| b.max(c)))
            })
    }
}

/// System load averages over 1, 5 and 15 minutes (None where unavailable).
pub fn load_average() -> Option<[f64; 3]> {
    let l = sysinfo::System::load_average();
    (cfg!(target_os = "linux") || l.one > 0.0 || l.five > 0.0 || l.fifteen > 0.0)
        .then_some([l.one, l.five, l.fifteen])
}

/// Sampler loop (runs for the lifetime of the server).
pub async fn sampler_task(state: State) {
    let mut probe = SysProbe::new();
    let (mut prev_out, mut prev_rec) = state.clients.totals();
    let mut prev_proto = state.clients.by_protocol();
    let mut prev_unc: HashMap<String, u64> = HashMap::new();
    let mut prev_err: HashMap<String, (u64, u64)> = HashMap::new();
    let mut proto_win: [VecDeque<f64>; 3] = Default::default();
    let mut prev_t = std::time::Instant::now();
    // HLS clients fetch whole segments, so raw per-interval throughput is spiky: average 3 intervals
    let mut out_win: VecDeque<f64> = VecDeque::new();
    let mut rec_win: VecDeque<f64> = VecDeque::new();
    let smooth = |w: &mut VecDeque<f64>, v: f64| {
        w.push_back(v);
        if w.len() > 3 {
            w.pop_front();
        }
        w.iter().sum::<f64>() / w.len() as f64
    };
    loop {
        tokio::time::sleep(Duration::from_secs(INTERVAL)).await;
        let dt = prev_t.elapsed().as_secs_f64().max(0.001);
        prev_t = std::time::Instant::now();

        let began = std::time::Instant::now();
        probe.refresh();
        let took = began.elapsed().as_millis();
        if took > 200 {
            tracing::warn!("reading system metrics took {took} ms");
        }
        let proto = state.clients.by_protocol();
        let out_ts_bps = smooth(
            &mut proto_win[0],
            proto.0.saturating_sub(prev_proto.0) as f64 / dt,
        );
        let out_hls_bps = smooth(
            &mut proto_win[1],
            proto.1.saturating_sub(prev_proto.1) as f64 / dt,
        );
        let out_htsp_bps = smooth(
            &mut proto_win[2],
            proto.2.saturating_sub(prev_proto.2) as f64 / dt,
        );
        prev_proto = proto;
        let (out, rec) = state.clients.totals();
        let out_bps = smooth(&mut out_win, out.saturating_sub(prev_out) as f64 / dt);
        let rec_bps = smooth(&mut rec_win, rec.saturating_sub(prev_rec) as f64 / dt);
        prev_out = out;
        prev_rec = rec;

        let t = crate::db::now();
        let tuner_status = state.tuners.status();
        let mut tuners = Vec::new();
        let mut active = 0;
        for s in &tuner_status {
            let ts = match &s.active {
                Some(a) => {
                    active += 1;
                    let unc = a.signal.uncorrected.map(|u| {
                        let d = prev_unc
                            .get(&s.id)
                            .map(|p| u.saturating_sub(*p))
                            .unwrap_or(0);
                        prev_unc.insert(s.id.clone(), u);
                        d
                    });
                    let (cc, tei) = {
                        let p = prev_err
                            .get(&s.id)
                            .copied()
                            .unwrap_or((a.ts.cc_errors, a.ts.tei_errors));
                        prev_err.insert(s.id.clone(), (a.ts.cc_errors, a.ts.tei_errors));
                        (
                            a.ts.cc_errors.saturating_sub(p.0),
                            a.ts.tei_errors.saturating_sub(p.1),
                        )
                    };
                    TunerSample {
                        t,
                        bitrate: a.bitrate_bps,
                        ber: a.signal.ber,
                        cc,
                        tei,
                        strength: a.signal.strength_pct,
                        strength_dbm: a.signal.strength_dbm,
                        snr: a.signal.snr_db,
                        unc,
                        clients: a.subscribers,
                        locked: a.state == "locked",
                    }
                }
                None => {
                    prev_unc.remove(&s.id);
                    prev_err.remove(&s.id);
                    TunerSample {
                        t,
                        ..Default::default()
                    }
                }
            };
            tuners.push((s.id.clone(), ts));
        }
        let load = load_average();
        let sample = Sample {
            t,
            cpu: probe.cpu(),
            proc_cpu: probe.proc_cpu(),
            mem: probe.mem_used_pct(),
            rss: probe.rss(),
            temp: probe.temperature(),
            load1: load.map(|l| l[0]),
            load5: load.map(|l| l[1]),
            load15: load.map(|l| l[2]),
            out_bps,
            rec_bps,
            out_ts_bps,
            out_hls_bps,
            out_htsp_bps,
            tuner_in_bps: tuner_status
                .iter()
                .filter_map(|s| s.active.as_ref())
                .map(|a| a.bitrate_bps as f64 / 8.0)
                .sum(),
            clients: state
                .clients
                .list()
                .iter()
                .filter(|c| c.kind != "recording")
                .count(),
            hls_sessions: state
                .hls
                .list()
                .iter()
                .filter(|s| !s.done.load(std::sync::atomic::Ordering::Relaxed))
                .count(),
            tuners_active: active,
        };
        state.stats.push(sample, tuners);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_load_averages() {
        let stats = Stats::default();
        stats.push(
            Sample {
                t: 1,
                load1: Some(0.0),
                load5: Some(0.75),
                load15: Some(1.25),
                ..Default::default()
            },
            vec![],
        );
        stats.push(
            Sample {
                t: 2,
                ..Default::default()
            },
            vec![],
        );
        let history = serde_json::to_value(stats.history(0)).unwrap();
        let samples = history["samples"].as_array().unwrap();
        assert_eq!(samples[0]["load1"], serde_json::json!(0.0));
        assert_eq!(samples[0]["load5"], serde_json::json!(0.75));
        assert_eq!(samples[0]["load15"], serde_json::json!(1.25));
        for key in ["load1", "load5", "load15"] {
            assert!(samples[1][key].is_null());
        }
    }

    #[test]
    fn history_window_and_since() {
        let s = Stats::default();
        for t in 1..=(KEEP as i64 + 10) {
            s.push(
                Sample {
                    t,
                    ..Default::default()
                },
                vec![(
                    "a0".into(),
                    TunerSample {
                        t,
                        ..Default::default()
                    },
                )],
            );
        }
        let h = s.history(0);
        assert_eq!(h.samples.len(), KEEP);
        assert_eq!(h.tuners["a0"].len(), KEEP);
        let h = s.history(KEEP as i64 + 8);
        assert_eq!(h.samples.len(), 2);
        // system metrics come from sysinfo (the sampler tolerates their absence)
        let p = SysProbe::new();
        assert!(p.cpu().is_some());
        assert!(p.mem_used_pct().is_some_and(|m| (0.0..=100.0).contains(&m)));
        assert!(p.rss().is_some_and(|r| r > 0));
    }
}
