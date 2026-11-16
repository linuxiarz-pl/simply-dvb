//! Extracts a single service (program) from a full multiplex stream.
//! Emits its own PAT (single program) and PMT with a continuous CC counter.

use crate::ts::packet::{self, Packetizer};
use crate::ts::psi::{build_section_flags, SectionAssembler};
use crate::ts::tables::{parse_pat, parse_pmt, EsKind, Pmt, PID_PAT};
use std::collections::HashSet;

pub struct ServiceFilter {
    /// None = first program in the PAT (e.g. ffmpeg output).
    sid: Option<u16>,
    pmt_pid: Option<u16>,
    ts_id: u16,
    pat_asm: SectionAssembler,
    pmt_asm: SectionAssembler,
    pmt_section: Option<Vec<u8>>,
    pub pmt: Option<Pmt>,
    pids: HashSet<u16>,
    pat_out: Packetizer,
    pmt_out: Packetizer,
    /// Emit PSI only on every n-th PAT to avoid flooding the stream.
    psi_tick: u32,
    /// Hold ES data until the first keyframe (clean start for TS clients).
    gate: bool,
}

impl ServiceFilter {
    pub fn new(sid: Option<u16>, pmt_pid: Option<u16>) -> Self {
        Self {
            sid,
            pmt_pid,
            ts_id: 1,
            pat_asm: SectionAssembler::new(),
            pmt_asm: SectionAssembler::new(),
            pmt_section: None,
            pmt: None,
            pids: HashSet::new(),
            pat_out: Packetizer::new(PID_PAT),
            pmt_out: Packetizer::new(pmt_pid.unwrap_or(0x1000)),
            psi_tick: 0,
            gate: false,
        }
    }

    /// The stream will start at a keyframe (PSI passes through immediately).
    pub fn start_at_keyframe(mut self) -> Self {
        self.gate = true;
        self
    }

    pub fn program(&self) -> Option<u16> {
        self.sid.or(self.pmt.as_ref().map(|p| p.program))
    }

    /// Main video stream (PID, codec), or the first audio stream for radio.
    pub fn primary(&self) -> Option<(u16, EsKind)> {
        let pmt = self.pmt.as_ref()?;
        pmt.streams
            .iter()
            .find(|s| s.kind.is_video())
            .or_else(|| pmt.streams.iter().find(|s| s.kind.is_audio()))
            .map(|s| (s.pid, s.kind))
    }

    pub fn ready(&self) -> bool {
        self.pmt_section.is_some()
    }

    /// Writes a fresh PAT + PMT (e.g. at the start of an HLS segment).
    pub fn write_psi(&mut self, out: &mut Vec<u8>) {
        let (Some(sid), Some(pmt_pid), Some(pmt)) =
            (self.program(), self.pmt_pid, self.pmt_section.clone())
        else {
            return;
        };
        let body = [
            (sid >> 8) as u8,
            sid as u8,
            0xE0 | (pmt_pid >> 8) as u8,
            pmt_pid as u8,
        ];
        let pat = build_section_flags(0x00, false, self.ts_id, 0, 0, 0, &body);
        self.pat_out.psi(&pat, out);
        self.pmt_out.psi(&pmt, out);
    }

    /// PIDs this service needs from the tuner (PAT, PMT, PCR and its elementary
    /// streams); `None` while the PMT PID is unknown (= whole multiplex).
    pub fn wanted_pids(&self) -> Option<Vec<u16>> {
        let pmt = self.pmt_pid?;
        let mut v: Vec<u16> = self.pids.iter().copied().collect();
        v.push(0);
        v.push(pmt);
        v.sort_unstable();
        v.dedup();
        Some(v)
    }

    /// Processes a source packet; packets belonging to the service go to `out`.
    pub fn push(&mut self, pkt: &[u8], out: &mut Vec<u8>) {
        let pid = packet::pid(pkt);
        if pid == PID_PAT {
            for s in self.pat_asm.push(pkt) {
                if let Some(pat) = parse_pat(&s) {
                    self.ts_id = pat.ts_id;
                    let found = pat
                        .programs
                        .iter()
                        .find(|(p, _)| *p != 0 && self.sid.is_none_or(|sid| sid == *p));
                    if let Some(&(prog, ppid)) = found {
                        if self.pmt_pid != Some(ppid) {
                            self.pmt_pid = Some(ppid);
                            self.pmt_out = Packetizer::new(ppid);
                            self.pmt_asm = SectionAssembler::new();
                        }
                        if self.sid.is_none()
                            && self.pmt.as_ref().is_some_and(|p| p.program != prog)
                        {
                            self.pmt = None;
                            self.pmt_section = None;
                        }
                    }
                    // Send PAT/PMT on ~every 4th source PAT (typically 100 ms -> 400 ms)
                    self.psi_tick = self.psi_tick.wrapping_add(1);
                    if self.psi_tick % 4 == 1 {
                        self.write_psi(out);
                    }
                }
            }
            return;
        }
        if Some(pid) == self.pmt_pid {
            for s in self.pmt_asm.push(pkt) {
                if let Some(pmt) = parse_pmt(&s) {
                    if self.sid.is_some_and(|sid| sid != pmt.program) {
                        continue;
                    }
                    let changed = self.pmt.as_ref() != Some(&pmt);
                    if changed {
                        self.pids.clear();
                        self.pids.insert(pmt.pcr_pid);
                        for st in &pmt.streams {
                            self.pids.insert(st.pid);
                        }
                        self.pmt = Some(pmt);
                        self.pmt_section = Some(s.raw.clone());
                        self.write_psi(out);
                    }
                }
            }
            return;
        }
        if self.pids.contains(&pid) {
            if self.gate {
                match self.primary() {
                    Some((ppid, kind)) if ppid == pid && packet::pusi(pkt) => {
                        let key = !kind.is_video()
                            || packet::random_access(pkt)
                            || packet::payload(pkt)
                                .is_some_and(|pl| crate::ts::pes::is_keyframe(kind, pl));
                        if !key {
                            return;
                        }
                        self.gate = false;
                    }
                    _ => return,
                }
            }
            out.extend_from_slice(pkt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::si::SiCollector;
    use crate::ts::testgen::GenMux;

    #[test]
    fn filter_extracts_single_service() {
        let mux = GenMux::sample(1, 0x10, &["A", "B", "C"], 1_700_000_000);
        let ts = mux.generate(2);
        let b = &mux.services[1];
        let mut f = ServiceFilter::new(Some(b.sid), Some(b.pmt_pid));
        let mut out = Vec::new();
        for p in ts.chunks(188) {
            f.push(p, &mut out);
        }
        assert!(f.ready());
        assert_eq!(f.primary().unwrap().0, b.video_pid);
        let mut want = vec![0, b.pmt_pid, b.video_pid, b.audio_pid];
        want.sort_unstable();
        want.dedup();
        assert_eq!(f.wanted_pids(), Some(want));
        let mut si = SiCollector::new(false);
        let mut pids = HashSet::new();
        for p in out.chunks(188) {
            pids.insert(packet::pid(p));
            si.push(p);
        }
        let pat = si.pat.unwrap();
        assert_eq!(pat.programs, vec![(b.sid, b.pmt_pid)]);
        let expect: HashSet<u16> = [0, b.pmt_pid, b.video_pid, b.audio_pid]
            .into_iter()
            .collect();
        assert_eq!(pids, expect);
        // CC continuity for the PAT
        let mut last = None;
        for p in out.chunks(188).filter(|p| packet::pid(p) == 0) {
            let cc = packet::continuity(p);
            if let Some(l) = last {
                assert_eq!(cc, (l + 1) & 15);
            }
            last = Some(cc);
        }
    }

    #[test]
    fn keyframe_gate_starts_on_idr() {
        let mux = GenMux::sample(1, 0x10, &["A"], 1_700_000_000);
        let ts = mux.generate(3);
        // skip the beginning to land mid-GOP
        let start = 188 * 120;
        let mut f =
            ServiceFilter::new(Some(0x10), Some(mux.services[0].pmt_pid)).start_at_keyframe();
        let mut out = Vec::new();
        for p in ts[start..].chunks(188) {
            f.push(p, &mut out);
        }
        let first_es = out
            .chunks(188)
            .find(|p| packet::pid(p) != 0 && packet::pid(p) != mux.services[0].pmt_pid)
            .unwrap();
        assert_eq!(packet::pid(first_es), mux.services[0].video_pid);
        assert!(packet::random_access(first_es));
    }

    #[test]
    fn auto_program_mode() {
        let mux = GenMux::sample(1, 0x20, &["Only"], 1_700_000_000);
        let ts = mux.generate(1);
        let mut f = ServiceFilter::new(None, None);
        let mut out = Vec::new();
        for p in ts.chunks(188) {
            f.push(p, &mut out);
        }
        assert_eq!(f.program(), Some(0x20));
        assert!(!out.is_empty());
    }
}
