//! Tuner manager: adapter allocation, sharing a multiplex between many clients,
//! preempting background jobs (EPG) and collecting EIT.

use crate::db::Mux;
use crate::dvb::{self, AdapterInfo, SignalStatus, TuneParams};
use crate::ts::packet::Aligner;
use crate::ts::si::{EpgItem, SiCollector};
use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Background,
    Normal,
    Recording,
}

#[derive(Debug, Clone, PartialEq)]
enum TuneState {
    Tuning,
    Locked,
    Failed(String),
}

pub struct Active {
    pub mux_id: i64,
    pub params: TuneParams,
    tx: broadcast::Sender<Bytes>,
    stop: AtomicBool,
    subs: Mutex<HashMap<u64, Priority>>,
    idle_since: Mutex<Option<Instant>>,
    signal: Mutex<SignalStatus>,
    bitrate: AtomicU64,
    started: Instant,
    state: watch::Receiver<TuneState>,
}

impl Active {
    fn max_priority(&self) -> Option<Priority> {
        self.subs.lock().unwrap().values().copied().max()
    }
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

pub struct Slot {
    pub info: AdapterInfo,
    pub enabled: AtomicBool,
    pub priority: AtomicU64,
    active: Mutex<Option<Arc<Active>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    last_error: Mutex<String>,
    /// Adapter taken by a scan.
    pub busy: AtomicBool,
    /// The scan holding this adapter is a background (idle) scan that may be preempted.
    pub idle_scan: AtomicBool,
    /// Asks the scan holding this adapter to stop.
    pub scan_cancel: AtomicBool,
}

impl Slot {
    /// Waits for the reader thread to finish (device released). Blocking call.
    pub fn join_thread(&self) {
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

/// Adapter reservation for the duration of a scan.
pub struct ScanGuard(pub Arc<Slot>);

impl Drop for ScanGuard {
    fn drop(&mut self) {
        self.0.idle_scan.store(false, Ordering::Relaxed);
        self.0.scan_cancel.store(false, Ordering::Relaxed);
        self.0.busy.store(false, Ordering::Relaxed);
    }
}

/// Subscription to a multiplex stream. Dropping it decrements the client count.
pub struct Subscription {
    pub active: Arc<Active>,
    id: u64,
    rx: broadcast::Receiver<Bytes>,
    pub adapter: String,
    lagged: u64,
}

impl Subscription {
    /// Next chunk of TS data; `None` when the tuner has been stopped.
    pub async fn recv(&mut self) -> Option<Bytes> {
        loop {
            if self.active.is_stopped() {
                return None;
            }
            match tokio::time::timeout(Duration::from_secs(1), self.rx.recv()).await {
                Ok(Ok(b)) => return Some(b),
                Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                    self.lagged += n;
                    tracing::debug!("client is lagging, skipped {n} chunks");
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => return None,
                Err(_) => {}
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut subs = self.active.subs.lock().unwrap();
        subs.remove(&self.id);
        if subs.is_empty() {
            *self.active.idle_since.lock().unwrap() = Some(Instant::now());
        }
    }
}

#[derive(Serialize)]
pub struct SlotStatus {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub delivery_systems: Vec<String>,
    pub enabled: bool,
    pub busy: bool,
    pub priority: u64,
    pub last_error: String,
    pub active: Option<ActiveStatus>,
}

#[derive(Serialize)]
pub struct ActiveStatus {
    pub mux_id: i64,
    pub tuning: String,
    pub state: String,
    pub subscribers: usize,
    pub top_priority: Option<Priority>,
    pub signal: SignalStatus,
    pub bitrate_bps: u64,
    pub uptime_secs: u64,
}

/// Channel for PMTs seen while streaming: (mux id, PMTs).
pub type PmtSender = mpsc::UnboundedSender<(i64, Vec<crate::ts::tables::Pmt>)>;

pub struct TunerManager {
    slots: Mutex<Vec<Arc<Slot>>>,
    next_id: AtomicU64,
    epg_tx: mpsc::UnboundedSender<(i64, Vec<EpgItem>)>,
    pub epg_enabled: AtomicBool,
    pub linger: Mutex<Duration>,
    /// Receives the PMTs seen while streaming (mux id, PMTs) so service stream
    /// lists stay current even when a scan timed out before a PMT arrived.
    pub pmt_tx: Mutex<Option<PmtSender>>,
}

impl TunerManager {
    pub fn new(epg_tx: mpsc::UnboundedSender<(i64, Vec<EpgItem>)>) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            epg_tx,
            epg_enabled: AtomicBool::new(true),
            linger: Mutex::new(Duration::from_secs(8)),
            pmt_tx: Mutex::new(None),
        })
    }

    /// Sets the adapter list (keeping active streams of existing ones).
    pub fn set_adapters(&self, adapters: Vec<(AdapterInfo, bool, i64)>) {
        let mut slots = self.slots.lock().unwrap();
        let mut new = Vec::new();
        for (info, enabled, prio) in adapters {
            if let Some(existing) = slots.iter().find(|s| s.info.id == info.id) {
                existing.enabled.store(enabled, Ordering::Relaxed);
                existing
                    .priority
                    .store(prio.max(0) as u64, Ordering::Relaxed);
                new.push(existing.clone());
            } else {
                new.push(Arc::new(Slot {
                    info,
                    enabled: AtomicBool::new(enabled),
                    priority: AtomicU64::new(prio.max(0) as u64),
                    active: Mutex::new(None),
                    thread: Mutex::new(None),
                    last_error: Mutex::new(String::new()),
                    busy: AtomicBool::new(false),
                    idle_scan: AtomicBool::new(false),
                    scan_cancel: AtomicBool::new(false),
                }));
            }
        }
        *slots = new;
    }

    pub fn adapters(&self) -> Vec<AdapterInfo> {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.info.clone())
            .collect()
    }

    pub fn status(&self) -> Vec<SlotStatus> {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .map(|s| {
                let active = s.active.lock().unwrap().as_ref().map(|a| {
                    let subscribers = a.subs.lock().unwrap().len();
                    let top_priority = a.max_priority();
                    let signal = a.signal.lock().unwrap().clone();
                    ActiveStatus {
                        mux_id: a.mux_id,
                        tuning: a.params.describe(),
                        state: match &*a.state.borrow() {
                            TuneState::Tuning => "tuning".into(),
                            TuneState::Locked => "locked".into(),
                            TuneState::Failed(e) => format!("failed: {e}"),
                        },
                        subscribers,
                        top_priority,
                        signal,
                        bitrate_bps: a.bitrate.load(Ordering::Relaxed),
                        uptime_secs: a.started.elapsed().as_secs(),
                    }
                });
                SlotStatus {
                    id: s.info.id.clone(),
                    name: s.info.name.clone(),
                    kind: s.info.kind.clone(),
                    path: s.info.path.clone(),
                    delivery_systems: s
                        .info
                        .delivery_systems
                        .iter()
                        .map(|d| d.label().to_string())
                        .collect(),
                    enabled: s.enabled.load(Ordering::Relaxed),
                    busy: s.busy.load(Ordering::Relaxed),
                    priority: s.priority.load(Ordering::Relaxed),
                    last_error: s.last_error.lock().unwrap().clone(),
                    active,
                }
            })
            .collect()
    }

    /// Whether the multiplex is currently tuned.
    pub fn is_tuned(&self, mux_id: i64) -> bool {
        self.slots.lock().unwrap().iter().any(|s| {
            s.active
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|a| a.mux_id == mux_id && !a.is_stopped())
        })
    }

    /// Whether there is a free adapter (without an active stream).
    pub fn has_free_adapter(&self) -> bool {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.enabled.load(Ordering::Relaxed) && s.active.lock().unwrap().is_none())
    }

    /// Exclusive adapter access (e.g. scanning): stops it and returns the slot.
    pub fn reserve_for_scan(&self, adapter_id: Option<&str>) -> Result<ScanGuard> {
        self.reserve(adapter_id, false)
    }

    /// Reserves a completely idle adapter (no stream at all) for a background scan.
    pub fn reserve_for_idle_scan(&self) -> Option<ScanGuard> {
        let slots = self.slots.lock().unwrap();
        let slot = slots.iter().find(|s| {
            s.enabled.load(Ordering::Relaxed)
                && !s.busy.load(Ordering::Relaxed)
                && s.active.lock().unwrap().is_none()
        })?;
        slot.scan_cancel.store(false, Ordering::Relaxed);
        slot.idle_scan.store(true, Ordering::Relaxed);
        slot.busy.store(true, Ordering::Relaxed);
        Some(ScanGuard(slot.clone()))
    }

    /// Asks every running scan to stop.
    pub fn cancel_scans(&self) {
        for s in self.slots.lock().unwrap().iter() {
            if s.busy.load(Ordering::Relaxed) {
                s.scan_cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Stops background scans on adapters able to tune `delsys`; returns true if any was asked to stop.
    fn preempt_idle_scans(&self, delsys: dvb::DeliverySystem) -> bool {
        let mut any = false;
        for s in self.slots.lock().unwrap().iter() {
            if s.busy.load(Ordering::Relaxed)
                && s.idle_scan.load(Ordering::Relaxed)
                && s.info.delivery_systems.contains(&delsys)
            {
                s.scan_cancel.store(true, Ordering::Relaxed);
                any = true;
            }
        }
        any
    }

    fn reserve(&self, adapter_id: Option<&str>, _idle: bool) -> Result<ScanGuard> {
        let slots = self.slots.lock().unwrap();
        let mut cands: Vec<&Arc<Slot>> = slots
            .iter()
            .filter(|s| {
                s.enabled.load(Ordering::Relaxed)
                    && !s.busy.load(Ordering::Relaxed)
                    && adapter_id.is_none_or(|id| id == s.info.id)
            })
            .collect();
        cands.sort_by_key(|s| {
            let a = s.active.lock().unwrap();
            match &*a {
                None => 0,
                Some(x) if x.subs.lock().unwrap().is_empty() => 1,
                Some(x) if x.max_priority() == Some(Priority::Background) => 2,
                _ => 3,
            }
        });
        let slot = cands
            .first()
            .ok_or_else(|| anyhow!("no adapter available"))?;
        {
            let mut a = slot.active.lock().unwrap();
            if let Some(x) = a.as_ref() {
                if x.max_priority() > Some(Priority::Background) {
                    bail!("adapter {} is busy (watching/recording)", slot.info.id);
                }
                x.stop.store(true, Ordering::Relaxed);
            }
            *a = None;
        }
        slot.scan_cancel.store(false, Ordering::Relaxed);
        slot.idle_scan.store(false, Ordering::Relaxed);
        slot.busy.store(true, Ordering::Relaxed);
        Ok(ScanGuard((*slot).clone()))
    }

    /// Joins a multiplex (sharing) or tunes a free adapter.
    pub async fn subscribe(self: &Arc<Self>, mux: &Mux, prio: Priority) -> Result<Subscription> {
        let params = mux.params();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // A background scan gives way to anything a user (or a recording) asked for.
        if prio > Priority::Background
            && !self.has_slot_for(&params)
            && self.preempt_idle_scans(params.delsys)
        {
            for _ in 0..150 {
                if self.has_slot_for(&params) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let (active, slot_id) = {
            let slots = self.slots.lock().unwrap();
            // 1. already tuned
            let mut found = None;
            for s in slots.iter() {
                let a = s.active.lock().unwrap();
                if let Some(x) = a.as_ref() {
                    if x.mux_id == mux.id
                        && x.params == params
                        && !x.is_stopped()
                        && !matches!(&*x.state.borrow(), TuneState::Failed(_))
                    {
                        x.subs.lock().unwrap().insert(id, prio);
                        *x.idle_since.lock().unwrap() = None;
                        found = Some((x.clone(), s.info.id.clone()));
                        break;
                    }
                }
            }
            match found {
                Some(f) => f,
                None => {
                    let slot = self.pick_slot(&slots, &params, prio)?;
                    let active = self.start(&slot, mux.id, params.clone());
                    active.subs.lock().unwrap().insert(id, prio);
                    (active, slot.info.id.clone())
                }
            }
        };
        let rx = active.tx.subscribe();
        let sub = Subscription {
            active: active.clone(),
            id,
            rx,
            adapter: slot_id,
            lagged: 0,
        };
        let mut state = active.state.clone();
        let res = tokio::time::timeout(
            Duration::from_secs(15),
            state.wait_for(|s| *s != TuneState::Tuning),
        )
        .await;
        match res {
            Ok(Ok(s)) => match &*s {
                TuneState::Locked => Ok(sub),
                TuneState::Failed(e) => Err(anyhow!("{e}")),
                TuneState::Tuning => unreachable!(),
            },
            _ => Err(anyhow!("tuning timed out")),
        }
    }

    /// Whether some adapter could take `params` right now without preempting a scan.
    fn has_slot_for(&self, params: &TuneParams) -> bool {
        self.slots.lock().unwrap().iter().any(|s| {
            s.enabled.load(Ordering::Relaxed)
                && !s.busy.load(Ordering::Relaxed)
                && s.info.delivery_systems.contains(&params.delsys)
        })
    }

    fn pick_slot(
        &self,
        slots: &[Arc<Slot>],
        params: &TuneParams,
        prio: Priority,
    ) -> Result<Arc<Slot>> {
        let mut cands: Vec<(u8, u64, Arc<Slot>)> = Vec::new();
        for s in slots {
            if !s.enabled.load(Ordering::Relaxed)
                || s.busy.load(Ordering::Relaxed)
                || !s.info.delivery_systems.contains(&params.delsys)
            {
                continue;
            }
            let a = s.active.lock().unwrap();
            let rank = match &*a {
                None => 0,
                Some(x) if x.is_stopped() => 0,
                Some(x) if x.subs.lock().unwrap().is_empty() => 1,
                Some(x) if matches!(&*x.state.borrow(), TuneState::Failed(_)) => 1,
                Some(x)
                    if x.max_priority()
                        .is_some_and(|p| p < prio && p == Priority::Background) =>
                {
                    2
                }
                _ => continue,
            };
            cands.push((
                rank,
                u64::MAX - s.priority.load(Ordering::Relaxed),
                s.clone(),
            ));
        }
        cands.sort_by_key(|(r, p, _)| (*r, *p));
        let Some((_, _, slot)) = cands.into_iter().next() else {
            if slots.is_empty() {
                bail!("no DVB adapters configured");
            }
            bail!("no free tuner for {}", params.describe());
        };
        if let Some(old) = slot.active.lock().unwrap().take() {
            old.stop.store(true, Ordering::Relaxed);
        }
        Ok(slot)
    }

    fn start(self: &Arc<Self>, slot: &Arc<Slot>, mux_id: i64, params: TuneParams) -> Arc<Active> {
        let (tx, _) = broadcast::channel::<Bytes>(2048);
        let (state_tx, state_rx) = watch::channel(TuneState::Tuning);
        let active = Arc::new(Active {
            mux_id,
            params: params.clone(),
            tx,
            stop: AtomicBool::new(false),
            subs: Mutex::new(HashMap::new()),
            idle_since: Mutex::new(None),
            signal: Mutex::new(SignalStatus::default()),
            bitrate: AtomicU64::new(0),
            started: Instant::now(),
            state: state_rx,
        });
        *slot.active.lock().unwrap() = Some(active.clone());
        let prev = slot.thread.lock().unwrap().take();
        let info = slot.info.clone();
        let a = active.clone();
        let epg_tx = self.epg_tx.clone();
        let collect_eit = self.epg_enabled.load(Ordering::Relaxed);
        let pmt_tx = self.pmt_tx.lock().unwrap().clone();
        let slot2 = slot.clone();
        let handle = std::thread::Builder::new()
            .name(format!("dvb-{}", info.id))
            .spawn(move || {
                if let Some(p) = prev {
                    let _ = p.join();
                }
                let r = reader_thread(&info, &a, &state_tx, epg_tx, pmt_tx, collect_eit);
                if let Err(e) = r {
                    let msg = format!("{e:#}");
                    tracing::warn!("{}: {}", info.id, msg);
                    *slot2.last_error.lock().unwrap() = msg.clone();
                    let _ = state_tx.send(TuneState::Failed(msg));
                    a.stop.store(true, Ordering::Relaxed);
                    let mut cur = slot2.active.lock().unwrap();
                    if cur.as_ref().is_some_and(|x| Arc::ptr_eq(x, &a)) {
                        *cur = None;
                    }
                }
            })
            .expect("tuner thread");
        *slot.thread.lock().unwrap() = Some(handle);
        active
    }

    /// Periodically releases unused tuners.
    pub fn reap(&self) {
        let linger = *self.linger.lock().unwrap();
        for s in self.slots.lock().unwrap().iter() {
            let mut a = s.active.lock().unwrap();
            let stop = match a.as_ref() {
                Some(x) if x.is_stopped() => true,
                Some(x) => {
                    x.subs.lock().unwrap().is_empty()
                        && x.idle_since
                            .lock()
                            .unwrap()
                            .is_some_and(|t| t.elapsed() >= linger)
                }
                None => false,
            };
            if stop {
                if let Some(x) = a.take() {
                    x.stop.store(true, Ordering::Relaxed);
                    tracing::info!("{}: released tuner ({})", s.info.id, x.params.describe());
                }
            }
        }
    }

    pub fn shutdown(&self) {
        for s in self.slots.lock().unwrap().iter() {
            if let Some(x) = s.active.lock().unwrap().take() {
                x.stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn reader_thread(
    info: &AdapterInfo,
    a: &Arc<Active>,
    state: &watch::Sender<TuneState>,
    epg_tx: mpsc::UnboundedSender<(i64, Vec<EpgItem>)>,
    pmt_tx: Option<PmtSender>,
    collect_eit: bool,
) -> Result<()> {
    let mut src = dvb::open(info)?;
    tracing::info!("{}: tuning {}", info.id, a.params.describe());
    if !src.tune(&a.params, Duration::from_secs(5))? {
        *a.signal.lock().unwrap() = src.status();
        bail!("no lock on {}", a.params.describe());
    }
    *a.signal.lock().unwrap() = src.status();
    let _ = state.send(TuneState::Locked);
    let mut buf = vec![0u8; 188 * 348];
    let mut si = SiCollector::new(collect_eit);
    let mut aligner = Aligner::new();
    let mut last_stat = Instant::now();
    let mut pmts_sent: std::collections::HashMap<u16, crate::ts::tables::Pmt> = Default::default();
    let mut bytes = 0u64;
    while !a.stop.load(Ordering::Relaxed) {
        let n = src.read(&mut buf)?;
        if n > 0 {
            bytes += n as u64;
            aligner.push(&buf[..n], |p| si.push(p));
            let _ = a.tx.send(Bytes::copy_from_slice(&buf[..n]));
        }

        let el = last_stat.elapsed();
        if el >= Duration::from_secs(2) {
            a.bitrate.store(
                (bytes as f64 * 8.0 / el.as_secs_f64()) as u64,
                Ordering::Relaxed,
            );
            bytes = 0;
            last_stat = Instant::now();
            *a.signal.lock().unwrap() = src.status();
            let items = si.take_epg();
            if !items.is_empty() {
                let _ = epg_tx.send((a.mux_id, items));
            }
            if let Some(tx) = &pmt_tx {
                let changed: Vec<_> = si
                    .pmts
                    .values()
                    .filter(|p| pmts_sent.get(&p.program) != Some(*p))
                    .cloned()
                    .collect();
                if !changed.is_empty() {
                    for p in &changed {
                        pmts_sent.insert(p.program, p.clone());
                    }
                    let _ = tx.send((a.mux_id, changed));
                }
            }
        }
    }
    let items = si.take_epg();
    if !items.is_empty() {
        let _ = epg_tx.send((a.mux_id, items));
    }
    tracing::debug!("{}: reader thread finished", info.id);
    Ok(())
}
