//! DVB stream sources: Linux DVB cards (e.g. Silicon Labs Si2168) and a virtual adapter.

pub mod linux;
pub mod scan;
pub mod virt;

use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DeliverySystem {
    Dvbt,
    #[default]
    Dvbt2,
    /// DVB-C (Annex A, Europa)
    Dvbc,
}

impl DeliverySystem {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliverySystem::Dvbt => "dvbt",
            DeliverySystem::Dvbt2 => "dvbt2",
            DeliverySystem::Dvbc => "dvbc",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace(['-', '_', '/'], "").as_str() {
            "dvbt" => Some(DeliverySystem::Dvbt),
            "dvbt2" => Some(DeliverySystem::Dvbt2),
            "dvbc" | "dvbca" | "dvbcannexa" => Some(DeliverySystem::Dvbc),
            _ => None,
        }
    }
    pub fn is_cable(self) -> bool {
        self == DeliverySystem::Dvbc
    }
    pub fn label(self) -> &'static str {
        match self {
            DeliverySystem::Dvbt => "DVB-T",
            DeliverySystem::Dvbt2 => "DVB-T2",
            DeliverySystem::Dvbc => "DVB-C",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TuneParams {
    pub delsys: DeliverySystem,
    pub frequency_hz: u64,
    pub bandwidth_hz: u32,
    #[serde(default)]
    pub plp_id: Option<u32>,
    /// DVB-C: symbol rate (symbols/s), e.g. 6_900_000
    #[serde(default)]
    pub symbol_rate: Option<u32>,
    /// DVB-C: "qam64", "qam128", "qam256", "auto"
    #[serde(default)]
    pub modulation: Option<String>,
}

impl TuneParams {
    pub fn describe(&self) -> String {
        if self.delsys.is_cable() {
            return format!(
                "DVB-C {:.1} MHz / {} kS/s / {}",
                self.frequency_hz as f64 / 1e6,
                self.symbol_rate.unwrap_or(6_900_000) / 1000,
                self.modulation.as_deref().unwrap_or("auto").to_uppercase()
            );
        }
        format!(
            "{} {:.1} MHz / {} MHz{}",
            self.delsys.label(),
            self.frequency_hz as f64 / 1e6,
            self.bandwidth_hz / 1_000_000,
            self.plp_id.map(|p| format!(" PLP {p}")).unwrap_or_default()
        )
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SignalStatus {
    pub locked: bool,
    pub has_signal: bool,
    pub has_carrier: bool,
    /// Signal strength in percent (0-100), if the driver reports it.
    pub strength_pct: Option<f64>,
    /// Signal strength in dBm (e.g. Si2157 tuner behind an Si2168 demodulator).
    pub strength_dbm: Option<f64>,
    /// Signal-to-noise ratio in dB.
    pub snr_db: Option<f64>,
    pub snr_pct: Option<f64>,
    /// Uncorrected block counter.
    pub uncorrected: Option<u64>,
    /// Viterbi/inner FEC is stable (FE_HAS_VITERBI).
    pub has_viterbi: bool,
    /// Sync bytes found (FE_HAS_SYNC).
    pub has_sync: bool,
    /// Bit errors after the inner FEC and the number of bits counted (cumulative).
    pub post_bit_errors: Option<u64>,
    pub post_bit_total: Option<u64>,
    /// Total blocks counted (pairs with `uncorrected`).
    pub block_total: Option<u64>,
    /// Bit error rate over the last measuring interval (computed from the counters).
    pub ber: Option<f64>,
}

/// Transmission parameters reported by the demodulator after lock (None = not reported).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TunedInfo {
    pub modulation: Option<String>,
    pub code_rate: Option<String>,
    pub guard_interval: Option<String>,
    pub transmission_mode: Option<String>,
}

/// Hardware details of a DVB adapter (bus, driver, product, frequency range).
#[derive(Debug, Clone, Default, Serialize)]
pub struct DeviceDetails {
    /// usb, pci, platform…
    pub bus: Option<String>,
    /// Kernel bridge driver, e.g. dvb_usb_dvbsky, cx23885, smipcie.
    pub driver: Option<String>,
    pub vendor: Option<String>,
    pub product: Option<String>,
    /// vendor:product ids, e.g. 0572:c68a
    pub ids: Option<String>,
    /// USB link speed (Mbit/s)
    pub usb_speed: Option<String>,
    pub freq_min_mhz: Option<f64>,
    pub freq_max_mhz: Option<f64>,
    pub caps: Vec<String>,
}

/// Hardware details (cached – they do not change while the adapter exists).
pub fn device_details(info: &AdapterInfo) -> DeviceDetails {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, DeviceDetails>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(d) = cache.lock().unwrap().get(&info.path) {
        return d.clone();
    }
    let d = match info.kind.as_str() {
        "linux" => linux::details(&info.path),
        _ => DeviceDetails {
            bus: Some("virtual".into()),
            driver: Some("simply-dvb (.ts files)".into()),
            ..Default::default()
        },
    };
    cache.lock().unwrap().insert(info.path.clone(), d.clone());
    d
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AdapterInfo {
    /// Stable identifier, e.g. "adapter0" or "virtual0".
    pub id: String,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub delivery_systems: Vec<DeliverySystem>,
}

/// Stream source interface (one tuner).
pub trait Source: Send {
    /// Tunes and waits for lock. Returns `true` when locked.
    fn tune(&mut self, params: &TuneParams, timeout: Duration) -> anyhow::Result<bool>;
    /// Reads TS data (blocking with a short timeout). 0 = no data.
    fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize>;
    fn status(&mut self) -> SignalStatus;
    /// Parameters the demodulator found (modulation, FEC…), if it reports them.
    fn tuned_info(&mut self) -> Option<TunedInfo> {
        None
    }
    /// Limits the data read from the tuner to these PIDs (`None` = the whole multiplex).
    /// Returns false when the source cannot filter (it then keeps delivering everything).
    fn set_pids(&mut self, _pids: Option<&[u16]>) -> bool {
        false
    }
}

/// Opens the source for the given adapter.
pub fn open(info: &AdapterInfo) -> anyhow::Result<Box<dyn Source>> {
    match info.kind.as_str() {
        "linux" => Ok(Box::new(linux::LinuxSource::open(&info.path)?)),
        "virtual" => Ok(Box::new(virt::VirtualSource::new(&info.path))),
        other => anyhow::bail!("unknown adapter type: {other}"),
    }
}

/// Discovers DVB adapters in the system (`/dev/dvb/adapterN/frontendM`).
pub fn discover(dev_root: &str) -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dev_root) else {
        return out;
    };
    let mut dirs: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        let Some(num) = name.strip_prefix("adapter") else {
            continue;
        };
        let fe = dir.join("frontend0");
        if !fe.exists() {
            continue;
        }
        let path = dir.to_string_lossy().to_string();
        match linux::probe(&path) {
            Ok((fe_name, delsys)) => {
                if delsys.is_empty() {
                    tracing::info!("{path}: {fe_name} supports no DVB-T/T2/C, skipping");
                    continue;
                }
                out.push(AdapterInfo {
                    id: format!("adapter{num}"),
                    name: fe_name,
                    kind: "linux".into(),
                    path,
                    delivery_systems: delsys,
                });
            }
            Err(e) => tracing::warn!("{path}: cannot read frontend: {e:#}"),
        }
    }
    out
}

/// UHF channels (Europe, 8 MHz raster): channel -> centre frequency.
pub fn uhf_channel_hz(ch: u32) -> u64 {
    (306 + 8 * ch as u64) * 1_000_000
}

/// VHF band III channels (Europe, 7 MHz): channels 5–12.
pub fn vhf3_channel_hz(ch: u32) -> u64 {
    177_500_000 + (ch as u64 - 5) * 7_000_000
}

pub fn uhf_channel_of(freq_hz: u64) -> Option<u32> {
    let mhz = freq_hz / 1_000_000;
    if mhz < 474 || (mhz - 306) % 8 != 0 {
        return None;
    }
    Some(((mhz - 306) / 8) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uhf_mapping() {
        assert_eq!(uhf_channel_hz(21), 474_000_000);
        assert_eq!(uhf_channel_hz(48), 690_000_000);
        assert_eq!(uhf_channel_of(690_000_000), Some(48));
        assert_eq!(DeliverySystem::parse("DVB-T2"), Some(DeliverySystem::Dvbt2));
    }
}
