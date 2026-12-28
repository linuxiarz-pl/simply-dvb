//! Synthetic DVB multiplex generator (for tests and demo mode).
//! Produces a structurally valid stream: PAT, PMT, SDT, NIT (LCN), EIT p/f
//! and schedule, TDT, plus video PES (H.264/HEVC with an IDR every second) and audio.

use super::packet::Packetizer;
use super::pes::build_pes;
use super::psi::{build_section, build_section_flags};

#[derive(Clone, Debug)]
pub struct GenService {
    pub sid: u16,
    pub name: String,
    pub provider: String,
    pub lcn: u16,
    pub pmt_pid: u16,
    pub video_pid: u16,
    pub audio_pid: u16,
    pub hevc: bool,
    pub radio: bool,
}

#[derive(Clone, Debug)]
pub struct GenEvent {
    pub sid: u16,
    pub event_id: u16,
    pub start: i64,
    pub duration: i64,
    pub title: String,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub struct GenMux {
    pub ts_id: u16,
    pub onid: u16,
    pub network_name: String,
    pub services: Vec<GenService>,
    pub events: Vec<GenEvent>,
    pub start_time: i64,
    /// Other network multiplexes announced in the NIT: (ts_id, frequency Hz).
    pub other_muxes: Vec<(u16, u64)>,
}

impl GenMux {
    /// Sample multiplex resembling a terrestrial mux.
    pub fn sample(ts_id: u16, base_sid: u16, names: &[&str], start_time: i64) -> Self {
        let mut services = Vec::new();
        let mut events = Vec::new();
        for (i, n) in names.iter().enumerate() {
            let sid = base_sid + i as u16;
            let base_pid = 0x100 + (i as u16) * 0x10;
            services.push(GenService {
                sid,
                name: n.to_string(),
                provider: "Test".into(),
                lcn: (i + 1) as u16,
                pmt_pid: base_pid,
                video_pid: base_pid + 1,
                audio_pid: base_pid + 2,
                hevc: i % 2 == 1,
                radio: false,
            });
            let hour = start_time - start_time % 3600;
            for k in 0..4i64 {
                events.push(GenEvent {
                    sid,
                    event_id: (100 + k) as u16,
                    start: hour + k * 3600,
                    duration: 3600,
                    title: format!("{n} - audycja {}", k + 1),
                    summary: "Opis wydarzenia: zażółć gęślą jaźń".into(),
                });
            }
        }
        GenMux {
            ts_id,
            onid: 0x22D4,
            network_name: "Testowa sieć".into(),
            other_muxes: vec![],
            services,
            events,
            start_time,
        }
    }

    /// Generates `seconds` seconds of stream.
    pub fn generate(&self, seconds: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut pat = Packetizer::new(0x0000);
        let mut sdt = Packetizer::new(0x0011);
        let mut nit = Packetizer::new(0x0010);
        let mut eit = Packetizer::new(0x0012);
        let mut tdt = Packetizer::new(0x0014);
        // one packetizer per PMT PID (programs may share a PID, CC must stay continuous)
        let mut pmts: std::collections::BTreeMap<u16, Packetizer> = self
            .services
            .iter()
            .map(|s| (s.pmt_pid, Packetizer::new(s.pmt_pid)))
            .collect();
        let mut vids: Vec<Packetizer> = self
            .services
            .iter()
            .map(|s| Packetizer::new(s.video_pid))
            .collect();
        let mut auds: Vec<Packetizer> = self
            .services
            .iter()
            .map(|s| Packetizer::new(s.audio_pid))
            .collect();

        let pat_sec = self.pat();
        let pmt_secs: Vec<Vec<u8>> = self.services.iter().map(|s| self.pmt(s)).collect();
        let sdt_sec = self.sdt();
        let nit_sec = self.nit();
        let eit_secs = self.eit();
        let fps = 25u64;
        let frames = seconds as u64 * fps;
        for f in 0..frames {
            let t90 = 90_000 + f * 3600; // 90 kHz
            if f % 5 == 0 {
                pat.psi(&pat_sec, &mut out);
                for (i, s) in self.services.iter().enumerate() {
                    pmts.get_mut(&s.pmt_pid)
                        .unwrap()
                        .psi(&pmt_secs[i], &mut out);
                }
                sdt.psi(&sdt_sec, &mut out);
            }
            if f % fps == 0 {
                nit.psi(&nit_sec, &mut out);
                for e in &eit_secs {
                    eit.psi(e, &mut out);
                }
                let now = self.start_time + (f / fps) as i64;
                tdt.psi(&tdt_section(now), &mut out);
            }
            let key = f % fps == 0;
            for (i, s) in self.services.iter().enumerate() {
                if !s.radio {
                    let es = video_frame(s.hevc, key, f);
                    let pes = build_pes(0xE0, t90 + 3600, &es);
                    vids[i].pes(&pes, Some(t90 * 300), key, &mut out);
                }
                let mut aes = vec![0xFF, 0xF1, 0x50, 0x80, 0x10, 0x1F, 0xFC];
                aes.extend(std::iter::repeat_n((f & 0xFF) as u8, 120));
                let apes = build_pes(0xC0, t90 + 3600, &aes);
                let pcr = if s.radio { Some(t90 * 300) } else { None };
                auds[i].pes(&apes, pcr, s.radio, &mut out);
            }
        }
        out
    }

    /// Injects this configuration's NIT (LCN) and EIT into an existing TS stream
    /// (e.g. one generated by ffmpeg) every `every` packets.
    pub fn inject_si(&self, ts: &[u8], every: usize) -> Vec<u8> {
        let mut nit = Packetizer::new(0x0010);
        let mut eit = Packetizer::new(0x0012);
        let nit_sec = self.nit();
        let eit_secs = self.eit();
        let mut out = Vec::with_capacity(ts.len() + ts.len() / 20);
        for (i, p) in ts.as_chunks::<188>().0.iter().enumerate() {
            if i % every.max(1) == 0 {
                nit.psi(&nit_sec, &mut out);
                for e in &eit_secs {
                    eit.psi(e, &mut out);
                }
            }
            out.extend_from_slice(p);
        }
        out
    }

    fn pat(&self) -> Vec<u8> {
        let mut body = vec![0x00, 0x00, 0xE0, 0x10];
        for s in &self.services {
            body.extend_from_slice(&s.sid.to_be_bytes());
            body.extend_from_slice(&(0xE000 | s.pmt_pid).to_be_bytes());
        }
        build_section_flags(0x00, false, self.ts_id, 1, 0, 0, &body)
    }

    fn pmt(&self, s: &GenService) -> Vec<u8> {
        let pcr = if s.radio { s.audio_pid } else { s.video_pid };
        let mut body = Vec::new();
        body.extend_from_slice(&(0xE000 | pcr).to_be_bytes());
        body.extend_from_slice(&0xF000u16.to_be_bytes());
        if !s.radio {
            body.push(if s.hevc { 0x24 } else { 0x1B });
            body.extend_from_slice(&(0xE000 | s.video_pid).to_be_bytes());
            body.extend_from_slice(&0xF000u16.to_be_bytes());
        }
        body.push(0x0F);
        body.extend_from_slice(&(0xE000 | s.audio_pid).to_be_bytes());
        let lang = [0x0A, 4, b'p', b'o', b'l', 0];
        body.extend_from_slice(&(0xF000 | lang.len() as u16).to_be_bytes());
        body.extend_from_slice(&lang);
        build_section_flags(0x02, false, s.sid, 1, 0, 0, &body)
    }

    fn sdt(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&self.onid.to_be_bytes());
        body.push(0xFF);
        for s in &self.services {
            let mut d = Vec::new();
            let prov = dvb_str(&s.provider);
            let name = dvb_str(&s.name);
            d.push(0x48);
            d.push((3 + prov.len() + name.len()) as u8);
            d.push(if s.radio {
                0x02
            } else if s.hevc {
                0x1F
            } else {
                0x19
            });
            d.push(prov.len() as u8);
            d.extend_from_slice(&prov);
            d.push(name.len() as u8);
            d.extend_from_slice(&name);
            body.extend_from_slice(&s.sid.to_be_bytes());
            body.push(0xFC | 0x03);
            body.extend_from_slice(&(0x8000 | d.len() as u16).to_be_bytes());
            body.extend_from_slice(&d);
        }
        build_section(0x42, self.ts_id, 1, 0, 0, &body)
    }

    fn nit(&self) -> Vec<u8> {
        let mut body = Vec::new();
        let nn = dvb_str(&self.network_name);
        let mut nd = vec![0x40, nn.len() as u8];
        nd.extend_from_slice(&nn);
        body.extend_from_slice(&(0xF000 | nd.len() as u16).to_be_bytes());
        body.extend_from_slice(&nd);
        let mut lcn = vec![0x83, (self.services.len() * 4) as u8];
        for s in &self.services {
            lcn.extend_from_slice(&s.sid.to_be_bytes());
            lcn.extend_from_slice(&(0xFC00 | s.lcn).to_be_bytes());
        }
        let mut ts = Vec::new();
        ts.extend_from_slice(&self.ts_id.to_be_bytes());
        ts.extend_from_slice(&self.onid.to_be_bytes());
        ts.extend_from_slice(&(0xF000 | lcn.len() as u16).to_be_bytes());
        ts.extend_from_slice(&lcn);
        for (tsid, hz) in &self.other_muxes {
            let f = (hz / 10) as u32;
            let mut d = vec![0x5A, 11];
            d.extend_from_slice(&f.to_be_bytes());
            d.extend_from_slice(&[0x1F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
            ts.extend_from_slice(&tsid.to_be_bytes());
            ts.extend_from_slice(&self.onid.to_be_bytes());
            ts.extend_from_slice(&(0xF000 | d.len() as u16).to_be_bytes());
            ts.extend_from_slice(&d);
        }
        body.extend_from_slice(&(0xF000 | ts.len() as u16).to_be_bytes());
        body.extend_from_slice(&ts);
        build_section(0x40, 0x3001, 1, 0, 0, &body)
    }

    fn eit(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for s in &self.services {
            let evs: Vec<&GenEvent> = self.events.iter().filter(|e| e.sid == s.sid).collect();
            // p/f: the first two events
            for (num, e) in evs.iter().take(2).enumerate() {
                out.push(eit_section(
                    0x4E,
                    s.sid,
                    self.ts_id,
                    self.onid,
                    num as u8,
                    1,
                    &[e],
                ));
            }
            if !evs.is_empty() {
                out.push(eit_section(0x50, s.sid, self.ts_id, self.onid, 0, 0, &evs));
            }
        }
        out
    }
}

fn dvb_str(s: &str) -> Vec<u8> {
    // Non-ASCII text is encoded as ISO-8859-2 (selector 0x10 0x00 0x02), as many broadcasters do.
    if s.is_ascii() {
        return s.as_bytes().to_vec();
    }
    let (enc, _, _) = encoding_rs::ISO_8859_2.encode(s);
    let mut v = vec![0x10, 0x00, 0x02];
    v.extend_from_slice(&enc);
    v
}

fn to_bcd(v: i64) -> u8 {
    (((v / 10) << 4) | (v % 10)) as u8
}

fn mjd_bcd(t: i64) -> [u8; 5] {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let mjd = (days + 40587) as u16;
    [
        (mjd >> 8) as u8,
        mjd as u8,
        to_bcd(secs / 3600),
        to_bcd((secs / 60) % 60),
        to_bcd(secs % 60),
    ]
}

fn eit_section(
    tid: u8,
    sid: u16,
    tsid: u16,
    onid: u16,
    num: u8,
    last: u8,
    evs: &[&GenEvent],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&tsid.to_be_bytes());
    body.extend_from_slice(&onid.to_be_bytes());
    body.push(last); // segment_last_section_number
    body.push(tid);
    for e in evs {
        let title = dvb_str(&e.title);
        let summary = dvb_str(&e.summary);
        let mut d = vec![
            0x4D,
            (5 + title.len() + summary.len()) as u8,
            b'p',
            b'o',
            b'l',
            title.len() as u8,
        ];
        d.extend_from_slice(&title);
        d.push(summary.len() as u8);
        d.extend_from_slice(&summary);
        d.extend_from_slice(&[0x54, 2, 0x41, 0x00]);
        body.extend_from_slice(&e.event_id.to_be_bytes());
        body.extend_from_slice(&mjd_bcd(e.start));
        body.extend_from_slice(&[
            to_bcd(e.duration / 3600),
            to_bcd((e.duration / 60) % 60),
            to_bcd(e.duration % 60),
        ]);
        body.extend_from_slice(&(0x8000 | d.len() as u16).to_be_bytes());
        body.extend_from_slice(&d);
    }
    build_section(tid, sid, 1, num, last, &body)
}

fn tdt_section(t: i64) -> Vec<u8> {
    let mut s = vec![0x70, 0x70, 0x05];
    s.extend_from_slice(&mjd_bcd(t));
    s
}

fn video_frame(hevc: bool, key: bool, f: u64) -> Vec<u8> {
    let mut es = Vec::new();
    if hevc {
        es.extend_from_slice(&[0, 0, 0, 1, 0x46, 0x01, 0x50]); // AUD
        if key {
            es.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]); // VPS
            es.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01]); // SPS
            es.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF]); // IDR_W_RADL
        } else {
            es.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0]); // TRAIL_R
        }
    } else {
        es.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]); // AUD
        if key {
            es.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28]); // SPS
            es.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]); // PPS
            es.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR
        } else {
            es.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x02]);
        }
    }
    let size = if key { 1500 } else { 400 };
    es.extend(std::iter::repeat_n((f & 0x7F) as u8 | 1, size));
    es
}
