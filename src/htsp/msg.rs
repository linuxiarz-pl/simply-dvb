//! HTSMSG binary format used by HTSP.
//!
//! A message is a 4-byte big-endian length (not counting itself) followed by fields:
//! `type:u8 namelen:u8 datalen:u32be name data`. Integers (S64) are little-endian with
//! leading zero bytes dropped; maps and lists nest the same field encoding (list members
//! have empty names).

use anyhow::{bail, Result};

const T_MAP: u8 = 1;
const T_S64: u8 = 2;
const T_STR: u8 = 3;
const T_BIN: u8 = 4;
const T_LIST: u8 = 5;
const T_DBL: u8 = 6;
const T_BOOL: u8 = 7;
const T_UUID: u8 = 8;

/// Largest message accepted from a client.
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// Longest message before the client has signed in (hello, authenticate).
pub const MAX_ANONYMOUS: usize = 64 * 1024;
/// Deepest nesting of maps and lists accepted from a client (real messages use 2–3).
const MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Map(Msg),
    S64(i64),
    Str(String),
    Bin(Vec<u8>),
    List(Vec<Val>),
    Dbl(f64),
    Bool(bool),
}

/// An HTSMSG map (field order is preserved).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Msg(pub Vec<(String, Val)>);

impl Msg {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn method(name: &str) -> Self {
        Self::new().str("method", name)
    }
    pub fn set(mut self, k: &str, v: Val) -> Self {
        self.0.push((k.to_string(), v));
        self
    }
    pub fn int(self, k: &str, v: i64) -> Self {
        self.set(k, Val::S64(v))
    }
    pub fn str(self, k: &str, v: &str) -> Self {
        self.set(k, Val::Str(v.to_string()))
    }
    pub fn bin(self, k: &str, v: Vec<u8>) -> Self {
        self.set(k, Val::Bin(v))
    }
    pub fn map(self, k: &str, v: Msg) -> Self {
        self.set(k, Val::Map(v))
    }
    pub fn list(self, k: &str, v: Vec<Val>) -> Self {
        self.set(k, Val::List(v))
    }
    /// Adds an optional string field only when it is not empty.
    pub fn str_opt(self, k: &str, v: &str) -> Self {
        if v.is_empty() {
            self
        } else {
            self.str(k, v)
        }
    }

    pub fn get(&self, k: &str) -> Option<&Val> {
        self.0.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    pub fn get_i64(&self, k: &str) -> Option<i64> {
        match self.get(k)? {
            Val::S64(v) => Some(*v),
            Val::Bool(b) => Some(*b as i64),
            Val::Str(s) => s.trim().parse().ok(),
            Val::Dbl(d) => Some(*d as i64),
            _ => None,
        }
    }
    pub fn get_str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn get_bin(&self, k: &str) -> Option<&[u8]> {
        match self.get(k)? {
            Val::Bin(b) => Some(b),
            Val::Str(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// Encodes the message including the 4-byte length prefix.
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(64);
        encode_fields(&self.0, &mut body);
        let mut out = Vec::with_capacity(body.len() + 4);
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Decodes a message body (without the length prefix).
    pub fn decode(body: &[u8]) -> Result<Msg> {
        Ok(Msg(decode_fields(body, false, 0)?
            .into_iter()
            .map(|(k, v)| (k.unwrap_or_default(), v))
            .collect()))
    }
}

fn s64_bytes(v: i64) -> Vec<u8> {
    let b = v.to_le_bytes();
    let mut n = 8;
    while n > 0 && b[n - 1] == 0 {
        n -= 1;
    }
    b[..n].to_vec()
}

fn encode_value(v: &Val) -> (u8, Vec<u8>) {
    match v {
        Val::Map(m) => {
            let mut d = Vec::new();
            encode_fields(&m.0, &mut d);
            (T_MAP, d)
        }
        Val::S64(i) => (T_S64, s64_bytes(*i)),
        Val::Str(s) => (T_STR, s.as_bytes().to_vec()),
        Val::Bin(b) => (T_BIN, b.clone()),
        Val::List(l) => {
            let mut d = Vec::new();
            for item in l {
                push_field(&mut d, "", item);
            }
            (T_LIST, d)
        }
        // tvheadend sends doubles as their text representation
        Val::Dbl(f) => (T_DBL, format!("{f}").into_bytes()),
        Val::Bool(b) => (T_BOOL, if *b { vec![1] } else { vec![] }),
    }
}

fn push_field(out: &mut Vec<u8>, name: &str, v: &Val) {
    let (t, data) = encode_value(v);
    let name = &name.as_bytes()[..name.len().min(255)];
    out.push(t);
    out.push(name.len() as u8);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&data);
}

fn encode_fields(fields: &[(String, Val)], out: &mut Vec<u8>) {
    for (k, v) in fields {
        push_field(out, k, v);
    }
}

fn decode_fields(mut b: &[u8], list: bool, depth: usize) -> Result<Vec<(Option<String>, Val)>> {
    // each level is a recursive call: a message nested thousands of times would overflow
    // the stack and end the whole server
    if depth > MAX_DEPTH {
        bail!("HTSMSG nested too deeply");
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        if b.len() < 6 {
            bail!("truncated HTSMSG field");
        }
        let t = b[0];
        let nl = b[1] as usize;
        let dl = u32::from_be_bytes([b[2], b[3], b[4], b[5]]) as usize;
        if b.len() < 6 + nl + dl {
            bail!("truncated HTSMSG field data");
        }
        let name = String::from_utf8_lossy(&b[6..6 + nl]).to_string();
        let data = &b[6 + nl..6 + nl + dl];
        b = &b[6 + nl + dl..];
        let v = match t {
            T_MAP => Val::Map(Msg(decode_fields(data, false, depth + 1)?
                .into_iter()
                .map(|(k, v)| (k.unwrap_or_default(), v))
                .collect())),
            T_S64 => {
                if data.len() > 8 {
                    bail!("S64 longer than 8 bytes");
                }
                let mut buf = [0u8; 8];
                buf[..data.len()].copy_from_slice(data);
                Val::S64(i64::from_le_bytes(buf))
            }
            T_STR => Val::Str(String::from_utf8_lossy(data).to_string()),
            T_BIN | T_UUID => Val::Bin(data.to_vec()),
            T_LIST => Val::List(
                decode_fields(data, true, depth + 1)?
                    .into_iter()
                    .map(|(_, v)| v)
                    .collect(),
            ),
            T_DBL => {
                let s = String::from_utf8_lossy(data);
                match s.trim().parse::<f64>() {
                    Ok(f) => Val::Dbl(f),
                    Err(_) if data.len() == 8 => {
                        Val::Dbl(f64::from_le_bytes(data.try_into().unwrap()))
                    }
                    Err(_) => Val::Dbl(0.0),
                }
            }
            T_BOOL => Val::Bool(data.first().is_some_and(|x| *x != 0)),
            other => bail!("unknown HTSMSG type {other}"),
        };
        out.push(((!list).then_some(name), v));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s64_encoding_matches_spec() {
        // examples from the HTSMSG documentation
        assert_eq!(s64_bytes(100), vec![0x64]);
        assert_eq!(s64_bytes(1337), vec![0x39, 0x05]);
        assert_eq!(s64_bytes(0), Vec::<u8>::new());
        assert_eq!(s64_bytes(-1), vec![0xff; 8]);
    }

    #[test]
    fn roundtrip() {
        let m = Msg::method("hello")
            .int("htspversion", 34)
            .int("neg", -5)
            .bin("challenge", vec![1, 2, 3])
            .list("caps", vec![Val::Str("a".into()), Val::S64(7)])
            .map("inner", Msg::new().str("x", "zażółć"));
        let enc = m.encode();
        assert_eq!(
            u32::from_be_bytes(enc[..4].try_into().unwrap()) as usize,
            enc.len() - 4
        );
        let d = Msg::decode(&enc[4..]).unwrap();
        assert_eq!(d, m);
        assert_eq!(d.get_i64("htspversion"), Some(34));
        assert_eq!(d.get_i64("neg"), Some(-5));
        // field layout: type, namelen, datalen (big-endian), name, data
        assert_eq!(&enc[4..10], &[T_STR, 6, 0, 0, 0, 5]);
        assert_eq!(&enc[10..21], b"methodhello");
    }

    #[test]
    fn deep_nesting_is_refused() {
        let nest = |n: usize| {
            let mut b: Vec<u8> = Vec::new();
            for _ in 0..n {
                let mut o = vec![T_LIST, 0];
                o.extend_from_slice(&(b.len() as u32).to_be_bytes());
                o.extend_from_slice(&b);
                b = o;
            }
            b
        };
        assert!(Msg::decode(&nest(8)).is_ok());
        assert!(Msg::decode(&nest(5000)).is_err());
    }
}
