//! Splitting audio PES payloads into single frames (HTSP delivers one frame per packet)
//! and the frame durations needed for their timestamps.

use crate::ts::tables::EsKind;

/// One audio frame inside a PES payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub start: usize,
    pub len: usize,
    /// Frame duration in 90 kHz units.
    pub duration: u64,
    pub sample_rate: u32,
    pub channels: u32,
}

/// Parses the frame at the start of `b`; `None` when there is no valid header.
pub fn parse(kind: EsKind, b: &[u8]) -> Option<Frame> {
    match kind {
        EsKind::MpegAudio => mpeg_audio(b),
        EsKind::Ac3 | EsKind::Eac3 => ac3(b),
        EsKind::Aac => adts(b),
        _ => None,
    }
}

fn dur90k(samples: u64, rate: u32) -> u64 {
    if rate == 0 {
        0
    } else {
        samples * 90_000 / rate as u64
    }
}

fn mpeg_audio(b: &[u8]) -> Option<Frame> {
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (b[1] >> 3) & 3; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
    let layer = (b[1] >> 1) & 3; // 3 = I, 2 = II, 1 = III
    let br_idx = (b[2] >> 4) as usize;
    let sr_idx = ((b[2] >> 2) & 3) as usize;
    let pad = ((b[2] >> 1) & 1) as u32;
    if version == 1 || layer == 0 || br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None;
    }
    const V1L1: [u32; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const V1L2: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const V1L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2L1: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const V2L23: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let v1 = version == 3;
    let br = match (v1, layer) {
        (true, 3) => V1L1[br_idx],
        (true, 2) => V1L2[br_idx],
        (true, _) => V1L3[br_idx],
        (false, 3) => V2L1[br_idx],
        (false, _) => V2L23[br_idx],
    } * 1000;
    let sr = [
        [11025, 12000, 8000],
        [0, 0, 0],
        [22050, 24000, 16000],
        [44100, 48000, 32000],
    ][version as usize][sr_idx];
    let (len, samples) = match layer {
        3 => ((12 * br / sr + pad) * 4, 384),
        2 => (144 * br / sr + pad, 1152),
        _ if v1 => (144 * br / sr + pad, 1152),
        _ => (72 * br / sr + pad, 576),
    };
    let channels = if (b[3] >> 6) == 3 { 1 } else { 2 };
    Some(Frame {
        start: 0,
        len: len as usize,
        duration: dur90k(samples, sr),
        sample_rate: sr,
        channels,
    })
}

fn ac3(b: &[u8]) -> Option<Frame> {
    if b.len() < 7 || b[0] != 0x0B || b[1] != 0x77 {
        return None;
    }
    let bsid = b[5] >> 3;
    if bsid <= 10 {
        // AC-3
        let fscod = b[4] >> 6;
        let frmsizecod = (b[4] & 0x3F) as usize;
        const RATES: [u32; 19] = [
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
        ];
        let kbps = *RATES.get(frmsizecod / 2)?;
        let (sr, words) = match fscod {
            0 => (48_000, kbps * 2),
            1 => (44_100, kbps * 320 / 147 + (frmsizecod as u32 & 1)),
            2 => (32_000, kbps * 3),
            _ => return None,
        };
        let acmod = b[6] >> 5;
        let channels = [2, 1, 2, 3, 3, 4, 4, 5][acmod as usize];
        Some(Frame {
            start: 0,
            len: words as usize * 2,
            duration: dur90k(1536, sr),
            sample_rate: sr,
            channels,
        })
    } else {
        // E-AC-3
        let frmsiz = (((b[2] & 7) as usize) << 8) | b[3] as usize;
        let fscod = b[4] >> 6;
        let (sr, blocks) = if fscod == 3 {
            ([24_000, 22_050, 16_000, 0][((b[4] >> 4) & 3) as usize], 6)
        } else {
            (
                [48_000, 44_100, 32_000][fscod as usize],
                [1, 2, 3, 6][((b[4] >> 4) & 3) as usize],
            )
        };
        if sr == 0 {
            return None;
        }
        let acmod = (b[4] >> 1) & 7;
        let channels = [2, 1, 2, 3, 3, 4, 4, 5][acmod as usize];
        Some(Frame {
            start: 0,
            len: (frmsiz + 1) * 2,
            duration: dur90k(blocks * 256, sr),
            sample_rate: sr,
            channels,
        })
    }
}

/// E-AC-3 dependent substream (belongs to the preceding independent frame).
pub fn is_eac3_dependent(b: &[u8]) -> bool {
    b.len() > 5 && b[0] == 0x0B && b[1] == 0x77 && (b[5] >> 3) > 10 && (b[2] >> 6) == 1
}

fn adts(b: &[u8]) -> Option<Frame> {
    if b.len() < 7 || b[0] != 0xFF || b[1] & 0xF6 != 0xF0 {
        return None;
    }
    const SR: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let sr = *SR.get(((b[2] >> 2) & 0x0F) as usize)?;
    let channels = (((b[2] & 1) << 2) | (b[3] >> 6)) as u32;
    let len = (((b[3] & 3) as usize) << 11) | ((b[4] as usize) << 3) | (b[5] as usize >> 5);
    let blocks = (b[6] & 3) as u64 + 1;
    if len < 7 {
        return None;
    }
    Some(Frame {
        start: 0,
        len,
        duration: dur90k(1024 * blocks, sr),
        sample_rate: sr,
        channels: channels.max(1),
    })
}

/// Splits an audio payload into frames. Bytes before the first valid header are skipped;
/// an incomplete frame at the end is returned as the remainder.
pub fn split(kind: EsKind, data: &[u8]) -> (Vec<Frame>, usize) {
    let mut out: Vec<Frame> = Vec::new();
    let mut i = 0;
    while i < data.len() {
        match parse(kind, &data[i..]) {
            Some(f) if f.len > 0 => {
                if i + f.len > data.len() {
                    return (out, i);
                }
                if kind == EsKind::Eac3 && is_eac3_dependent(&data[i..]) {
                    if let Some(last) = out.last_mut() {
                        if last.start + last.len == i {
                            last.len += f.len;
                            i += f.len;
                            continue;
                        }
                    }
                }
                out.push(Frame { start: i, ..f });
                i += f.len;
            }
            // too short to hold a header: keep it for the next PES
            _ if data.len() - i < 8 => return (out, i),
            _ => i += 1,
        }
    }
    (out, data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpeg1_layer2_48k_192kbps() {
        // FF FD: MPEG-1 Layer II no CRC; C4 = 192 kbps, 48 kHz, no padding
        let mut f = vec![0xFF, 0xFD, 0xA4, 0x00];
        f.resize(576, 0);
        let fr = parse(EsKind::MpegAudio, &f).unwrap();
        assert_eq!(fr.len, 576);
        assert_eq!(fr.duration, 2160); // 1152 samples @ 48 kHz = 24 ms
        assert_eq!(fr.sample_rate, 48_000);
    }

    #[test]
    fn ac3_and_split() {
        // 48 kHz, frmsizecod 0x14 = 192 kbps -> 384 words = 768 bytes, bsid 8, acmod 2 (stereo)
        let mut a = vec![0x0B, 0x77, 0, 0, 0x14, 8 << 3, 2 << 5];
        a.resize(768, 0);
        let fr = parse(EsKind::Ac3, &a).unwrap();
        assert_eq!(fr.len, 768);
        assert_eq!(fr.duration, 2880); // 1536 samples = 32 ms
        let mut two = a.clone();
        two.extend_from_slice(&a);
        two.extend_from_slice(&[0x0B, 0x77]);
        let (frames, rest) = split(EsKind::Ac3, &two);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].start, 768);
        assert_eq!(rest, 1536);
    }

    #[test]
    fn eac3_frame() {
        // frmsiz 383 -> 768 bytes, fscod 0 (48 kHz), numblkscod 3 (6 blocks), bsid 16
        let mut e = vec![0x0B, 0x77, 0x01, 0x7F, 0x34, 16 << 3];
        e.resize(768, 0);
        let fr = parse(EsKind::Eac3, &e).unwrap();
        assert_eq!(fr.len, 768);
        assert_eq!(fr.duration, 2880);
    }

    #[test]
    fn adts_frame() {
        // 48 kHz (idx 3), 2 channels, frame length 300
        let len = 300usize;
        let f = [
            0xFF,
            0xF1,
            (1 << 6) | (3 << 2),
            (2 << 6) | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1F,
            0xFC,
        ];
        let mut b = f.to_vec();
        b.resize(len, 0);
        let fr = parse(EsKind::Aac, &b).unwrap();
        assert_eq!(
            (fr.len, fr.sample_rate, fr.channels, fr.duration),
            (300, 48_000, 2, 1920)
        );
    }
}
