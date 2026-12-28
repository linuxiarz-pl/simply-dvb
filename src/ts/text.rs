//! DVB string decoding (ETSI EN 300 468, annex A).

use unicode_normalization::UnicodeNormalization;

/// Decodes a DVB string to UTF-8.
pub fn decode(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let b = bytes[0];
    let s = match b {
        0x20..=0xFF => iso6937(bytes),
        0x01..=0x0B => iso8859(4 + b as u16, &bytes[1..]),
        0x10 => {
            if bytes.len() < 3 {
                return String::new();
            }
            let n = ((bytes[1] as u16) << 8) | bytes[2] as u16;
            iso8859(n, &bytes[3..])
        }
        0x11 => ucs2(&bytes[1..]),
        0x13 => encoding_rs::GBK
            .decode_without_bom_handling(&bytes[1..])
            .0
            .into_owned(),
        0x14 => encoding_rs::BIG5
            .decode_without_bom_handling(&bytes[1..])
            .0
            .into_owned(),
        0x15 => utf8(&bytes[1..]),
        0x1F => {
            if bytes.len() < 2 {
                String::new()
            } else {
                iso6937(&bytes[2..])
            }
        }
        _ => iso6937(&bytes[1..]),
    };
    clean(&s)
}

fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{86}' | '\u{87}' | '\u{E086}' | '\u{E087}' => {}
            '\u{8A}' | '\u{E08A}' => out.push('\n'),
            '\u{80}'..='\u{9F}' | '\u{E080}'..='\u{E09F}' => {}
            '\0' => {}
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

fn utf8(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ucs2(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| ((c[0] as u16) << 8) | c[1] as u16)
        .collect();
    String::from_utf16_lossy(&units)
}

fn iso8859(n: u16, b: &[u8]) -> String {
    // Control codes 0x80-0x9F are kept as-is (clean() removes them).
    let enc = match n {
        1 => None,
        2 => Some(encoding_rs::ISO_8859_2),
        3 => Some(encoding_rs::ISO_8859_3),
        4 => Some(encoding_rs::ISO_8859_4),
        5 => Some(encoding_rs::ISO_8859_5),
        6 => Some(encoding_rs::ISO_8859_6),
        7 => Some(encoding_rs::ISO_8859_7),
        8 => Some(encoding_rs::ISO_8859_8),
        9 => Some(encoding_rs::WINDOWS_1254),
        10 => Some(encoding_rs::ISO_8859_10),
        11 => Some(encoding_rs::WINDOWS_874),
        13 => Some(encoding_rs::ISO_8859_13),
        14 => Some(encoding_rs::ISO_8859_14),
        15 => Some(encoding_rs::ISO_8859_15),
        16 => Some(encoding_rs::ISO_8859_16),
        _ => None,
    };
    match enc {
        None => b.iter().map(|&c| c as char).collect(),
        Some(e) => {
            let mut out = String::with_capacity(b.len());
            // decode in chunks to preserve the 0x80-0x9F control bytes
            let mut start = 0;
            for (i, &c) in b.iter().enumerate() {
                if (0x80..=0x9F).contains(&c) {
                    out.push_str(&e.decode_without_bom_handling(&b[start..i]).0);
                    out.push(c as char);
                    start = i + 1;
                }
            }
            out.push_str(&e.decode_without_bom_handling(&b[start..]).0);
            out
        }
    }
}

fn iso6937_upper(c: u8) -> Option<char> {
    Some(match c {
        0xA0 => '\u{A0}',
        0xA1 => '¡',
        0xA2 => '¢',
        0xA3 => '£',
        0xA4 => '€',
        0xA5 => '¥',
        0xA7 => '§',
        0xA8 => '¤',
        0xA9 => '‘',
        0xAA => '“',
        0xAB => '«',
        0xAC => '←',
        0xAD => '↑',
        0xAE => '→',
        0xAF => '↓',
        0xB0 => '°',
        0xB1 => '±',
        0xB2 => '²',
        0xB3 => '³',
        0xB4 => '×',
        0xB5 => 'µ',
        0xB6 => '¶',
        0xB7 => '·',
        0xB8 => '÷',
        0xB9 => '’',
        0xBA => '”',
        0xBB => '»',
        0xBC => '¼',
        0xBD => '½',
        0xBE => '¾',
        0xBF => '¿',
        0xD0 => '―',
        0xD1 => '¹',
        0xD2 => '®',
        0xD3 => '©',
        0xD4 => '™',
        0xD5 => '♪',
        0xD6 => '¬',
        0xD7 => '¦',
        0xDC => '⅛',
        0xDD => '⅜',
        0xDE => '⅝',
        0xDF => '⅞',
        0xE0 => 'Ω',
        0xE1 => 'Æ',
        0xE2 => 'Đ',
        0xE3 => 'ª',
        0xE4 => 'Ħ',
        0xE6 => 'Ĳ',
        0xE7 => 'Ŀ',
        0xE8 => 'Ł',
        0xE9 => 'Ø',
        0xEA => 'Œ',
        0xEB => 'º',
        0xEC => 'Þ',
        0xED => 'Ŧ',
        0xEE => 'Ŋ',
        0xEF => 'ŉ',
        0xF0 => 'ĸ',
        0xF1 => 'æ',
        0xF2 => 'đ',
        0xF3 => 'ð',
        0xF4 => 'ħ',
        0xF5 => 'ı',
        0xF6 => 'ĳ',
        0xF7 => 'ŀ',
        0xF8 => 'ł',
        0xF9 => 'ø',
        0xFA => 'œ',
        0xFB => 'ß',
        0xFC => 'þ',
        0xFD => 'ŧ',
        0xFE => 'ŋ',
        0xFF => '\u{AD}',
        _ => return None,
    })
}

fn combining(c: u8) -> Option<char> {
    Some(match c {
        0xC1 => '\u{300}',
        0xC2 => '\u{301}',
        0xC3 => '\u{302}',
        0xC4 => '\u{303}',
        0xC5 => '\u{304}',
        0xC6 => '\u{306}',
        0xC7 => '\u{307}',
        0xC8 => '\u{308}',
        0xCA => '\u{30A}',
        0xCB => '\u{327}',
        0xCD => '\u{30B}',
        0xCE => '\u{328}',
        0xCF => '\u{30C}',
        _ => return None,
    })
}

fn iso6937(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let mut pending: Option<char> = None;
    for &c in b {
        if let Some(m) = combining(c) {
            pending = Some(m);
            continue;
        }
        let ch = if c <= 0x9F {
            c as char // ASCII and 0x80-0x9F control codes (removed later)
        } else {
            match iso6937_upper(c) {
                Some(x) => x,
                None => continue,
            }
        };
        out.push(ch);
        if let Some(m) = pending.take() {
            out.push(m);
        }
    }
    out.nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso6937_polish() {
        // "Łódź" = E8, C2 'o', 'd', C2 'z'
        let b = [0xE8, 0xC2, b'o', b'd', 0xC2, b'z'];
        assert_eq!(decode(&b), "Łódź");
        // "ąę" via the ogonek diacritic
        assert_eq!(decode(&[0xCE, b'a', 0xCE, b'e']), "ąę");
    }

    #[test]
    fn iso8859_2() {
        // 0x10 0x00 0x02 + "Wiadomości" (ś = 0xB6 in ISO-8859-2)
        let mut b = vec![0x10, 0x00, 0x02];
        b.extend_from_slice(b"Wiadomo\xB6ci");
        assert_eq!(decode(&b), "Wiadomości");
    }

    #[test]
    fn utf8_and_controls() {
        let mut b = vec![0x15];
        b.extend_from_slice("Zażółć".as_bytes());
        assert_eq!(decode(&b), "Zażółć");
        let b2 = [b'A', 0x86, b'B', 0x87, 0x8A, b'C'];
        assert_eq!(decode(&b2), "AB\nC");
    }

    #[test]
    fn single_byte_table_selector() {
        // 0x01 -> ISO-8859-5 (Cyrillic): 0xB0 = 'А'
        assert_eq!(decode(&[0x01, 0xB0]), "А");
    }
}
