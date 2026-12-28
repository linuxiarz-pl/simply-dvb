//! Scan job started from the panel.

use crate::app::State;
use crate::dvb::scan::{preset, scan_frequency_verified, systems_order, FoundMux, ScanEntry};
use crate::dvb::{self, DeliverySystem, TuneParams};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
pub struct ScanRequest {
    #[serde(default)]
    pub adapter: Option<String>,
    /// "uhf-21-48", "dvbc-eu", ... (see dvb::scan::presets), "known" (saved muxes) or "custom".
    #[serde(default = "default_preset")]
    pub preset: String,
    /// For "custom": frequencies in MHz.
    #[serde(default)]
    pub frequencies_mhz: Vec<f64>,
    #[serde(default = "default_systems")]
    pub systems: Vec<DeliverySystem>,
    #[serde(default = "default_bw")]
    pub bandwidth_mhz: u32,
    /// Append muxes found in the NIT (the broadcaster's network knows its frequencies).
    #[serde(default = "yes")]
    pub follow_nit: bool,
    /// DVB-C: symbol rates to try (kS/s).
    #[serde(default = "default_sr")]
    pub symbol_rates_ksps: Vec<u32>,
    /// DVB-C: modulations to try ("auto", "qam64", "qam128", "qam256").
    #[serde(default = "default_mods")]
    pub modulations: Vec<String>,
}

fn yes() -> bool {
    true
}
fn default_sr() -> Vec<u32> {
    vec![6900, 6875]
}
fn default_mods() -> Vec<String> {
    vec!["auto".into()]
}

/// Tuning parameters to try for a list entry.
pub fn candidates(
    e: &ScanEntry,
    req: &ScanRequest,
    supported: &[DeliverySystem],
) -> Vec<TuneParams> {
    let systems: Vec<DeliverySystem> = match e.delsys {
        Some(DeliverySystem::Dvbc) => vec![DeliverySystem::Dvbc],
        Some(d) => {
            let mut v = vec![d];
            v.extend(
                req.systems
                    .iter()
                    .copied()
                    .filter(|x| *x != d && !x.is_cable()),
            );
            v
        }
        None => req.systems.clone(),
    };
    let systems = systems_order(supported, &systems);
    let mut out = Vec::new();
    for sys in systems {
        if sys.is_cable() {
            let srs: Vec<u32> = match e.symbol_rate {
                Some(sr) => vec![sr],
                None => req.symbol_rates_ksps.iter().map(|k| k * 1000).collect(),
            };
            let mods: Vec<Option<String>> = match &e.modulation {
                Some(m) => vec![Some(m.clone())],
                None => req
                    .modulations
                    .iter()
                    .map(|m| if m == "auto" { None } else { Some(m.clone()) })
                    .collect(),
            };
            for sr in &srs {
                for m in &mods {
                    out.push(TuneParams {
                        delsys: sys,
                        frequency_hz: e.frequency_hz,
                        bandwidth_hz: 8_000_000,
                        plp_id: None,
                        symbol_rate: Some(*sr),
                        modulation: m.clone(),
                    });
                }
            }
        } else {
            out.push(TuneParams {
                delsys: sys,
                frequency_hz: e.frequency_hz,
                bandwidth_hz: e.bandwidth_hz,
                plp_id: e.plp_id,
                ..Default::default()
            });
        }
    }
    out
}

fn default_preset() -> String {
    "pl".into()
}
fn default_systems() -> Vec<DeliverySystem> {
    vec![DeliverySystem::Dvbt2, DeliverySystem::Dvbt]
}
fn default_bw() -> u32 {
    8
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanProgress {
    pub running: bool,
    pub adapter: String,
    pub total: usize,
    pub done: usize,
    pub current: String,
    pub muxes_found: usize,
    pub services_found: usize,
    pub channels_created: usize,
    pub log: Vec<String>,
    pub error: String,
    pub started: i64,
    pub finished: Option<i64>,
    /// Background scan started automatically on an idle adapter.
    pub idle: bool,
}

#[derive(Default)]
pub struct ScanState {
    pub progress: Mutex<ScanProgress>,
    pub cancel: AtomicBool,
}

impl ScanState {
    fn log(&self, msg: String) {
        tracing::info!("scan: {msg}");
        let mut p = self.progress.lock().unwrap();
        p.log.push(msg);
        if p.log.len() > 300 {
            p.log.remove(0);
        }
    }
}

pub async fn start(state: &State, req: ScanRequest) -> Result<()> {
    let idle_running = {
        let p = state.scan.progress.lock().unwrap();
        if p.running && !p.idle {
            bail!("a scan is already running");
        }
        p.running
    };
    if idle_running {
        // a manual scan replaces a background one
        state.tuners.cancel_scans();
        for _ in 0..200 {
            if !state.scan.progress.lock().unwrap().running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let guard = state.tuners.reserve_for_scan(req.adapter.as_deref())?;
    let create = state.settings().scan_create_channels;
    run(state, req, guard, false, create).await
}

/// Stops the running scan (manual or background).
pub fn stop(state: &State) {
    state.scan.cancel.store(true, Ordering::Relaxed);
    state.tuners.cancel_scans();
}

/// Runs a scan on a reserved adapter.
async fn run(
    state: &State,
    req: ScanRequest,
    guard: crate::tuner::ScanGuard,
    idle: bool,
    create: bool,
) -> Result<()> {
    let st = state.clone();
    let handle = tokio::runtime::Handle::current();
    let freqs: Vec<ScanEntry> = match req.preset.as_str() {
        "custom" => req
            .frequencies_mhz
            .iter()
            .map(|f| ScanEntry::terrestrial((f * 1_000_000.0).round() as u64, req.bandwidth_mhz))
            .collect(),
        "known" => st
            .db
            .muxes()
            .await?
            .iter()
            .map(|m| {
                let p = m.params();
                ScanEntry {
                    frequency_hz: p.frequency_hz,
                    bandwidth_hz: p.bandwidth_hz,
                    delsys: Some(p.delsys),
                    symbol_rate: p.symbol_rate,
                    modulation: p.modulation,
                    plp_id: p.plp_id,
                }
            })
            .collect(),
        p => preset(p).ok_or_else(|| anyhow!("unknown frequency list: {p}"))?,
    };
    if freqs.is_empty() {
        bail!("empty frequency list");
    }
    state.scan.cancel.store(false, Ordering::Relaxed);
    *state.scan.progress.lock().unwrap() = ScanProgress {
        running: true,
        adapter: guard.0.info.id.clone(),
        total: freqs.len(),
        started: crate::db::now(),
        idle,
        ..Default::default()
    };
    if idle {
        state.scan.log(format!(
            "background scan of saved muxes on {}",
            guard.0.info.id
        ));
    }
    let settings = state.settings();
    let lock_timeout = Duration::from_millis(settings.scan_lock_timeout_ms as u64);
    tokio::task::spawn_blocking(move || {
        let res = (|| -> Result<()> {
            guard.0.join_thread();
            let mut src = dvb::open(&guard.0.info)?;
            let supported = guard.0.info.delivery_systems.clone();
            let mut queue: std::collections::VecDeque<ScanEntry> = freqs.into_iter().collect();
            let mut seen: std::collections::HashSet<(bool, u64)> =
                queue.iter().map(|e| e.key()).collect();
            let mut done = 0usize;
            let mut previous: Option<FoundMux> = None;
            while let Some(entry) = queue.pop_front() {
                if guard.0.scan_cancel.load(Ordering::Relaxed) {
                    st.scan.cancel.store(true, Ordering::Relaxed);
                }
                if st.scan.cancel.load(Ordering::Relaxed) {
                    st.scan.log(if idle {
                        "background scan stopped – the adapter is needed".into()
                    } else {
                        "cancelled by user".into()
                    });
                    break;
                }
                {
                    let mut p = st.scan.progress.lock().unwrap();
                    p.done = done;
                    p.total = done + queue.len() + 1;
                    p.current = format!("{:.1} MHz", entry.frequency_hz as f64 / 1e6);
                }
                done += 1;
                for params in candidates(&entry, &req, &supported) {
                    if guard.0.scan_cancel.load(Ordering::Relaxed) {
                        st.scan.cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                    match scan_frequency_verified(
                        src.as_mut(),
                        &params,
                        previous.as_ref(),
                        lock_timeout,
                        Duration::from_secs(12),
                        &guard.0.scan_cancel,
                    ) {
                        Ok(Some(found)) => {
                            let names: Vec<String> =
                                found.services.iter().map(|s| s.name.clone()).collect();
                            let sig = found
                                .signal
                                .snr_db
                                .map(|s| format!(", SNR {s:.1} dB"))
                                .unwrap_or_default();
                            st.scan.log(format!(
                                "{}: {} services{} – {}",
                                params.describe(),
                                found.services.len(),
                                sig,
                                names.join(", ")
                            ));
                            if req.follow_nit {
                                for d in &found.discovered {
                                    if seen.insert(d.key()) {
                                        st.scan.log(format!(
                                            "NIT: new mux {:.1} MHz",
                                            d.frequency_hz as f64 / 1e6
                                        ));
                                        queue.push_back(d.clone());
                                    }
                                }
                            }
                            let created = handle.block_on(store_and_create(&st, &found, create))?;
                            let mut p = st.scan.progress.lock().unwrap();
                            p.muxes_found += 1;
                            p.services_found += found.services.len();
                            p.channels_created += created;
                            drop(p);
                            previous = Some(found);
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => st.scan.log(format!("{}: error {e:#}", params.describe())),
                    }
                }
            }
            Ok(())
        })();
        let mut p = st.scan.progress.lock().unwrap();
        p.running = false;
        p.done = p.total;
        p.current.clear();
        p.finished = Some(crate::db::now());
        if let Err(e) = res {
            p.error = format!("{e:#}");
            tracing::warn!("scan: {e:#}");
        }
        drop(guard);
    });
    Ok(())
}

/// Stores a multiplex and creates channels automatically.
pub async fn store_and_create(
    state: &State,
    found: &crate::dvb::scan::FoundMux,
    create: bool,
) -> Result<usize> {
    let (_, services) = state.db.store_scan(found).await?;
    let s = state.settings();
    if !create {
        return Ok(0);
    }
    let existing = state.db.channels().await?;
    let mut used: std::collections::HashSet<i64> = existing.iter().map(|c| c.number).collect();
    let mut created = 0;
    let mut services = services;
    services.sort_by_key(|(_, f)| f.lcn.unwrap_or(9999));
    for (sid, f) in services {
        let ok_kind = f.kind == "tv" || (f.kind == "radio" && s.scan_include_radio);
        if !ok_kind || (f.scrambled && !s.scan_include_scrambled) {
            continue;
        }
        if state.db.channel_for_service(sid).await?.is_some() {
            continue;
        }
        let number = match f.lcn.map(|l| l as i64) {
            Some(l) if l > 0 && !used.contains(&l) => l,
            _ => {
                let base = if f.kind == "radio" { 100 } else { 1 };
                let mut n = base;
                while used.contains(&n) {
                    n += 1;
                }
                n
            }
        };
        used.insert(number);
        let grp = if f.kind == "radio" { "Radio" } else { "TV" };
        state
            .db
            .create_channel(number, &f.name, Some(sid), grp)
            .await?;
        created += 1;
    }
    Ok(created)
}

/// Settings key holding the time of the last background scan.
const IDLE_SCAN_KEY: &str = "idle_scan_last";

/// Background scanning: when an adapter has been idle long enough, rescans the saved
/// muxes (and follows the NIT) so new or changed services show up without a manual scan.
/// The scan stops as soon as the adapter is needed for watching or recording.
pub async fn idle_scan_task(state: State) {
    let mut idle_since: Option<std::time::Instant> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let s = state.settings();
        if s.idle_scan_hours == 0 || state.scan.progress.lock().unwrap().running {
            idle_since = None;
            continue;
        }
        let quiet = state
            .tuners
            .status()
            .iter()
            .all(|t| t.active.is_none() && !t.busy)
            && state.recordings_running.lock().unwrap().is_empty();
        if !quiet {
            idle_since = None;
            continue;
        }
        // wait for a few quiet minutes so zapping or a short pause does not trigger it
        let since = *idle_since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() < Duration::from_secs(s.idle_scan_quiet_minutes as u64 * 60) {
            continue;
        }
        let last: i64 = state
            .db
            .get_setting(IDLE_SCAN_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let now = crate::db::now();
        if now - last < s.idle_scan_hours as i64 * 3600 {
            continue;
        }
        if state.db.muxes().await.map(|m| m.is_empty()).unwrap_or(true) {
            continue;
        }
        let Some(guard) = state.tuners.reserve_for_idle_scan() else {
            continue;
        };
        let _ = state.db.set_setting(IDLE_SCAN_KEY, &now.to_string()).await;
        let req = ScanRequest {
            adapter: Some(guard.0.info.id.clone()),
            preset: "known".into(),
            frequencies_mhz: Vec::new(),
            systems: default_systems(),
            bandwidth_mhz: 8,
            follow_nit: s.idle_scan_follow_nit,
            symbol_rates_ksps: default_sr(),
            modulations: default_mods(),
        };
        if let Err(e) = run(&state, req, guard, true, s.idle_scan_create_channels).await {
            tracing::warn!("background scan: {e:#}");
        }
        idle_since = None;
    }
}

/// Time of the last background scan (unix seconds), if any.
pub async fn last_idle_scan(state: &State) -> Option<i64> {
    state
        .db
        .get_setting(IDLE_SCAN_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_candidates() {
        let req: ScanRequest = serde_json::from_str(r#"{"preset":"custom","systems":["dvbt2","dvbt","dvbc"],"modulations":["qam256","qam64"]}"#).unwrap();
        let all = [
            DeliverySystem::Dvbt,
            DeliverySystem::Dvbt2,
            DeliverySystem::Dvbc,
        ];
        // terrestrial entry: T2, T, then C (2 SR × 2 modulations)
        let c = candidates(&ScanEntry::terrestrial(538_000_000, 8), &req, &all);
        assert_eq!(c.len(), 2 + 4);
        assert_eq!(c[0].delsys, DeliverySystem::Dvbt2);
        assert_eq!(c[2].symbol_rate, Some(6_900_000));
        assert_eq!(c[2].modulation.as_deref(), Some("qam256"));
        // cable entry from the NIT: exact parameters
        let mut e = ScanEntry::cable(330_000_000);
        e.symbol_rate = Some(6_875_000);
        e.modulation = Some("qam64".into());
        let c = candidates(&e, &req, &all);
        assert_eq!(c.len(), 1);
        assert!(c[0].describe().starts_with("DVB-C 330.0 MHz"));
        // tuner without DVB-C
        let c = candidates(
            &ScanEntry::cable(330_000_000),
            &req,
            &[DeliverySystem::Dvbt2],
        );
        assert!(c.is_empty());
    }
}
