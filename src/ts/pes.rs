//! PES headers: PTS and keyframe detection.

use super::tables::EsKind;

/// PTS (90 kHz) from the PES start, if present.
pub fn pts(pes: &[u8]) -> Option<u64> {
    if pes.len() < 14 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    let sid = pes[3];
    // streams without the extended header
    if matches!(sid, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xFF | 0xF2 | 0xF8) {
        return None;
    }
    if pes[7] & 0x80 == 0 {
        return None;
    }
    let p = &pes[9..14];
    Some(
        (((p[0] >> 1) & 0x07) as u64) << 30
            | (p[1] as u64) << 22
            | ((p[2] >> 1) as u64) << 15
            | (p[3] as u64) << 7
            | (p[4] >> 1) as u64,
    )
}

/// DTS (90 kHz) from the PES start, if present (otherwise the PTS is the DTS).
pub fn dts(pes: &[u8]) -> Option<u64> {
    if pes.len() < 19 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 || pes[7] & 0xC0 != 0xC0 {
        return None;
    }
    let p = &pes[14..19];
    Some(
        (((p[0] >> 1) & 0x07) as u64) << 30
            | (p[1] as u64) << 22
            | ((p[2] >> 1) as u64) << 15
            | (p[3] as u64) << 7
            | (p[4] >> 1) as u64,
    )
}

/// PES header length (ES data offset).
pub fn header_len(pes: &[u8]) -> Option<usize> {
    if pes.len() < 9 || pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
        return None;
    }
    Some(9 + pes[8] as usize)
}

/// Checks whether the first PES fragment contains the start of a keyframe.
pub fn is_keyframe(kind: EsKind, pes: &[u8]) -> bool {
    let Some(h) = header_len(pes) else {
        return false;
    };
    if h >= pes.len() {
        return false;
    }
    let es = &pes[h..];
    let mut i = 0usize;
    while i + 4 <= es.len() {
        if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
            let b = es[i + 3];
            match kind {
                EsKind::H264 => {
                    let t = b & 0x1F;
                    if t == 5 || t == 7 {
                        return true;
                    }
                }
                EsKind::Hevc => {
                    let t = (b >> 1) & 0x3F;
                    if (16..=21).contains(&t) || (32..=34).contains(&t) {
                        return true;
                    }
                }
                EsKind::Mpeg2Video => {
                    if b == 0xB3 {
                        return true;
                    }
                }
                _ => return false,
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Encodes a PTS/DTS timestamp (5 bytes).
pub fn encode_ts(prefix: u8, ts: u64) -> [u8; 5] {
    [
        (prefix << 4) | ((((ts >> 30) & 0x07) as u8) << 1) | 1,
        ((ts >> 22) & 0xFF) as u8,
        ((((ts >> 15) & 0x7F) as u8) << 1) | 1,
        ((ts >> 7) & 0xFF) as u8,
        (((ts & 0x7F) as u8) << 1) | 1,
    ]
}

/// Builds a PES with PTS only.
pub fn build_pes(stream_id: u8, pts: u64, es: &[u8]) -> Vec<u8> {
    let mut v = vec![0, 0, 1, stream_id];
    let len = 3 + 5 + es.len();
    let l = if len > 0xFFFF || (0xE0..=0xEF).contains(&stream_id) {
        0
    } else {
        len
    };
    v.extend_from_slice(&(l as u16).to_be_bytes());
    v.push(0x80);
    v.push(0x80);
    v.push(5);
    v.extend_from_slice(&encode_ts(0x2, pts));
    v.extend_from_slice(es);
    v
}

/// PTS difference accounting for 33-bit wraparound.
pub fn pts_diff(a: u64, b: u64) -> i64 {
    const WRAP: i64 = 1 << 33;
    let mut d = b as i64 - a as i64;
    if d < -WRAP / 2 {
        d += WRAP;
    } else if d > WRAP / 2 {
        d -= WRAP;
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pts_roundtrip() {
        for v in [0u64, 1, 90_000, (1 << 33) - 1, 123_456_789] {
            let pes = build_pes(0xE0, v, &[0, 0, 0, 1, 0x65]);
            assert_eq!(pts(&pes), Some(v));
        }
    }

    #[test]
    fn keyframes() {
        let idr = build_pes(0xE0, 0, &[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 0x42]);
        assert!(is_keyframe(EsKind::H264, &idr));
        let p = build_pes(0xE0, 0, &[0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x41, 0x9A]);
        assert!(!is_keyframe(EsKind::H264, &p));
        // HEVC: AUD (35) + VPS (32)
        let h = build_pes(
            0xE0,
            0,
            &[0, 0, 0, 1, 0x46, 0x01, 0x10, 0, 0, 0, 1, 0x40, 0x01],
        );
        assert!(is_keyframe(EsKind::Hevc, &h));
    }

    #[test]
    fn wrap_diff() {
        assert_eq!(pts_diff((1 << 33) - 100, 50), 150);
        assert_eq!(pts_diff(100, 50), -50);
    }
}
