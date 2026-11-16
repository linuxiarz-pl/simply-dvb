//! PSI/SI section assembly from TS packets and CRC32/MPEG-2.

use super::packet;

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04C1_1DB7
            } else {
                c << 1
            };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_crc_table();

pub fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = (crc << 8) ^ CRC_TABLE[(((crc >> 24) as u8) ^ b) as usize];
    }
    crc
}

/// Parsed section header with the data field (without CRC).
#[derive(Debug, Clone)]
pub struct Section {
    pub table_id: u8,
    pub syntax: bool,
    pub ext: u16,
    pub version: u8,
    pub current: bool,
    pub number: u8,
    pub last_number: u8,
    pub raw: Vec<u8>,
}

impl Section {
    /// Data between the long header (8 B) and the CRC.
    pub fn body(&self) -> &[u8] {
        if self.syntax {
            &self.raw[8..self.raw.len() - 4]
        } else {
            &self.raw[3..]
        }
    }

    pub fn parse(raw: Vec<u8>) -> Option<Section> {
        if raw.len() < 3 {
            return None;
        }
        let table_id = raw[0];
        let syntax = raw[1] & 0x80 != 0;
        let len = (((raw[1] & 0x0F) as usize) << 8) | raw[2] as usize;
        if raw.len() != len + 3 {
            return None;
        }
        if syntax {
            if raw.len() < 12 || crc32_mpeg(&raw) != 0 {
                return None;
            }
            Some(Section {
                table_id,
                syntax,
                ext: ((raw[3] as u16) << 8) | raw[4] as u16,
                version: (raw[5] >> 1) & 0x1F,
                current: raw[5] & 1 != 0,
                number: raw[6],
                last_number: raw[7],
                raw,
            })
        } else {
            Some(Section {
                table_id,
                syntax,
                ext: 0,
                version: 0,
                current: true,
                number: 0,
                last_number: 0,
                raw,
            })
        }
    }
}

/// Assembles sections from consecutive packets of one PID.
#[derive(Default)]
pub struct SectionAssembler {
    buf: Vec<u8>,
    active: bool,
    last_cc: Option<u8>,
}

const MAX_SECTION: usize = 4096 + 3;

impl SectionAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, pkt: &[u8]) -> Vec<Section> {
        let mut out = Vec::new();
        if packet::transport_error(pkt) {
            self.reset();
            return out;
        }
        let Some(pl) = packet::payload(pkt) else {
            return out;
        };
        let cc = packet::continuity(pkt);
        if let Some(last) = self.last_cc {
            if last == cc {
                return out; // duplikat
            }
            if (last + 1) & 0x0F != cc {
                self.reset();
            }
        }
        self.last_cc = Some(cc);
        if packet::pusi(pkt) {
            let ptr = pl[0] as usize;
            if 1 + ptr > pl.len() {
                self.reset();
                return out;
            }
            if self.active {
                self.buf.extend_from_slice(&pl[1..1 + ptr]);
                self.drain(&mut out);
            }
            self.buf.clear();
            self.buf.extend_from_slice(&pl[1 + ptr..]);
            self.active = true;
            self.drain(&mut out);
        } else if self.active {
            self.buf.extend_from_slice(pl);
            self.drain(&mut out);
        }
        out
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.active = false;
    }

    fn drain(&mut self, out: &mut Vec<Section>) {
        loop {
            if !self.active || self.buf.is_empty() {
                return;
            }
            if self.buf[0] == 0xFF {
                self.reset();
                return;
            }
            if self.buf.len() < 3 {
                return;
            }
            let len = ((((self.buf[1] & 0x0F) as usize) << 8) | self.buf[2] as usize) + 3;
            if len > MAX_SECTION {
                self.reset();
                return;
            }
            if self.buf.len() < len {
                return;
            }
            let raw: Vec<u8> = self.buf.drain(..len).collect();
            if let Some(s) = Section::parse(raw) {
                out.push(s);
            }
        }
    }
}

/// Builds a section with a long header and CRC.
pub fn build_section(
    table_id: u8,
    ext: u16,
    version: u8,
    number: u8,
    last: u8,
    body: &[u8],
) -> Vec<u8> {
    build_section_flags(table_id, true, ext, version, number, last, body)
}

pub fn build_section_flags(
    table_id: u8,
    private_bit: bool,
    ext: u16,
    version: u8,
    number: u8,
    last: u8,
    body: &[u8],
) -> Vec<u8> {
    let len = 5 + body.len() + 4;
    let mut s = Vec::with_capacity(len + 3);
    s.push(table_id);
    s.push(0x80 | if private_bit { 0x40 } else { 0 } | 0x30 | ((len >> 8) as u8 & 0x0F));
    s.push((len & 0xFF) as u8);
    s.push((ext >> 8) as u8);
    s.push((ext & 0xFF) as u8);
    s.push(0xC0 | ((version & 0x1F) << 1) | 1);
    s.push(number);
    s.push(last);
    s.extend_from_slice(body);
    let crc = crc32_mpeg(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::packet::Packetizer;

    #[test]
    fn crc_known_value() {
        // PAT with one program (1 -> PID 0x100), ts_id 1
        let s = build_section_flags(0x00, false, 1, 0, 0, 0, &[0x00, 0x01, 0xE1, 0x00]);
        assert_eq!(crc32_mpeg(&s), 0);
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_E6E7);
    }

    #[test]
    fn assemble_long_section_across_packets() {
        let body: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let sec = build_section(0x50, 0x1234, 3, 0, 0, &body);
        let mut ts = Vec::new();
        let mut p = Packetizer::new(0x12);
        p.psi(&sec, &mut ts);
        p.psi(&sec, &mut ts);
        let mut a = SectionAssembler::new();
        let mut got = Vec::new();
        for pkt in ts.chunks(188) {
            got.extend(a.push(pkt));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].ext, 0x1234);
        assert_eq!(got[0].version, 3);
        assert_eq!(got[0].body(), &body[..]);
    }

    #[test]
    fn cc_discontinuity_drops_partial() {
        let body = vec![7u8; 400];
        let sec = build_section(0x42, 1, 0, 0, 0, &body);
        let mut ts = Vec::new();
        let mut p = Packetizer::new(0x11);
        p.psi(&sec, &mut ts);
        let mut a = SectionAssembler::new();
        let pkts: Vec<&[u8]> = ts.chunks(188).collect();
        // skip the middle packet
        let mut got = Vec::new();
        got.extend(a.push(pkts[0]));
        got.extend(a.push(pkts[2]));
        assert!(got.is_empty());
    }

    #[test]
    fn corrupted_crc_rejected() {
        let mut sec = build_section(0x42, 1, 0, 0, 0, &[1, 2, 3, 4]);
        sec[9] ^= 0xFF;
        assert!(Section::parse(sec).is_none());
    }
}
