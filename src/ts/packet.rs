//! Low-level operations on MPEG-TS packets (188 B).

pub const TS_SIZE: usize = 188;
pub const SYNC: u8 = 0x47;
pub const NULL_PID: u16 = 0x1FFF;

#[inline]
pub fn pid(p: &[u8]) -> u16 {
    (((p[1] & 0x1F) as u16) << 8) | p[2] as u16
}

#[inline]
pub fn pusi(p: &[u8]) -> bool {
    p[1] & 0x40 != 0
}

#[inline]
pub fn transport_error(p: &[u8]) -> bool {
    p[1] & 0x80 != 0
}

#[inline]
pub fn scrambled(p: &[u8]) -> bool {
    p[3] & 0xC0 != 0
}

#[inline]
pub fn adaptation_control(p: &[u8]) -> u8 {
    (p[3] >> 4) & 0x03
}

#[inline]
pub fn continuity(p: &[u8]) -> u8 {
    p[3] & 0x0F
}

/// Returns the packet payload (after the header and adaptation field).
pub fn payload(p: &[u8]) -> Option<&[u8]> {
    let afc = adaptation_control(p);
    if afc & 1 == 0 {
        return None;
    }
    let mut off = 4usize;
    if afc & 2 != 0 {
        off += 1 + p[4] as usize;
    }
    if off >= TS_SIZE {
        return None;
    }
    Some(&p[off..TS_SIZE])
}

/// random_access_indicator flag from the adaptation field.
pub fn random_access(p: &[u8]) -> bool {
    adaptation_control(p) & 2 != 0 && p[4] > 0 && p[5] & 0x40 != 0
}

/// PCR in 27 MHz units.
pub fn pcr(p: &[u8]) -> Option<u64> {
    if adaptation_control(p) & 2 == 0 || p[4] < 7 || p[5] & 0x10 == 0 {
        return None;
    }
    let b = &p[6..12];
    let base = ((b[0] as u64) << 25)
        | ((b[1] as u64) << 17)
        | ((b[2] as u64) << 9)
        | ((b[3] as u64) << 1)
        | ((b[4] as u64) >> 7);
    let ext = (((b[4] & 1) as u64) << 8) | b[5] as u64;
    Some(base * 300 + ext)
}

/// Sets the continuity counter of the packet.
#[inline]
pub fn set_continuity(p: &mut [u8], cc: u8) {
    p[3] = (p[3] & 0xF0) | (cc & 0x0F);
}

/// Buffer aligning an arbitrary byte stream to TS packets.
#[derive(Default)]
pub struct Aligner {
    buf: Vec<u8>,
}

impl Aligner {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(TS_SIZE * 64),
        }
    }

    /// Appends data and calls `f` for every complete, synchronized packet.
    pub fn push<F: FnMut(&[u8])>(&mut self, data: &[u8], mut f: F) {
        // Fast path: empty buffer and aligned data.
        if self.buf.is_empty()
            && data.len().is_multiple_of(TS_SIZE)
            && data.chunks(TS_SIZE).all(|c| c[0] == SYNC)
        {
            for c in data.chunks(TS_SIZE) {
                f(c);
            }
            return;
        }
        self.buf.extend_from_slice(data);
        let mut i = 0usize;
        while i + TS_SIZE <= self.buf.len() {
            if self.buf[i] != SYNC {
                i += 1;
                continue;
            }
            // verify the next sync byte, if available
            if i + TS_SIZE < self.buf.len() && self.buf[i + TS_SIZE] != SYNC {
                i += 1;
                continue;
            }
            f(&self.buf[i..i + TS_SIZE]);
            i += TS_SIZE;
        }
        self.buf.drain(..i);
        if self.buf.len() > TS_SIZE * 1024 {
            self.buf.clear();
        }
    }
}

/// Builds TS packets carrying the given payload (e.g. a PSI section or PES).
/// `pusi_first` sets PUSI in the first packet. The last packet is
/// padded with an adaptation field (stuffing), as required for PES,
/// or with 0xFF bytes (for PSI, when `psi_stuffing`).
pub struct Packetizer {
    pub pid: u16,
    pub cc: u8,
}

impl Packetizer {
    pub fn new(pid: u16) -> Self {
        Self { pid, cc: 0 }
    }

    fn header(&mut self, pusi: bool, afc: u8) -> [u8; 4] {
        let h = [
            SYNC,
            (if pusi { 0x40 } else { 0 }) | ((self.pid >> 8) as u8 & 0x1F),
            (self.pid & 0xFF) as u8,
            (afc << 4) | (self.cc & 0x0F),
        ];
        self.cc = (self.cc + 1) & 0x0F;
        h
    }

    /// PSI section: pointer_field = 0, 0xFF padding.
    pub fn psi(&mut self, section: &[u8], out: &mut Vec<u8>) {
        let mut data = Vec::with_capacity(section.len() + 1);
        data.push(0);
        data.extend_from_slice(section);
        let mut first = true;
        for chunk in data.chunks(TS_SIZE - 4) {
            let h = self.header(first, 1);
            out.extend_from_slice(&h);
            out.extend_from_slice(chunk);
            out.extend(std::iter::repeat_n(0xFF, TS_SIZE - 4 - chunk.len()));
            first = false;
        }
    }

    /// PES with optional PCR and random access flag in the first packet.
    pub fn pes(&mut self, pes: &[u8], pcr: Option<u64>, rai: bool, out: &mut Vec<u8>) {
        let mut off = 0usize;
        let mut first = true;
        while off < pes.len() {
            let mut af: Vec<u8> = Vec::new();
            if first && (pcr.is_some() || rai) {
                let mut flags = 0u8;
                if rai {
                    flags |= 0x40;
                }
                af.push(flags);
                if let Some(pcr) = pcr {
                    af[0] |= 0x10;
                    let base = pcr / 300;
                    let ext = pcr % 300;
                    af.push((base >> 25) as u8);
                    af.push((base >> 17) as u8);
                    af.push((base >> 9) as u8);
                    af.push((base >> 1) as u8);
                    af.push((((base & 1) << 7) as u8) | 0x7E | ((ext >> 8) as u8 & 1));
                    af.push((ext & 0xFF) as u8);
                }
            }
            let remaining = pes.len() - off;
            let mut room = TS_SIZE - 4 - if af.is_empty() { 0 } else { 1 + af.len() };
            if remaining < room {
                // stuffing needed in the adaptation field
                let need = room - remaining;
                if af.is_empty() {
                    // adaptation field: length byte (+ flags if need > 1)
                    if need == 1 {
                        // length=0 only
                        let h = self.header(first, 3);
                        out.extend_from_slice(&h);
                        out.push(0);
                        out.extend_from_slice(&pes[off..]);
                        return;
                    }
                    af.push(0);
                    af.extend(std::iter::repeat_n(0xFF, need - 2));
                } else {
                    af.extend(std::iter::repeat_n(0xFF, need));
                }
                room = remaining;
            }
            let afc = if af.is_empty() { 1 } else { 3 };
            let h = self.header(first, afc);
            out.extend_from_slice(&h);
            if !af.is_empty() {
                out.push(af.len() as u8);
                out.extend_from_slice(&af);
            }
            out.extend_from_slice(&pes[off..off + room]);
            off += room;
            first = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetizer_pes_roundtrip_sizes() {
        let mut p = Packetizer::new(0x100);
        let mut out = Vec::new();
        let pes: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        p.pes(&pes, Some(27_000_000), true, &mut out);
        assert_eq!(out.len() % TS_SIZE, 0);
        let mut collected = Vec::new();
        for (i, pkt) in out.chunks(TS_SIZE).enumerate() {
            assert_eq!(pkt[0], SYNC);
            assert_eq!(pid(pkt), 0x100);
            assert_eq!(pusi(pkt), i == 0);
            if i == 0 {
                assert!(random_access(pkt));
                assert_eq!(pcr(pkt), Some(27_000_000));
            }
            collected.extend_from_slice(payload(pkt).unwrap());
        }
        assert_eq!(collected, pes);
    }

    #[test]
    fn packetizer_handles_all_tail_sizes() {
        for len in 1..400usize {
            let mut p = Packetizer::new(0x101);
            let mut out = Vec::new();
            let pes = vec![0xABu8; len];
            p.pes(&pes, None, false, &mut out);
            assert_eq!(out.len() % TS_SIZE, 0, "len {len}");
            let total: usize = out
                .chunks(TS_SIZE)
                .map(|c| payload(c).map_or(0, |p| p.len()))
                .sum();
            assert_eq!(total, len, "len {len}");
        }
    }

    #[test]
    fn aligner_resyncs() {
        let mut p = Packetizer::new(0x42);
        let mut ts = Vec::new();
        for _ in 0..5 {
            p.pes(&[1u8; 100], None, false, &mut ts);
        }
        let mut data = vec![0x00, 0x13, 0x47];
        data.extend_from_slice(&ts);
        let mut a = Aligner::new();
        let mut n = 0;
        for chunk in data.chunks(77) {
            a.push(chunk, |pkt| {
                assert_eq!(pid(pkt), 0x42);
                n += 1;
            });
        }
        assert!(n >= 4);
    }
}
