//! PSI/SI tables: PAT, PMT, SDT, NIT, EIT, TDT/TOT.

use super::psi::Section;
use super::text;
use serde::{Deserialize, Serialize};

pub const PID_PAT: u16 = 0x0000;
pub const PID_NIT: u16 = 0x0010;
pub const PID_SDT: u16 = 0x0011;
pub const PID_EIT: u16 = 0x0012;
pub const PID_TDT: u16 = 0x0014;

pub type Descriptor = (u8, Vec<u8>);

pub fn descriptors(mut d: &[u8]) -> Vec<Descriptor> {
    let mut out = Vec::new();
    while d.len() >= 2 {
        let tag = d[0];
        let len = d[1] as usize;
        if d.len() < 2 + len {
            break;
        }
        out.push((tag, d[2..2 + len].to_vec()));
        d = &d[2 + len..];
    }
    out
}

fn u16be(b: &[u8]) -> u16 {
    ((b[0] as u16) << 8) | b[1] as u16
}

// ---------------------------------------------------------------- PAT

#[derive(Debug, Clone, PartialEq)]
pub struct Pat {
    pub ts_id: u16,
    /// (program_number, pmt_pid); program 0 = NIT
    pub programs: Vec<(u16, u16)>,
}

pub fn parse_pat(s: &Section) -> Option<Pat> {
    if s.table_id != 0x00 {
        return None;
    }
    let programs = s
        .body()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| (u16be(c), u16be(&c[2..]) & 0x1FFF))
        .collect();
    Some(Pat {
        ts_id: s.ext,
        programs,
    })
}

// ---------------------------------------------------------------- PMT

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EsKind {
    Mpeg2Video,
    H264,
    Hevc,
    MpegAudio,
    Aac,
    AacLatm,
    Ac3,
    Eac3,
    Subtitle,
    Teletext,
    Other,
}

impl EsKind {
    pub fn is_video(self) -> bool {
        matches!(self, EsKind::Mpeg2Video | EsKind::H264 | EsKind::Hevc)
    }
    pub fn is_audio(self) -> bool {
        matches!(
            self,
            EsKind::MpegAudio | EsKind::Aac | EsKind::AacLatm | EsKind::Ac3 | EsKind::Eac3
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            EsKind::Mpeg2Video => "MPEG-2",
            EsKind::H264 => "H.264",
            EsKind::Hevc => "HEVC",
            EsKind::MpegAudio => "MP2",
            EsKind::Aac => "AAC",
            EsKind::AacLatm => "AAC-LATM",
            EsKind::Ac3 => "AC-3",
            EsKind::Eac3 => "E-AC-3",
            EsKind::Subtitle => "DVB-SUB",
            EsKind::Teletext => "Teletext",
            EsKind::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PmtStream {
    pub stream_type: u8,
    pub pid: u16,
    pub kind: EsKind,
    pub lang: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pmt {
    pub program: u16,
    pub pcr_pid: u16,
    pub streams: Vec<PmtStream>,
    pub scrambled: bool,
}

fn classify(stream_type: u8, descs: &[Descriptor]) -> EsKind {
    match stream_type {
        0x01 | 0x02 => EsKind::Mpeg2Video,
        0x1B => EsKind::H264,
        0x24 => EsKind::Hevc,
        0x03 | 0x04 => EsKind::MpegAudio,
        0x0F => EsKind::Aac,
        0x11 => EsKind::AacLatm,
        0x81 => EsKind::Ac3,
        0x87 => EsKind::Eac3,
        0x06 => {
            for (tag, _) in descs {
                match tag {
                    0x6A => return EsKind::Ac3,
                    0x7A => return EsKind::Eac3,
                    0x7C => return EsKind::Aac,
                    0x59 => return EsKind::Subtitle,
                    0x56 => return EsKind::Teletext,
                    _ => {}
                }
            }
            EsKind::Other
        }
        _ => EsKind::Other,
    }
}

pub fn parse_pmt(s: &Section) -> Option<Pmt> {
    if s.table_id != 0x02 {
        return None;
    }
    let b = s.body();
    if b.len() < 4 {
        return None;
    }
    let pcr_pid = u16be(b) & 0x1FFF;
    let pil = (u16be(&b[2..]) & 0x0FFF) as usize;
    if b.len() < 4 + pil {
        return None;
    }
    let mut scrambled = descriptors(&b[4..4 + pil]).iter().any(|(t, _)| *t == 0x09);
    let mut d = &b[4 + pil..];
    let mut streams = Vec::new();
    while d.len() >= 5 {
        let st = d[0];
        let pid = u16be(&d[1..]) & 0x1FFF;
        let il = (u16be(&d[3..]) & 0x0FFF) as usize;
        if d.len() < 5 + il {
            break;
        }
        let descs = descriptors(&d[5..5 + il]);
        if descs.iter().any(|(t, _)| *t == 0x09) {
            scrambled = true;
        }
        let lang = descs
            .iter()
            .find(|(t, v)| *t == 0x0A && v.len() >= 3)
            .map(|(_, v)| String::from_utf8_lossy(&v[0..3]).to_string())
            .or_else(|| {
                descs
                    .iter()
                    .find(|(t, v)| (*t == 0x59 || *t == 0x56) && v.len() >= 3)
                    .map(|(_, v)| String::from_utf8_lossy(&v[0..3]).to_string())
            });
        streams.push(PmtStream {
            stream_type: st,
            pid,
            kind: classify(st, &descs),
            lang,
        });
        d = &d[5 + il..];
    }
    Some(Pmt {
        program: s.ext,
        pcr_pid,
        streams,
        scrambled,
    })
}

// ---------------------------------------------------------------- SDT

#[derive(Debug, Clone, PartialEq)]
pub struct SdtService {
    pub service_id: u16,
    pub service_type: u8,
    pub provider: String,
    pub name: String,
    pub free_ca: bool,
    pub eit_schedule: bool,
    pub eit_pf: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sdt {
    pub actual: bool,
    pub ts_id: u16,
    pub onid: u16,
    pub services: Vec<SdtService>,
}

pub fn parse_sdt(s: &Section) -> Option<Sdt> {
    if s.table_id != 0x42 && s.table_id != 0x46 {
        return None;
    }
    let b = s.body();
    if b.len() < 3 {
        return None;
    }
    let onid = u16be(b);
    let mut d = &b[3..];
    let mut services = Vec::new();
    while d.len() >= 5 {
        let sid = u16be(d);
        let eit_schedule = d[2] & 0x02 != 0;
        let eit_pf = d[2] & 0x01 != 0;
        let free_ca = d[3] & 0x10 != 0;
        let dl = (u16be(&d[3..]) & 0x0FFF) as usize;
        if d.len() < 5 + dl {
            break;
        }
        let mut svc = SdtService {
            service_id: sid,
            service_type: 0,
            provider: String::new(),
            name: String::new(),
            free_ca,
            eit_schedule,
            eit_pf,
        };
        for (tag, v) in descriptors(&d[5..5 + dl]) {
            if tag == 0x48 && v.len() >= 3 {
                svc.service_type = v[0];
                let pl = v[1] as usize;
                if v.len() > 2 + pl {
                    svc.provider = text::decode(&v[2..2 + pl]);
                    let nl = v[2 + pl] as usize;
                    let start = 3 + pl;
                    if v.len() >= start + nl {
                        svc.name = text::decode(&v[start..start + nl]);
                    }
                }
            }
        }
        services.push(svc);
        d = &d[5 + dl..];
    }
    Some(Sdt {
        actual: s.table_id == 0x42,
        ts_id: s.ext,
        onid,
        services,
    })
}

/// DVB service type classification.
pub fn service_kind(service_type: u8) -> &'static str {
    match service_type {
        0x01 | 0x11 | 0x16 | 0x19 | 0x1F | 0x20 => "tv",
        0x02 | 0x0A => "radio",
        0x0C | 0x10 => "data",
        _ => "other",
    }
}

// ---------------------------------------------------------------- NIT

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NitTs {
    pub ts_id: u16,
    pub onid: u16,
    /// (service_id, lcn, visible)
    pub lcn: Vec<(u16, u16, bool)>,
    pub frequency_hz: Option<u64>,
    pub bandwidth_hz: Option<u32>,
    pub t2_plp: Option<u8>,
    /// DVB-C: (symbol rate sym/s, modulation e.g. "qam256")
    pub cable: Option<(u32, Option<&'static str>)>,
}

/// BCD number of `digits` digits (most significant first).
pub fn bcd_digits(b: &[u8], digits: usize) -> u64 {
    let mut v = 0u64;
    for i in 0..digits {
        let byte = b[i / 2];
        let d = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
        v = v * 10 + (d.min(9)) as u64;
    }
    v
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Nit {
    pub network_id: u16,
    pub network_name: String,
    pub transports: Vec<NitTs>,
}

pub fn parse_nit(s: &Section) -> Option<Nit> {
    if s.table_id != 0x40 && s.table_id != 0x41 {
        return None;
    }
    let b = s.body();
    if b.len() < 2 {
        return None;
    }
    let mut nit = Nit {
        network_id: s.ext,
        ..Default::default()
    };
    let ndl = (u16be(b) & 0x0FFF) as usize;
    if b.len() < 2 + ndl + 2 {
        return None;
    }
    for (tag, v) in descriptors(&b[2..2 + ndl]) {
        if tag == 0x40 {
            nit.network_name = text::decode(&v);
        }
    }
    let tll = (u16be(&b[2 + ndl..]) & 0x0FFF) as usize;
    let mut d = &b[4 + ndl..(4 + ndl + tll).min(b.len())];
    while d.len() >= 6 {
        let ts_id = u16be(d);
        let onid = u16be(&d[2..]);
        let tdl = (u16be(&d[4..]) & 0x0FFF) as usize;
        if d.len() < 6 + tdl {
            break;
        }
        let mut t = NitTs {
            ts_id,
            onid,
            ..Default::default()
        };
        for (tag, v) in descriptors(&d[6..6 + tdl]) {
            match tag {
                0x83 | 0x87 => {
                    if tag == 0x87 {
                        // LCN v2: channel_list_id, name, country, loop
                        if v.len() < 2 {
                            continue;
                        }
                        let nl = v[1] as usize;
                        let off = 2 + nl + 3 + 1;
                        if v.len() < off {
                            continue;
                        }
                        for c in v[off..].as_chunks::<4>().0 {
                            t.lcn
                                .push((u16be(c), u16be(&c[2..]) & 0x03FF, c[2] & 0x80 != 0));
                        }
                    } else {
                        for c in v.as_chunks::<4>().0 {
                            t.lcn
                                .push((u16be(c), u16be(&c[2..]) & 0x03FF, c[2] & 0x80 != 0));
                        }
                    }
                }
                0x5A if v.len() >= 5 => {
                    let f = u32::from_be_bytes([v[0], v[1], v[2], v[3]]) as u64;
                    t.frequency_hz = Some(f * 10);
                    t.bandwidth_hz = Some(match v[4] >> 5 {
                        0 => 8_000_000,
                        1 => 7_000_000,
                        2 => 6_000_000,
                        3 => 5_000_000,
                        _ => 8_000_000,
                    });
                }
                0x44 if v.len() >= 11 => {
                    // cable_delivery_system_descriptor: frequency XXXX.XXXX MHz, SR XXX.XXXX Msym/s
                    t.frequency_hz = Some(bcd_digits(&v[0..4], 8) * 100);
                    let sr = bcd_digits(&v[7..11], 7) * 100;
                    let m = match v[6] {
                        1 => Some("qam16"),
                        2 => Some("qam32"),
                        3 => Some("qam64"),
                        4 => Some("qam128"),
                        5 => Some("qam256"),
                        _ => None,
                    };
                    t.cable = Some((sr as u32, m));
                    t.bandwidth_hz = Some(8_000_000);
                }
                0x7F if v.len() >= 2 && v[0] == 0x04 => {
                    t.t2_plp = Some(v[1]);
                }
                _ => {}
            }
        }
        nit.transports.push(t);
        d = &d[6 + tdl..];
    }
    Some(nit)
}

// ---------------------------------------------------------------- EIT

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EitEvent {
    pub event_id: u16,
    pub start: i64,
    pub duration: i64,
    pub title: String,
    pub summary: String,
    pub description: String,
    pub lang: String,
    pub genre: Option<u8>,
    pub rating: Option<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Eit {
    pub table_id: u8,
    pub service_id: u16,
    pub ts_id: u16,
    pub onid: u16,
    pub events: Vec<EitEvent>,
}

fn bcd(b: u8) -> i64 {
    ((b >> 4) as i64) * 10 + (b & 0x0F) as i64
}

/// MJD + BCD (UTC) -> seconds since the Unix epoch.
pub fn mjd_bcd_to_unix(b: &[u8]) -> Option<i64> {
    if b.len() < 5 || b.iter().all(|&x| x == 0xFF) {
        return None;
    }
    let mjd = u16be(b) as i64;
    let days = mjd - 40587;
    Some(days * 86400 + bcd(b[2]) * 3600 + bcd(b[3]) * 60 + bcd(b[4]))
}

pub fn bcd_duration(b: &[u8]) -> i64 {
    bcd(b[0]) * 3600 + bcd(b[1]) * 60 + bcd(b[2])
}

pub fn parse_eit(s: &Section) -> Option<Eit> {
    if !(0x4E..=0x6F).contains(&s.table_id) {
        return None;
    }
    let b = s.body();
    if b.len() < 6 {
        return None;
    }
    let ts_id = u16be(b);
    let onid = u16be(&b[2..]);
    let mut d = &b[6..];
    let mut events = Vec::new();
    while d.len() >= 12 {
        let event_id = u16be(d);
        let start = mjd_bcd_to_unix(&d[2..7]);
        let duration = bcd_duration(&d[7..10]);
        let dl = (u16be(&d[10..]) & 0x0FFF) as usize;
        if d.len() < 12 + dl {
            break;
        }
        let mut ev = EitEvent {
            event_id,
            start: start.unwrap_or(0),
            duration,
            title: String::new(),
            summary: String::new(),
            description: String::new(),
            lang: String::new(),
            genre: None,
            rating: None,
        };
        let mut ext_text: Vec<u8> = Vec::new();
        let mut ext_items: Vec<(String, String)> = Vec::new();
        for (tag, v) in descriptors(&d[12..12 + dl]) {
            match tag {
                0x4D if v.len() >= 5 => {
                    if ev.lang.is_empty() || ev.title.is_empty() {
                        ev.lang = String::from_utf8_lossy(&v[0..3]).to_string();
                    }
                    let nl = v[3] as usize;
                    if v.len() > 4 + nl {
                        let title = text::decode(&v[4..4 + nl]);
                        let tl = v[4 + nl] as usize;
                        let st = 5 + nl;
                        let summary = if v.len() >= st + tl {
                            text::decode(&v[st..st + tl])
                        } else {
                            String::new()
                        };
                        if ev.title.is_empty() {
                            ev.title = title;
                            ev.summary = summary;
                        }
                    }
                }
                0x4E if v.len() >= 6 => {
                    let il = v[4] as usize;
                    if v.len() < 5 + il + 1 {
                        continue;
                    }
                    let mut items = &v[5..5 + il];
                    while items.len() >= 2 {
                        let dl = items[0] as usize;
                        if items.len() < 1 + dl + 1 {
                            break;
                        }
                        let desc = text::decode(&items[1..1 + dl]);
                        let il2 = items[1 + dl] as usize;
                        if items.len() < 2 + dl + il2 {
                            break;
                        }
                        let item = text::decode(&items[2 + dl..2 + dl + il2]);
                        ext_items.push((desc, item));
                        items = &items[2 + dl + il2..];
                    }
                    let tl = v[5 + il] as usize;
                    let ts = 6 + il;
                    if v.len() >= ts + tl {
                        // Join text fragments raw (the encoding selector is only in the first one)
                        let chunk = &v[ts..ts + tl];
                        if ext_text.is_empty() {
                            ext_text.extend_from_slice(chunk);
                        } else {
                            let skip = selector_len(chunk);
                            ext_text.extend_from_slice(&chunk[skip..]);
                        }
                    }
                }
                0x54 if !v.is_empty() => {
                    ev.genre = Some(v[0]);
                }
                0x55 if v.len() >= 4 => {
                    let r = v[3];
                    if (1..=0x0F).contains(&r) {
                        ev.rating = Some(r + 3);
                    }
                }
                _ => {}
            }
        }
        let mut desc = text::decode(&ext_text);
        for (k, v) in ext_items {
            if !desc.is_empty() {
                desc.push('\n');
            }
            desc.push_str(&format!("{k}: {v}"));
        }
        ev.description = desc;
        events.push(ev);
        d = &d[12 + dl..];
    }
    Some(Eit {
        table_id: s.table_id,
        service_id: s.ext,
        ts_id,
        onid,
        events,
    })
}

fn selector_len(b: &[u8]) -> usize {
    match b.first() {
        Some(0x10) => 3.min(b.len()),
        Some(0x1F) => 2.min(b.len()),
        Some(x) if *x < 0x20 => 1,
        _ => 0,
    }
}

/// EPG genre name (ETSI EN 300 468, table 29) – XMLTV category.
pub fn genre_name(g: u8) -> Option<&'static str> {
    Some(match g >> 4 {
        0x1 => "Movie / Drama",
        0x2 => "News / Current affairs",
        0x3 => "Show / Game show",
        0x4 => "Sport",
        0x5 => "Children's / Youth",
        0x6 => "Music / Ballet / Dance",
        0x7 => "Arts / Culture",
        0x8 => "Social / Political issues / Economics",
        0x9 => "Education / Science / Factual topics",
        0xA => "Leisure hobbies",
        0xB => "Special characteristics",
        _ => return None,
    })
}

// ---------------------------------------------------------------- TDT/TOT

pub fn parse_tdt(s: &Section) -> Option<i64> {
    if s.table_id != 0x70 && s.table_id != 0x73 {
        return None;
    }
    mjd_bcd_to_unix(&s.raw[3..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mjd_conversion() {
        // ETSI example: 93/10/13 12:45:00 -> MJD 0xC079
        let t = mjd_bcd_to_unix(&[0xC0, 0x79, 0x12, 0x45, 0x00]).unwrap();
        assert_eq!(t, 750_516_300);
        assert_eq!(bcd_duration(&[0x01, 0x45, 0x30]), 6330);
    }

    #[test]
    fn cable_delivery_descriptor() {
        // 346,000 MHz, QAM-256, 6,900 Msym/s
        let d = [
            0x03, 0x46, 0x00, 0x00, 0xFF, 0xF0, 0x05, 0x00, 0x69, 0x00, 0x0F,
        ];
        assert_eq!(bcd_digits(&d[0..4], 8) * 100, 346_000_000);
        assert_eq!(bcd_digits(&d[7..11], 7) * 100, 6_900_000);
    }

    #[test]
    fn service_kinds() {
        assert_eq!(service_kind(0x19), "tv");
        assert_eq!(service_kind(0x1F), "tv");
        assert_eq!(service_kind(0x02), "radio");
    }
}
