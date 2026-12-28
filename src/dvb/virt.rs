//! Virtual adapter: plays `.ts` files from a directory as if they were multiplexes.
//! The file for 474 MHz may be named `474.ts`, `474000000.ts`
//! or `ch21.ts`. Playback is paced by the PCR (real time).

use super::{uhf_channel_of, SignalStatus, Source, TuneParams};
use crate::ts::packet;
use anyhow::Result;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct VirtualSource {
    dir: PathBuf,
    file: Option<File>,
    speed: f64,
    pcr_pid: Option<u16>,
    base: Option<(u64, Instant)>,
    locked: bool,
}

impl VirtualSource {
    pub fn new(dir: &str) -> Self {
        let speed = std::env::var("SIMPLY_DVB_VIRTUAL_SPEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0f64);
        Self {
            dir: PathBuf::from(dir),
            file: None,
            speed: speed.max(0.01),
            pcr_pid: None,
            base: None,
            locked: false,
        }
    }

    pub fn file_for(dir: &Path, freq_hz: u64) -> Option<PathBuf> {
        let mut c = vec![
            format!("{}.ts", freq_hz),
            format!("{}.ts", freq_hz / 1_000_000),
        ];
        if let Some(ch) = uhf_channel_of(freq_hz) {
            c.push(format!("ch{ch}.ts"));
        }
        c.into_iter().map(|n| dir.join(n)).find(|p| p.is_file())
    }

    fn pace(&mut self, chunk: &[u8]) {
        for pkt in chunk.as_chunks::<{ packet::TS_SIZE }>().0 {
            if pkt[0] != packet::SYNC {
                continue;
            }
            let Some(pcr) = packet::pcr(pkt) else {
                continue;
            };
            let pid = packet::pid(pkt);
            match self.pcr_pid {
                None => self.pcr_pid = Some(pid),
                Some(p) if p != pid => continue,
                _ => {}
            }
            match self.base {
                None => self.base = Some((pcr, Instant::now())),
                Some((b, t0)) => {
                    if pcr < b || pcr - b > 27_000_000 * 3600 {
                        self.base = Some((pcr, Instant::now()));
                        continue;
                    }
                    let target =
                        Duration::from_secs_f64((pcr - b) as f64 / 27_000_000.0 / self.speed);
                    let el = t0.elapsed();
                    if target > el {
                        let wait = target - el;
                        if wait > Duration::from_secs(5) {
                            self.base = Some((pcr, Instant::now()));
                        } else {
                            std::thread::sleep(wait);
                        }
                    }
                }
            }
        }
    }
}

impl Source for VirtualSource {
    fn tune(&mut self, p: &TuneParams, _timeout: Duration) -> Result<bool> {
        self.file = None;
        self.base = None;
        self.pcr_pid = None;
        self.locked = false;
        if let Some(path) = Self::file_for(&self.dir, p.frequency_hz) {
            self.file = Some(File::open(path)?);
            self.locked = true;
        }
        Ok(self.locked)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let Some(f) = self.file.as_mut() else {
            std::thread::sleep(Duration::from_millis(100));
            return Ok(0);
        };
        let want = (buf.len() / packet::TS_SIZE).clamp(1, 64) * packet::TS_SIZE;
        let mut n = f.read(&mut buf[..want])?;
        if n == 0 {
            f.seek(SeekFrom::Start(0))?;
            self.base = None;
            n = f.read(&mut buf[..want])?;
        }
        let chunk = buf[..n].to_vec();
        self.pace(&chunk);
        Ok(n)
    }

    fn status(&mut self) -> SignalStatus {
        SignalStatus {
            locked: self.locked,
            has_signal: self.locked,
            has_carrier: self.locked,
            strength_pct: self.locked.then_some(87.0),
            strength_dbm: self.locked.then_some(-38.0),
            snr_db: self.locked.then_some(28.5),
            snr_pct: None,
            uncorrected: self.locked.then_some(0),
            has_viterbi: self.locked,
            has_sync: self.locked,
            post_bit_errors: self.locked.then_some(0),
            post_bit_total: self.locked.then_some(0),
            block_total: None,
            ber: self.locked.then_some(0.0),
        }
    }
}
