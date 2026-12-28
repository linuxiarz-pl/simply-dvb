//! PSI/SI table collector for a full multiplex stream.

use super::packet;
use super::psi::SectionAssembler;
use super::tables::*;
use std::collections::{BTreeMap, HashMap, HashSet};

/// EPG event together with its service id.
#[derive(Debug, Clone)]
pub struct EpgItem {
    pub onid: u16,
    pub ts_id: u16,
    pub service_id: u16,
    pub table_id: u8,
    pub event: EitEvent,
}

#[derive(Default)]
pub struct SiCollector {
    asm: HashMap<u16, SectionAssembler>,
    pub pat: Option<Pat>,
    pub pmts: HashMap<u16, Pmt>,
    /// PMT PID -> programs announced on it (several programs may share one PMT PID).
    pmt_pids: HashMap<u16, Vec<u16>>,
    sdt_services: BTreeMap<u16, SdtService>,
    sdt_sections: HashSet<u8>,
    sdt_last: Option<u8>,
    pub sdt_onid: Option<u16>,
    pub sdt_ts_id: Option<u16>,
    pub nit: Option<Nit>,
    /// Transports (with frequencies) from NIT actual/other – used for mux discovery.
    pub nit_transports: Vec<NitTs>,
    nit_sections: HashSet<u8>,
    nit_last: Option<u8>,
    pub collect_eit: bool,
    eit_seen: HashMap<(u8, u16, u16, u16, u8), u32>,
    pub epg: Vec<EpgItem>,
    pub time: Option<i64>,
    /// Last CRC per (pid, table, ext, section) – PAT/PMT/SDT/NIT repeat many times a
    /// second and are only parsed again when they change.
    seen_crc: HashMap<(u16, u8, u16, u8), u32>,
}

impl SiCollector {
    pub fn new(collect_eit: bool) -> Self {
        Self {
            collect_eit,
            ..Default::default()
        }
    }

    fn wants(&self, pid: u16) -> bool {
        pid == PID_PAT
            || pid == PID_SDT
            || pid == PID_NIT
            || pid == PID_TDT
            || (self.collect_eit && pid == PID_EIT)
            || self.pmt_pids.contains_key(&pid)
    }

    /// PMT PIDs announced in the PAT.
    pub fn pmt_pid_list(&self) -> Vec<u16> {
        self.pmt_pids.keys().copied().collect()
    }

    pub fn push(&mut self, pkt: &[u8]) {
        let pid = packet::pid(pkt);
        if !self.wants(pid) {
            return;
        }
        let secs = self.asm.entry(pid).or_default().push(pkt);
        for s in secs {
            if pid != PID_EIT && pid != PID_TDT && s.raw.len() >= 4 {
                let n = s.raw.len();
                let crc =
                    u32::from_be_bytes([s.raw[n - 4], s.raw[n - 3], s.raw[n - 2], s.raw[n - 1]]);
                if self
                    .seen_crc
                    .insert((pid, s.table_id, s.ext, s.number), crc)
                    == Some(crc)
                {
                    continue;
                }
            }
            match pid {
                PID_PAT => {
                    if let Some(pat) = parse_pat(&s) {
                        if self.pat.as_ref() != Some(&pat) {
                            self.pmt_pids.clear();
                            // programs may come back with unchanged PMTs – parse them again
                            self.seen_crc.retain(|k, _| k.0 == PID_PAT);
                            for &(prog, ppid) in &pat.programs {
                                if prog != 0 {
                                    self.pmt_pids.entry(ppid).or_default().push(prog);
                                }
                            }
                            self.pmts
                                .retain(|k, _| pat.programs.iter().any(|(p, _)| p == k));
                            self.pat = Some(pat);
                        }
                    }
                }
                PID_SDT => {
                    if let Some(sdt) = parse_sdt(&s) {
                        if sdt.actual {
                            self.sdt_onid = Some(sdt.onid);
                            self.sdt_ts_id = Some(sdt.ts_id);
                            self.sdt_last = Some(s.last_number);
                            self.sdt_sections.insert(s.number);
                            for svc in sdt.services {
                                self.sdt_services.insert(svc.service_id, svc);
                            }
                        }
                    }
                }
                PID_NIT => {
                    if s.table_id == 0x40 || s.table_id == 0x41 {
                        if let Some(n) = parse_nit(&s) {
                            for t in n.transports {
                                if t.frequency_hz.is_some()
                                    && !self
                                        .nit_transports
                                        .iter()
                                        .any(|x| x.frequency_hz == t.frequency_hz)
                                {
                                    self.nit_transports.push(t);
                                }
                            }
                        }
                    }
                    if s.table_id == 0x40 {
                        if let Some(n) = parse_nit(&s) {
                            self.nit_last = Some(s.last_number);
                            self.nit_sections.insert(s.number);
                            match &mut self.nit {
                                None => self.nit = Some(n),
                                Some(cur) => {
                                    if cur.network_name.is_empty() {
                                        cur.network_name = n.network_name;
                                    }
                                    for t in n.transports {
                                        if !cur
                                            .transports
                                            .iter()
                                            .any(|x| x.ts_id == t.ts_id && x.onid == t.onid)
                                        {
                                            cur.transports.push(t);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                PID_TDT => {
                    if let Some(t) = parse_tdt(&s) {
                        self.time = Some(t);
                    }
                }
                PID_EIT => {
                    if !s.current || !s.syntax || s.raw.len() < 18 {
                        continue;
                    }
                    // Remember only the most recent CRC of each section. Keeping every
                    // version forever misses changes when the 5-bit DVB version wraps.
                    let key = (
                        s.table_id,
                        s.ext,
                        u16::from_be_bytes([s.raw[8], s.raw[9]]),
                        u16::from_be_bytes([s.raw[10], s.raw[11]]),
                        s.number,
                    );
                    let n = s.raw.len();
                    let crc = u32::from_be_bytes(s.raw[n - 4..].try_into().unwrap());
                    if self.eit_seen.len() > 100_000 {
                        self.eit_seen.clear();
                    }
                    if self.eit_seen.insert(key, crc) == Some(crc) {
                        continue;
                    }
                    if let Some(eit) = parse_eit(&s) {
                        for ev in eit.events {
                            if ev.start > 0 && !ev.title.is_empty() {
                                self.epg.push(EpgItem {
                                    onid: eit.onid,
                                    ts_id: eit.ts_id,
                                    service_id: eit.service_id,
                                    table_id: s.table_id,
                                    event: ev,
                                });
                            }
                        }
                    }
                }
                _ => {
                    if let Some(progs) = self.pmt_pids.get(&pid) {
                        if let Some(pmt) = parse_pmt(&s) {
                            if progs.contains(&pmt.program) {
                                self.pmts.insert(pmt.program, pmt);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn sdt_complete(&self) -> bool {
        matches!(self.sdt_last, Some(l) if (0..=l).all(|n| self.sdt_sections.contains(&n)))
    }

    pub fn nit_complete(&self) -> bool {
        matches!(self.nit_last, Some(l) if (0..=l).all(|n| self.nit_sections.contains(&n)))
    }

    pub fn pmts_complete(&self) -> bool {
        self.pat.is_some()
            && self
                .pmt_pids
                .values()
                .flatten()
                .all(|p| self.pmts.contains_key(p))
    }

    /// PAT, all PMTs and the SDT are complete.
    pub fn basic_complete(&self) -> bool {
        self.pmts_complete() && self.sdt_complete()
    }

    pub fn sdt_services(&self) -> impl Iterator<Item = &SdtService> {
        self.sdt_services.values()
    }

    pub fn take_epg(&mut self) -> Vec<EpgItem> {
        std::mem::take(&mut self.epg)
    }

    /// LCN for a service, if the NIT provides one.
    pub fn lcn(&self, ts_id: u16, sid: u16) -> Option<u16> {
        let nit = self.nit.as_ref()?;
        nit.transports
            .iter()
            .filter(|t| t.ts_id == ts_id)
            .flat_map(|t| t.lcn.iter())
            .find(|(s, l, _)| *s == sid && *l > 0)
            .map(|(_, l, _)| *l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::testgen::GenMux;

    #[test]
    fn collects_everything_from_generated_mux() {
        let mux = GenMux::sample(0x0003, 0x0451, &["TVP1 HD", "Polsat Śląsk"], 1_700_000_000);
        let ts = mux.generate(2);
        let mut c = SiCollector::new(true);
        for p in ts.chunks(188) {
            c.push(p);
        }
        assert!(c.basic_complete());
        assert!(c.nit_complete());
        let names: Vec<_> = c.sdt_services().map(|s| s.name.clone()).collect();
        assert_eq!(names, vec!["TVP1 HD", "Polsat Śląsk"]);
        assert_eq!(c.lcn(3, 0x0452), Some(2));
        let pmt = &c.pmts[&0x0451];
        assert_eq!(pmt.streams.len(), 2);
        assert_eq!(pmt.streams[0].kind, EsKind::H264);
        assert_eq!(pmt.streams[1].lang.as_deref(), Some("pol"));
        assert_eq!(c.pmts[&0x0452].streams[0].kind, EsKind::Hevc);
        let epg = c.take_epg();
        // 2 services x (2 p/f + 4 schedule)
        assert_eq!(epg.len(), 12);
        assert_eq!(
            epg.iter()
                .filter(|e| (0x50..=0x5F).contains(&e.table_id))
                .count(),
            8
        );
        assert!(epg
            .iter()
            .any(|e| e.event.title == "Polsat Śląsk - audycja 1"));
        assert_eq!(epg[0].event.summary, "Opis wydarzenia: zażółć gęślą jaźń");
        assert_eq!(c.nit.as_ref().unwrap().network_name, "Testowa sieć");
        assert_eq!(c.time, Some(1_700_000_001));
    }

    #[test]
    fn programs_sharing_one_pmt_pid() {
        // e.g. Polish DVB-T multiplexes carry several PMTs on a single PID
        let mut mux = GenMux::sample(0x0003, 0x0451, &["TVN HD", "TVN 7"], 1_700_000_000);
        mux.services[1].pmt_pid = mux.services[0].pmt_pid;
        let ts = mux.generate(2);
        let mut c = SiCollector::new(false);
        let mut early = false;
        for p in ts.chunks(188) {
            c.push(p);
            if c.pmts_complete() && c.pmts.len() < 2 {
                early = true;
            }
        }
        assert!(!early, "PMTs reported complete before both were read");
        assert!(c.pmts_complete());
        assert_eq!(c.pmts[&0x0451].streams.len(), 2);
        assert_eq!(c.pmts[&0x0452].streams.len(), 2);
    }
}
