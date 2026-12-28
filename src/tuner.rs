//! Tuner manager: adapter allocation, sharing a multiplex between many clients,
//! preempting background jobs (EPG) and collecting EIT.

use crate::db::Mux;
use crate::dvb::{self, AdapterInfo, SignalStatus, TuneParams};
use crate::epg::{EpgBatch, EpgSession};
use crate::ts::packet::Aligner;
use crate::ts::si::SiCollector;
use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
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
    ts: Mutex<TsStatus>,
    tuned: Mutex<Option<dvb::TunedInfo>>,
    /// PIDs each subscription needs (None = whole multiplex) and a change counter.
    wanted: Mutex<HashMap<u64, Option<Vec<u16>>>>,
    wanted_ver: AtomicU64,
    /// Whether the source is currently limited to a PID list.
    pub filtered: AtomicBool,
    /// How long the last signal statistics read from the demodulator took (ms).
    status_ms: AtomicU64,
    /// Longest pause between two reads of the DVR device in the last window (ms).
    read_gap_ms: AtomicU64,
}

/// Transport stream health of the tuned multiplex (counted since tuning).
#[derive(Debug, Clone, Default, Serialize)]
pub struct TsStatus {
    pub packets: u64,
    /// Continuity counter jumps = lost/damaged packets.
    pub cc_errors: u64,
    /// Packets flagged by the demodulator as uncorrectable (transport error indicator).
    pub tei_errors: u64,
    /// Stuffing packets (PID 0x1FFF), i.e. unused capacity.
    pub null_packets: u64,
    /// Packets with scrambled payload.
    pub scrambled: u64,
    /// Distinct PIDs seen.
    pub pids: usize,
}

/// Per-packet checks for [`TsStatus`].
struct TsCheck {
    last_cc: Vec<u8>,
    st: TsStatus,
}

impl TsCheck {
    fn new() -> Self {
        TsCheck {
            last_cc: vec![0xFF; 8192],
            st: TsStatus::default(),
        }
    }

    fn push(&mut self, p: &[u8]) {
        if p.len() < 4 {
            return;
        }
        self.st.packets += 1;
        if p[1] & 0x80 != 0 {
            self.st.tei_errors += 1;
            return;
        }
        let pid = (((p[1] & 0x1F) as usize) << 8) | p[2] as usize;
        if pid == 0x1FFF {
            self.st.null_packets += 1;
            return;
        }
        if p[3] & 0xC0 != 0 {
            self.st.scrambled += 1;
        }
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0F;
        let prev = self.last_cc[pid];
        if prev == 0xFF {
            self.st.pids += 1;
            self.last_cc[pid] = cc;
            return;
        }
        // discontinuity indicator in the adaptation field resets the counter
        let discontinuity = afc & 2 != 0 && p.len() > 5 && p[4] > 0 && p[5] & 0x80 != 0;
        if afc & 1 != 0 {
            // payload: counter must advance by one (a single duplicate is allowed)
            if !discontinuity && cc != (prev + 1) & 0x0F && cc != prev {
                self.st.cc_errors += 1;
            }
        }
        self.last_cc[pid] = cc;
    }
}

impl Active {
    fn declare(&self, id: u64, pids: Option<Vec<u16>>) {
        self.wanted.lock().unwrap().insert(id, pids);
        self.wanted_ver.fetch_add(1, Ordering::Relaxed);
    }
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

impl Subscription {
    /// Declares the PIDs this client needs (`None` = the whole multiplex, the default).
    /// The tuner then reads only the union of all clients' PIDs plus the SI tables.
    pub fn want_pids(&self, pids: Option<Vec<u16>>) {
        let mut w = self.active.wanted.lock().unwrap();
        if w.get(&self.id) != Some(&pids) {
            w.insert(self.id, pids);
            self.active.wanted_ver.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if self
            .active
            .wanted
            .lock()
            .unwrap()
            .remove(&self.id)
            .is_some()
        {
            self.active.wanted_ver.fetch_add(1, Ordering::Relaxed);
        }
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
    /// Busy with a background (idle) scan that gives way to viewers.
    pub idle_scan: bool,
    pub priority: u64,
    pub last_error: String,
    pub active: Option<ActiveStatus>,
    pub device: dvb::DeviceDetails,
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
    pub ts: TsStatus,
    pub tuned: Option<dvb::TunedInfo>,
    /// Only the PIDs clients need are read (bitrate and TS counters cover just those).
    pub pid_filtered: bool,
    /// Duration of the last signal statistics read (ms) – slow demodulator I2C shows here.
    pub status_ms: u64,
    /// Longest pause between DVR reads in the last 2 s window (ms).
    pub read_gap_ms: u64,
}

/// Channel for PMTs seen while streaming: (mux id, PMTs).
pub type PmtSender = mpsc::UnboundedSender<(i64, Vec<crate::ts::tables::Pmt>)>;

pub struct TunerManager {
    slots: Mutex<Vec<Arc<Slot>>>,
    next_id: AtomicU64,
    epg_tx: mpsc::UnboundedSender<EpgBatch>,
    pub epg_enabled: AtomicBool,
    /// Minimum EIT listening time before marking a mux refreshed.
    pub epg_grab_seconds: AtomicU64,
    /// Kernel PID filtering (only the PIDs clients need are read from the tuner).
    pub pid_filter: Arc<AtomicBool>,
    pub linger: Mutex<Duration>,
    /// Receives the PMTs seen while streaming (mux id, PMTs) so service stream
    /// lists stay current even when a scan timed out before a PMT arrived.
    pub pmt_tx: Mutex<Option<PmtSender>>,
    /// When tuner status was last requested (unix seconds); while nobody looks, the
    /// demodulator statistics are read less often (each read costs I2C traffic).
    stats_seen: Arc<AtomicI64>,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl TunerManager {
    pub fn new(epg_tx: mpsc::UnboundedSender<EpgBatch>) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            epg_tx,
            epg_enabled: AtomicBool::new(true),
            epg_grab_seconds: AtomicU64::new(90),
            pid_filter: Arc::new(AtomicBool::new(true)),
            stats_seen: Arc::new(AtomicI64::new(0)),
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

    /// Cheap tuner summary for client home screens: (enabled adapters, idle adapters, muxes
    /// tuned and locked right now). Unlike [`status`](Self::status) it does not make the reader
    /// threads poll the demodulator statistics more often.
    pub fn summary(&self) -> (usize, usize, Vec<i64>) {
        let slots = self.slots.lock().unwrap();
        let (mut total, mut free, mut locked) = (0, 0, Vec::new());
        for s in slots.iter().filter(|s| s.enabled.load(Ordering::Relaxed)) {
            total += 1;
            match s.active.lock().unwrap().as_ref() {
                Some(a) => {
                    if matches!(&*a.state.borrow(), TuneState::Locked) {
                        locked.push(a.mux_id);
                    }
                }
                None if !s.busy.load(Ordering::Relaxed) => free += 1,
                None => {}
            }
        }
        (total, free, locked)
    }

    pub fn status(&self) -> Vec<SlotStatus> {
        // someone is looking at the signal: read the demodulator statistics often
        self.stats_seen.store(unix_now(), Ordering::Relaxed);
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
                        ts: a.ts.lock().unwrap().clone(),
                        tuned: a.tuned.lock().unwrap().clone(),
                        pid_filtered: a.filtered.load(Ordering::Relaxed),
                        status_ms: a.status_ms.load(Ordering::Relaxed),
                        read_gap_ms: a.read_gap_ms.load(Ordering::Relaxed),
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
                    idle_scan: s.busy.load(Ordering::Relaxed)
                        && s.idle_scan.load(Ordering::Relaxed),
                    priority: s.priority.load(Ordering::Relaxed),
                    last_error: s.last_error.lock().unwrap().clone(),
                    active,
                    device: dvb::device_details(&s.info),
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

    /// Joins a multiplex (sharing) or tunes a free adapter; the client gets the whole multiplex.
    pub async fn subscribe(self: &Arc<Self>, mux: &Mux, prio: Priority) -> Result<Subscription> {
        self.subscribe_pids(mux, prio, None).await
    }

    /// Like [`subscribe`](Self::subscribe), declaring the PIDs the client needs up front
    /// (`Some(vec![])` = only the SI tables, e.g. EPG collection).
    pub async fn subscribe_pids(
        self: &Arc<Self>,
        mux: &Mux,
        prio: Priority,
        pids: Option<Vec<u16>>,
    ) -> Result<Subscription> {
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
        // While zapping, the previous channel's session may need a moment to release its
        // tuner: a user request waits up to 3 s for one instead of failing at once.
        let mut attempt = 0;
        let (active, slot_id) = loop {
            match self.attach(mux.id, &params, prio, id, &pids) {
                Ok(x) => break x,
                Err(e)
                    if prio > Priority::Background
                        && attempt < 30
                        && e.to_string().starts_with("no free tuner") =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(e),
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

    /// Joins the multiplex if it is tuned already, or tunes a free adapter.
    fn attach(
        self: &Arc<Self>,
        mux_id: i64,
        params: &TuneParams,
        prio: Priority,
        id: u64,
        pids: &Option<Vec<u16>>,
    ) -> Result<(Arc<Active>, String)> {
        let slots = self.slots.lock().unwrap();
        for s in slots.iter() {
            let a = s.active.lock().unwrap();
            if let Some(x) = a.as_ref() {
                if x.mux_id == mux_id
                    && x.params == *params
                    && !x.is_stopped()
                    && !matches!(&*x.state.borrow(), TuneState::Failed(_))
                {
                    x.declare(id, pids.clone());
                    x.subs.lock().unwrap().insert(id, prio);
                    *x.idle_since.lock().unwrap() = None;
                    return Ok((x.clone(), s.info.id.clone()));
                }
            }
        }
        let slot = self.pick_slot(&slots, params, prio)?;
        let active = self.start(&slot, mux_id, params.clone());
        active.declare(id, pids.clone());
        active.subs.lock().unwrap().insert(id, prio);
        Ok((active, slot.info.id.clone()))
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
            ts: Mutex::new(TsStatus::default()),
            tuned: Mutex::new(None),
            wanted: Mutex::new(HashMap::new()),
            wanted_ver: AtomicU64::new(0),
            filtered: AtomicBool::new(false),
            status_ms: AtomicU64::new(0),
            read_gap_ms: AtomicU64::new(0),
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
        let epg_dwell = Duration::from_secs(self.epg_grab_seconds.load(Ordering::Relaxed));
        let pid_filter = self.pid_filter.clone();
        let stats_seen = self.stats_seen.clone();
        let pmt_tx = self.pmt_tx.lock().unwrap().clone();
        let slot2 = slot.clone();
        let handle = std::thread::Builder::new()
            .name(format!("dvb-{}", info.id))
            .spawn(move || {
                if let Some(p) = prev {
                    let _ = p.join();
                }
                let r = reader_thread(
                    &info,
                    &a,
                    &state_tx,
                    epg_tx,
                    pmt_tx,
                    collect_eit,
                    epg_dwell,
                    &pid_filter,
                    &stats_seen,
                );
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

    /// Release the precise EPG session immediately, without the viewing linger.
    /// Holding the allocation lock makes the check atomic with new subscriptions.
    pub fn release_if_unused(&self, active: &Arc<Active>) {
        let slots = self.slots.lock().unwrap();
        for slot in slots.iter() {
            let mut current = slot.active.lock().unwrap();
            if current.as_ref().is_some_and(|a| Arc::ptr_eq(a, active)) {
                if active.subs.lock().unwrap().is_empty() {
                    active.stop.store(true, Ordering::Relaxed);
                    *current = None;
                    tracing::info!(
                        "{}: released EPG tuner ({})",
                        slot.info.id,
                        active.params.describe()
                    );
                }
                break;
            }
        }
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

/// PIDs the tuner has to deliver: every client's PIDs plus the SI tables (PAT, NIT, SDT,
/// EIT, TDT) and all PMTs. `None` when a client needs the whole multiplex.
fn wanted_pids(a: &Active, pmts: &[u16]) -> Option<Vec<u16>> {
    let w = a.wanted.lock().unwrap();
    let mut set: std::collections::BTreeSet<u16> =
        [0x00, 0x10, 0x11, 0x12, 0x14].into_iter().collect();
    // a client that has not declared its PIDs (scan, recording of the whole mux…)
    if a.subs.lock().unwrap().keys().any(|id| !w.contains_key(id)) {
        return None;
    }
    for pids in w.values() {
        set.extend(pids.as_ref()?.iter().copied());
    }
    set.extend(pmts.iter().copied());
    Some(set.into_iter().collect())
}

#[allow(clippy::too_many_arguments)]
fn reader_thread(
    info: &AdapterInfo,
    a: &Arc<Active>,
    state: &watch::Sender<TuneState>,
    epg_tx: mpsc::UnboundedSender<EpgBatch>,
    pmt_tx: Option<PmtSender>,
    collect_eit: bool,
    epg_dwell: Duration,
    pid_filter: &AtomicBool,
    stats_seen: &AtomicI64,
) -> Result<()> {
    let mut src = dvb::open(info)?;
    tracing::info!("{}: tuning {}", info.id, a.params.describe());
    if !src.tune(&a.params, Duration::from_secs(5))? {
        *a.signal.lock().unwrap() = src.status();
        bail!("no lock on {}", a.params.describe());
    }
    let mut prev_sig = src.status();
    *a.signal.lock().unwrap() = prev_sig.clone();
    *a.tuned.lock().unwrap() = src.tuned_info();
    let epg_started = Instant::now();
    let epg_session = Arc::new(EpgSession::default());
    let mut epg_checkpoint_sent = false;
    let _ = state.send(TuneState::Locked);
    let mut ts = TsCheck::new();
    // PID filtering state: (subscription version, PMT PIDs known, filter on/off)
    let mut applied: Option<(u64, Vec<u16>, bool)> = None;
    let mut last_check = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 188 * 348];
    let mut si = SiCollector::new(collect_eit);
    let mut aligner = Aligner::new();
    let mut last_stat = Instant::now();
    let mut last_si = Instant::now();
    let mut pmts_sent: std::collections::HashMap<u16, crate::ts::tables::Pmt> = Default::default();
    let mut bytes = 0u64;
    let mut last_read = Instant::now();
    let mut max_gap = Duration::ZERO;
    let mut last_sig = Instant::now();
    let mut slow_warned = 0u32;
    while !a.stop.load(Ordering::Relaxed) {
        let n = src.read(&mut buf)?;
        let gap = last_read.elapsed();
        last_read = Instant::now();
        if gap > max_gap {
            max_gap = gap;
        }
        if n > 0 {
            bytes += n as u64;
            aligner.push(&buf[..n], |p| {
                ts.push(p);
                si.push(p)
            });
            let _ = a.tx.send(Bytes::copy_from_slice(&buf[..n]));
        }

        // re-evaluate the PID list when clients change (cheap check, at most 10x a second)
        if last_check.elapsed() >= Duration::from_millis(100) {
            last_check = Instant::now();
            let ver = a.wanted_ver.load(Ordering::Relaxed);
            let on = pid_filter.load(Ordering::Relaxed);
            let mut pmts = si.pmt_pid_list();
            pmts.sort_unstable();
            if applied.as_ref() != Some(&(ver, pmts.clone(), on)) {
                let list = if on { wanted_pids(a, &pmts) } else { None };
                tracing::debug!("{}: PID filter {:?}", info.id, list);
                let ok = src.set_pids(list.as_deref());
                a.filtered.store(ok && list.is_some(), Ordering::Relaxed);
                applied = Some((ver, pmts, on));
            }
        }

        let el = last_stat.elapsed();
        if el >= Duration::from_secs(2) {
            a.bitrate.store(
                (bytes as f64 * 8.0 / el.as_secs_f64()) as u64,
                Ordering::Relaxed,
            );
            bytes = 0;
            last_stat = Instant::now();
            a.read_gap_ms
                .store(max_gap.as_millis() as u64, Ordering::Relaxed);
            max_gap = Duration::ZERO;
            *a.ts.lock().unwrap() = ts.st.clone();
        }
        // Signal statistics: every 2 s while someone watches them (panel, TV app tuner
        // card), otherwise every 10 s. On Si2168-class demodulators each read is a series
        // of I2C commands that the kernel driver busy-waits on.
        let since_sig = last_sig.elapsed();
        if since_sig >= Duration::from_secs(2)
            && (since_sig >= Duration::from_secs(10)
                || unix_now() - stats_seen.load(Ordering::Relaxed) < 15)
        {
            last_sig = Instant::now();
            let began = Instant::now();
            let mut sig = src.status();
            let took = began.elapsed().as_millis() as u64;
            a.status_ms.store(took, Ordering::Relaxed);
            if took > 150 && slow_warned < 5 {
                slow_warned += 1;
                tracing::warn!("{}: reading signal statistics took {took} ms", info.id);
            }
            sig.ber = match (
                prev_sig.post_bit_errors,
                sig.post_bit_errors,
                prev_sig.post_bit_total,
                sig.post_bit_total,
            ) {
                (Some(e0), Some(e1), Some(t0), Some(t1)) if t1 > t0 && e1 >= e0 => {
                    Some((e1 - e0) as f64 / (t1 - t0) as f64)
                }
                _ => prev_sig.ber,
            };
            *a.signal.lock().unwrap() = sig.clone();
            prev_sig = sig;
        }
        if last_si.elapsed() >= Duration::from_secs(2) {
            last_si = Instant::now();
            let items = si.take_epg();
            let mature = epg_started.elapsed() >= epg_dwell;
            if collect_eit && (!items.is_empty() || (mature && !epg_checkpoint_sent)) {
                epg_checkpoint_sent |= mature;
                let _ = epg_tx.send(EpgBatch {
                    mux_id: a.mux_id,
                    items,
                    session: epg_session.clone(),
                    mature,
                });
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
    let mature = epg_started.elapsed() >= epg_dwell;
    if collect_eit && (!items.is_empty() || (mature && !epg_checkpoint_sent)) {
        let _ = epg_tx.send(EpgBatch {
            mux_id: a.mux_id,
            items,
            session: epg_session,
            mature,
        });
    }
    tracing::debug!("{}: reader thread finished", info.id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(pid: u16, cc: u8, afc: u8) -> [u8; 188] {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8 & 0x1F;
        p[2] = pid as u8;
        p[3] = (afc << 4) | (cc & 0x0F);
        p
    }

    #[test]
    fn ts_check_counts_continuity_errors() {
        let mut t = TsCheck::new();
        for cc in 0..20u8 {
            t.push(&pkt(0x100, cc, 1));
        }
        assert_eq!(t.st.cc_errors, 0);
        t.push(&pkt(0x100, 3, 1)); // last was 19 & 15 = 3 → duplicate, allowed
        t.push(&pkt(0x100, 7, 1)); // jump
        assert_eq!(t.st.cc_errors, 1);
        t.push(&pkt(0x100, 7, 2)); // adaptation only: counter does not advance
        t.push(&pkt(0x100, 8, 1));
        assert_eq!(t.st.cc_errors, 1);
        t.push(&pkt(0x1FFF, 0, 1));
        let mut bad = pkt(0x101, 0, 1);
        bad[1] |= 0x80;
        t.push(&bad);
        assert_eq!(t.st.null_packets, 1);
        assert_eq!(t.st.tei_errors, 1);
        assert_eq!(t.st.pids, 1);
        assert_eq!(t.st.packets, 26);
    }
}
