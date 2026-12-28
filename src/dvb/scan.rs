//! Multiplex scanning: tune, lock, read PAT/PMT/SDT/NIT.

use super::{uhf_channel_hz, DeliverySystem, SignalStatus, Source, TuneParams};
use crate::ts::packet::Aligner;
use crate::ts::si::SiCollector;
use crate::ts::tables::{service_kind, PmtStream};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundService {
    pub sid: u16,
    pub name: String,
    pub provider: String,
    pub service_type: u8,
    pub kind: String,
    pub lcn: Option<u16>,
    pub pmt_pid: u16,
    pub pcr_pid: u16,
    pub streams: Vec<PmtStream>,
    pub scrambled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FoundMux {
    pub params: TuneParams,
    pub onid: u16,
    pub ts_id: u16,
    pub network_name: String,
    pub services: Vec<FoundService>,
    pub signal: SignalStatus,
    /// Multiplexes discovered in the NIT (appended to the scan queue automatically).
    pub discovered: Vec<ScanEntry>,
}

impl FoundMux {
    /// Same transport stream with the same programmes.
    pub fn same_stream(&self, other: &FoundMux) -> bool {
        let sids = |m: &FoundMux| {
            let mut v: Vec<u16> = m.services.iter().map(|s| s.sid).collect();
            v.sort_unstable();
            v
        };
        self.onid == other.onid && self.ts_id == other.ts_id && sids(self) == sids(other)
    }
}

/// Scan list entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanEntry {
    pub frequency_hz: u64,
    pub bandwidth_hz: u32,
    /// Forced delivery system (e.g. DVB-C for cable lists); None = user's choice.
    pub delsys: Option<DeliverySystem>,
    #[serde(default)]
    pub symbol_rate: Option<u32>,
    #[serde(default)]
    pub modulation: Option<String>,
    #[serde(default)]
    pub plp_id: Option<u32>,
}

impl ScanEntry {
    pub fn terrestrial(hz: u64, bw_mhz: u32) -> Self {
        ScanEntry {
            frequency_hz: hz,
            bandwidth_hz: bw_mhz * 1_000_000,
            delsys: None,
            symbol_rate: None,
            modulation: None,
            plp_id: None,
        }
    }
    pub fn cable(hz: u64) -> Self {
        ScanEntry {
            frequency_hz: hz,
            bandwidth_hz: 8_000_000,
            delsys: Some(DeliverySystem::Dvbc),
            symbol_rate: None,
            modulation: None,
            plp_id: None,
        }
    }
    /// Duplicate detection key (medium + frequency rounded to 1 MHz).
    pub fn key(&self) -> (bool, u64) {
        (
            self.delsys == Some(DeliverySystem::Dvbc),
            (self.frequency_hz + 500_000) / 1_000_000,
        )
    }
}

fn mhz(f: f64) -> u64 {
    (f * 1_000_000.0).round() as u64
}

/// VHF band III, 7 MHz raster (Europe: channels 5–12, 177.5–226.5 MHz).
fn vhf3_eu() -> Vec<ScanEntry> {
    (5..=12)
        .map(|ch| ScanEntry::terrestrial(mhz(177.5 + 7.0 * (ch - 5) as f64), 7))
        .collect()
}

fn uhf(from: u32, to: u32) -> Vec<ScanEntry> {
    (from..=to)
        .map(|ch| ScanEntry::terrestrial(uhf_channel_hz(ch), 8))
        .collect()
}

/// Predefined frequency lists (id → list).
pub fn preset(name: &str) -> Option<Vec<ScanEntry>> {
    Some(match name {
        // Europe after the 700 MHz band clearance (PL, DE, FR, UK, CZ, SK, ES, ...): UHF 21–48
        "uhf-21-48" | "pl" => uhf(21, 48),
        // Full UHF band 21–69 (older plans, countries without refarming)
        "uhf-21-69" | "eu-uhf" => uhf(21, 69),
        // VHF III (7 MHz) + UHF 21–69 (8 MHz) – Europe with VHF transmitters (NL, CH, AT, Scandinavia, ...)
        "vhf-uhf" => {
            let mut v = vhf3_eu();
            v.extend(uhf(21, 69));
            v
        }
        // Italy: VHF channels D–H2 (7 MHz) + UHF 21–48
        "italy" => {
            let mut v: Vec<ScanEntry> = [177.5, 186.0, 194.5, 203.5, 212.5, 219.5, 226.5]
                .iter()
                .map(|f| ScanEntry::terrestrial(mhz(*f), 7))
                .collect();
            v.extend(uhf(21, 48));
            v
        }
        // Australia: VHF 6–12 (incl. 9A) and UHF 28–51, 7 MHz raster
        "australia" => {
            let mut v: Vec<ScanEntry> = [177.5, 184.5, 191.5, 198.5, 205.5, 212.5, 219.5, 226.5]
                .iter()
                .map(|f| ScanEntry::terrestrial(mhz(*f), 7))
                .collect();
            v.extend(
                (28..=51).map(|ch| ScanEntry::terrestrial(mhz(529.5 + 7.0 * (ch - 28) as f64), 7)),
            );
            v
        }
        // New Zealand: UHF 25–48 (8 MHz)
        "new-zealand" => uhf(25, 48),
        // DVB-C: 114–858 MHz every 8 MHz (typical European cable network plan)
        "dvbc-eu" => (0..=93)
            .map(|i| ScanEntry::cable((114 + 8 * i) * 1_000_000))
            .collect(),
        _ => return None,
    })
}

/// Preset list: (id, description). Descriptions are English; the panel translates them.
pub fn presets() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "uhf-21-48",
            "Europe – UHF 21–48 (474–690 MHz, after 700 MHz refarming: PL, DE, FR, UK, CZ…)",
        ),
        ("uhf-21-69", "Europe – UHF 21–69 (474–858 MHz)"),
        ("vhf-uhf", "Europe – VHF III (7 MHz) + UHF 21–69"),
        ("italy", "Italy – VHF D–H2 + UHF 21–48"),
        ("australia", "Australia – VHF 6–12 + UHF 28–51 (7 MHz)"),
        ("new-zealand", "New Zealand – UHF 25–48"),
        ("dvbc-eu", "Cable DVB-C – 114–858 MHz"),
        ("custom", "Custom frequency list"),
    ]
}

/// Tunes one frequency and reads its services.
pub fn scan_frequency(
    src: &mut dyn Source,
    params: &TuneParams,
    lock_timeout: Duration,
    si_timeout: Duration,
    cancel: &AtomicBool,
) -> anyhow::Result<Option<FoundMux>> {
    if !src.tune(params, lock_timeout)? {
        return Ok(None);
    }
    let signal = src.status();
    let mut si = SiCollector::new(false);
    let mut aligner = Aligner::new();
    let mut buf = vec![0u8; 188 * 256];
    let start = Instant::now();
    let mut basic_at: Option<Instant> = None;
    while start.elapsed() < si_timeout && !cancel.load(Ordering::Relaxed) {
        let n = src.read(&mut buf)?;
        if n > 0 {
            aligner.push(&buf[..n], |p| si.push(p));
        }
        if si.basic_complete() {
            let t = *basic_at.get_or_insert_with(Instant::now);
            // NIT (LCN) is often sent less frequently – wait for it up to 3 s
            if si.nit_complete() || t.elapsed() > Duration::from_secs(3) {
                break;
            }
        }
    }
    let Some(pat) = si.pat.clone() else {
        return Ok(None);
    };
    let ts_id = si.sdt_ts_id.unwrap_or(pat.ts_id);
    let onid = si.sdt_onid.unwrap_or(0);
    let mut services = Vec::new();
    for &(prog, pmt_pid) in &pat.programs {
        if prog == 0 {
            continue;
        }
        let sdt = si.sdt_services().find(|s| s.service_id == prog).cloned();
        let pmt = si.pmts.get(&prog);
        let (stype, name, provider, free_ca) = match &sdt {
            Some(s) => (
                s.service_type,
                s.name.clone(),
                s.provider.clone(),
                s.free_ca,
            ),
            None => (0, String::new(), String::new(), false),
        };
        let streams = pmt.map(|p| p.streams.clone()).unwrap_or_default();
        let mut kind = service_kind(stype).to_string();
        if kind == "other" {
            if streams.iter().any(|s| s.kind.is_video()) {
                kind = "tv".into();
            } else if streams.iter().any(|s| s.kind.is_audio()) {
                kind = "radio".into();
            }
        }
        services.push(FoundService {
            sid: prog,
            name: if name.is_empty() {
                format!("Service {prog}")
            } else {
                name
            },
            provider,
            service_type: stype,
            kind,
            lcn: si.lcn(ts_id, prog),
            pmt_pid,
            pcr_pid: pmt.map(|p| p.pcr_pid).unwrap_or(0x1FFF),
            streams,
            scrambled: free_ca || pmt.map(|p| p.scrambled).unwrap_or(false),
        });
    }
    let network_name = si
        .nit
        .as_ref()
        .map(|n| n.network_name.clone())
        .unwrap_or_default();
    let discovered: Vec<ScanEntry> = si
        .nit_transports
        .iter()
        .filter_map(|t| {
            let f = t.frequency_hz?;
            Some(match &t.cable {
                Some((sr, m)) => ScanEntry {
                    frequency_hz: f,
                    bandwidth_hz: 8_000_000,
                    delsys: Some(DeliverySystem::Dvbc),
                    symbol_rate: Some(*sr),
                    modulation: m.map(|x| x.to_string()),
                    plp_id: None,
                },
                None if params.delsys.is_cable() => return None,
                None => ScanEntry::terrestrial(
                    f,
                    t.bandwidth_hz.unwrap_or(params.bandwidth_hz) / 1_000_000,
                ),
            })
        })
        .filter(|e| e.frequency_hz > 40_000_000 && e.frequency_hz < 1_000_000_000)
        .collect();
    Ok(Some(FoundMux {
        params: params.clone(),
        onid,
        ts_id,
        network_name,
        services,
        signal,
        discovered,
    }))
}

/// Like `scan_frequency`, but a result identical to the previously scanned frequency is
/// read once more after a new tune: storing leftovers of the previous multiplex here would
/// give this one a foreign TSID (its EPG no longer matches) and duplicate channels.
/// A stream that really is sent on two frequencies gives the same result again and is kept.
pub fn scan_frequency_verified(
    src: &mut dyn Source,
    params: &TuneParams,
    previous: Option<&FoundMux>,
    lock_timeout: Duration,
    si_timeout: Duration,
    cancel: &AtomicBool,
) -> anyhow::Result<Option<FoundMux>> {
    let found = scan_frequency(src, params, lock_timeout, si_timeout, cancel)?;
    match (&found, previous) {
        (Some(f), Some(p))
            if f.params.frequency_hz != p.params.frequency_hz && f.same_stream(p) =>
        {
            tracing::info!(
                "{}: same content as {}, reading again",
                params.describe(),
                p.params.describe()
            );
            scan_frequency(src, params, lock_timeout, si_timeout, cancel)
        }
        _ => Ok(found),
    }
}

/// Order in which delivery systems are tried for a frequency.
pub fn systems_order(
    supported: &[DeliverySystem],
    wanted: &[DeliverySystem],
) -> Vec<DeliverySystem> {
    let mut v: Vec<DeliverySystem> = wanted
        .iter()
        .copied()
        .filter(|d| supported.contains(d))
        .collect();
    // DVB-T2 first (newer networks), then DVB-T, DVB-C last
    v.sort_by_key(|d| match d {
        DeliverySystem::Dvbt2 => 0,
        DeliverySystem::Dvbt => 1,
        DeliverySystem::Dvbc => 2,
    });
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dvb::virt::VirtualSource;
    use crate::ts::testgen::GenMux;

    #[test]
    fn scan_virtual_mux() {
        let dir = tempfile::tempdir().unwrap();
        let mux = GenMux::sample(7, 0x100, &["TVP Info", "Radio Test"], 1_700_000_000);
        std::fs::write(dir.path().join("538.ts"), mux.generate(2)).unwrap();
        std::env::set_var("SIMPLY_DVB_VIRTUAL_SPEED", "50");
        let mut src = VirtualSource::new(dir.path().to_str().unwrap());
        let p = TuneParams {
            delsys: DeliverySystem::Dvbt2,
            frequency_hz: 538_000_000,
            bandwidth_hz: 8_000_000,
            plp_id: None,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let found = scan_frequency(
            &mut src,
            &p,
            Duration::from_secs(1),
            Duration::from_secs(10),
            &cancel,
        )
        .unwrap()
        .unwrap();
        assert_eq!(found.ts_id, 7);
        assert_eq!(found.services.len(), 2);
        assert_eq!(found.services[0].name, "TVP Info");
        assert_eq!(found.services[0].lcn, Some(1));
        assert_eq!(found.services[0].kind, "tv");
        let p2 = TuneParams {
            frequency_hz: 546_000_000,
            ..p
        };
        assert!(scan_frequency(
            &mut src,
            &p2,
            Duration::from_secs(1),
            Duration::from_secs(1),
            &cancel
        )
        .unwrap()
        .is_none());
        assert_eq!(preset("pl").unwrap().len(), 28);
        assert_eq!(preset("australia").unwrap()[0].bandwidth_hz, 7_000_000);
        assert_eq!(
            preset("dvbc-eu").unwrap().last().unwrap().frequency_hz,
            858_000_000
        );
        assert_eq!(preset("vhf-uhf").unwrap()[7].frequency_hz, 226_500_000);
    }

    /// Delivers the previous multiplex for the first `stale` tunes, then the right one.
    struct StaleSource {
        old: Vec<u8>,
        new: Vec<u8>,
        stale: usize,
        tunes: usize,
        pos: usize,
    }

    impl Source for StaleSource {
        fn tune(&mut self, _p: &TuneParams, _timeout: Duration) -> anyhow::Result<bool> {
            self.tunes += 1;
            self.pos = 0;
            Ok(true)
        }
        fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
            let data = if self.tunes <= self.stale {
                &self.old
            } else {
                &self.new
            };
            if self.pos >= data.len() {
                self.pos = 0;
            }
            let n = buf.len().min(data.len() - self.pos);
            buf[..n].copy_from_slice(&data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
        fn status(&mut self) -> SignalStatus {
            SignalStatus::default()
        }
    }

    #[test]
    fn leftovers_of_the_previous_mux_are_not_accepted() {
        let old = GenMux::sample(107, 0x100, &["BBC", "Eleven 1"], 1_700_000_000).generate(2);
        let new = GenMux::sample(106, 0x200, &["HGTV", "Eleven 2"], 1_700_000_000).generate(2);
        let cancel = AtomicBool::new(false);
        let at = |mhz: u64| TuneParams {
            delsys: DeliverySystem::Dvbt,
            frequency_hz: mhz * 1_000_000,
            bandwidth_hz: 8_000_000,
            ..Default::default()
        };
        let t = Duration::from_secs(5);
        let mut src = StaleSource {
            old: old.clone(),
            new: new.clone(),
            stale: 2,
            tunes: 0,
            pos: 0,
        };
        let first = scan_frequency_verified(&mut src, &at(746), None, t, t, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(first.ts_id, 107);
        let second = scan_frequency_verified(&mut src, &at(754), Some(&first), t, t, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!((second.ts_id, src.tunes), (106, 3));

        // the same stream really sent on two frequencies is still accepted
        let mut src = StaleSource {
            old,
            new,
            stale: 9,
            tunes: 0,
            pos: 0,
        };
        let same = scan_frequency_verified(&mut src, &at(754), Some(&first), t, t, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!((same.ts_id, src.tunes), (107, 2));
    }
}
