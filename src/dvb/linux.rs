//! Native Linux DVB API v5 support (frontend, demux, dvr) via ioctl.
//! Tested hardware: Silicon Labs Si2168 (DVB-T/T2/C) with an Si2157 tuner.

use super::{DeliverySystem, DeviceDetails, SignalStatus, Source, TuneParams, TunedInfo};
use anyhow::{bail, Context, Result};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

// ioctl numbers verified against linux/dvb headers (generic _IOC encoding:
// x86_64, aarch64, armv7). The size of struct dtv_properties depends on pointer width.
const FE_GET_INFO: u64 = 0x80a8_6f3d;
const FE_READ_STATUS: u64 = 0x8004_6f45;
#[cfg(target_pointer_width = "64")]
const FE_SET_PROPERTY: u64 = 0x4010_6f52;
#[cfg(target_pointer_width = "64")]
const FE_GET_PROPERTY: u64 = 0x8010_6f53;
#[cfg(target_pointer_width = "32")]
const FE_SET_PROPERTY: u64 = 0x4008_6f52;
#[cfg(target_pointer_width = "32")]
const FE_GET_PROPERTY: u64 = 0x8008_6f53;
const DMX_STOP: u64 = 0x6f2a;
const DMX_START: u64 = 0x6f29;
/// _IOW('o', 51, __u16) / _IOW('o', 52, __u16)
const DMX_ADD_PID: u64 = 0x4002_6f33;
const DMX_REMOVE_PID: u64 = 0x4002_6f34;
const DMX_SET_PES_FILTER: u64 = 0x4014_6f2c;
const BATCH_BYTES: usize = 188 * 256;
const BATCH_WAIT: Duration = Duration::from_millis(15);
const DMX_SET_BUFFER_SIZE: u64 = 0x6f2d;

const DTV_TUNE: u32 = 1;
const DTV_CLEAR: u32 = 2;
const DTV_FREQUENCY: u32 = 3;
const DTV_MODULATION: u32 = 4;
const DTV_BANDWIDTH_HZ: u32 = 5;
const DTV_INVERSION: u32 = 6;
const DTV_DELIVERY_SYSTEM: u32 = 17;
const DTV_CODE_RATE_HP: u32 = 36;
const DTV_CODE_RATE_LP: u32 = 37;
const DTV_GUARD_INTERVAL: u32 = 38;
const DTV_TRANSMISSION_MODE: u32 = 39;
const DTV_HIERARCHY: u32 = 40;
const DTV_STREAM_ID: u32 = 42;
const DTV_ENUM_DELSYS: u32 = 44;
const DTV_STAT_SIGNAL_STRENGTH: u32 = 62;
const DTV_STAT_CNR: u32 = 63;
const DTV_STAT_POST_ERROR_BIT_COUNT: u32 = 66;
const DTV_STAT_POST_TOTAL_BIT_COUNT: u32 = 67;
const DTV_STAT_ERROR_BLOCK_COUNT: u32 = 68;
const DTV_STAT_TOTAL_BLOCK_COUNT: u32 = 69;

const SYS_DVBC_ANNEX_A: u32 = 1;
const SYS_DVBT: u32 = 3;
const SYS_DVBT2: u32 = 16;
const DTV_SYMBOL_RATE: u32 = 8;
const DTV_INNER_FEC: u32 = 9;

const FEC_AUTO: u32 = 9;
const QAM_AUTO: u32 = 6;
const TRANSMISSION_MODE_AUTO: u32 = 2;
const GUARD_INTERVAL_AUTO: u32 = 4;
const HIERARCHY_AUTO: u32 = 4;
const INVERSION_AUTO: u32 = 2;
const NO_STREAM_ID_FILTER: u32 = u32::MAX;

const FE_HAS_SIGNAL: u32 = 0x01;
const FE_HAS_CARRIER: u32 = 0x02;
const FE_HAS_VITERBI: u32 = 0x04;
const FE_HAS_SYNC: u32 = 0x08;
const FE_HAS_LOCK: u32 = 0x10;

const FE_SCALE_DECIBEL: u8 = 1;
const FE_SCALE_RELATIVE: u8 = 2;
const FE_SCALE_COUNTER: u8 = 3;

/// Size of union `u` in struct dtv_property: {u8[32], u32, u32[3], void*} aligned to pointer size.
#[cfg(target_pointer_width = "64")]
const DTV_U_SIZE: usize = 56;
#[cfg(target_pointer_width = "32")]
const DTV_U_SIZE: usize = 52;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct DtvProperty {
    cmd: u32,
    reserved: [u32; 3],
    u: [u8; DTV_U_SIZE],
    result: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<DtvProperty>() == 76);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<DtvProperty>() == 72);
const _: () = assert!(std::mem::size_of::<DtvProperties>() == 2 * std::mem::size_of::<usize>());

impl DtvProperty {
    fn new(cmd: u32, data: u32) -> Self {
        let mut u = [0u8; DTV_U_SIZE];
        u[0..4].copy_from_slice(&data.to_ne_bytes());
        DtvProperty {
            cmd,
            reserved: [0; 3],
            u,
            result: 0,
        }
    }
}

#[repr(C)]
struct DtvProperties {
    num: u32,
    props: *mut DtvProperty,
}

#[repr(C)]
struct DmxPesFilterParams {
    pid: u16,
    input: u32,
    output: u32,
    pes_type: u32,
    flags: u32,
}

const _: () = assert!(std::mem::size_of::<DmxPesFilterParams>() == 20);

#[repr(C)]
struct FeInfo {
    name: [u8; 128],
    rest: [u32; 10],
}

const _: () = assert!(std::mem::size_of::<FeInfo>() == 168);

fn open_dev(path: &str, flags: i32) -> Result<OwnedFd> {
    let c = CString::new(path)?;
    let fd = unsafe { libc::open(c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("open {path}"));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

unsafe fn ioctl<T>(fd: &OwnedFd, req: u64, arg: *mut T) -> std::io::Result<()> {
    let r = libc::ioctl(fd.as_raw_fd(), req as _, arg);
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_props(fd: &OwnedFd, props: &mut [DtvProperty]) -> std::io::Result<()> {
    let mut p = DtvProperties {
        num: props.len() as u32,
        props: props.as_mut_ptr(),
    };
    unsafe { ioctl(fd, FE_SET_PROPERTY, &mut p) }
}

fn get_props(fd: &OwnedFd, props: &mut [DtvProperty]) -> std::io::Result<()> {
    let mut p = DtvProperties {
        num: props.len() as u32,
        props: props.as_mut_ptr(),
    };
    unsafe { ioctl(fd, FE_GET_PROPERTY, &mut p) }
}

fn read_status(fd: &OwnedFd) -> u32 {
    let mut st: u32 = 0;
    if unsafe { ioctl(fd, FE_READ_STATUS, &mut st) }.is_err() {
        return 0;
    }
    st
}

fn frontend_name(fd: &OwnedFd) -> Result<String> {
    let mut info = FeInfo {
        name: [0; 128],
        rest: [0; 10],
    };
    unsafe { ioctl(fd, FE_GET_INFO, &mut info) }.context("FE_GET_INFO")?;
    let end = info.name.iter().position(|&b| b == 0).unwrap_or(128);
    Ok(String::from_utf8_lossy(&info.name[..end])
        .trim()
        .to_string())
}

fn enum_delsys(fd: &OwnedFd) -> Vec<DeliverySystem> {
    let mut props = [DtvProperty::new(DTV_ENUM_DELSYS, 0)];
    if get_props(fd, &mut props).is_err() {
        return vec![];
    }
    let u = props[0].u;
    let len = u32::from_ne_bytes([u[32], u[33], u[34], u[35]]).min(32) as usize;
    let mut out = Vec::new();
    for &d in &u[..len] {
        match d as u32 {
            SYS_DVBT => out.push(DeliverySystem::Dvbt),
            SYS_DVBT2 => out.push(DeliverySystem::Dvbt2),
            SYS_DVBC_ANNEX_A => out.push(DeliverySystem::Dvbc),
            _ => {}
        }
    }
    out
}

/// Reads the frontend name and supported delivery systems.
pub fn probe(adapter_path: &str) -> Result<(String, Vec<DeliverySystem>)> {
    let fd = open_dev(
        &format!("{adapter_path}/frontend0"),
        libc::O_RDONLY | libc::O_NONBLOCK,
    )?;
    let name = frontend_name(&fd)?;
    Ok((name, enum_delsys(&fd)))
}

pub struct LinuxSource {
    path: String,
    fe: OwnedFd,
    demux: Option<OwnedFd>,
    dvr: Option<OwnedFd>,
    overflows: u64,
    /// PIDs passed by the kernel demux (None = whole multiplex).
    pids: Option<std::collections::BTreeSet<u16>>,
    /// The driver refused PID lists – stay on the whole multiplex.
    pid_filter_failed: bool,
}

impl LinuxSource {
    pub fn open(adapter_path: &str) -> Result<Self> {
        let fe = open_dev(
            &format!("{adapter_path}/frontend0"),
            libc::O_RDWR | libc::O_NONBLOCK,
        )
        .context("frontend is busy or permission denied (video group?)")?;
        Ok(Self {
            path: adapter_path.to_string(),
            fe,
            demux: None,
            dvr: None,
            overflows: 0,
            pids: None,
            pid_filter_failed: false,
        })
    }

    /// Closes the demux and DVR devices together with everything queued in them.
    /// The kernel buffers survive a retune, so packets of the previous multiplex would
    /// otherwise be read as if they came from the new frequency.
    fn close_demux(&mut self) {
        self.raw(DMX_STOP);
        self.dvr = None;
        self.demux = None;
        self.pids = None;
    }

    fn start_demux(&mut self) -> Result<()> {
        if self.demux.is_some() {
            return Ok(());
        }
        let dmx = open_dev(
            &format!("{}/demux0", self.path),
            libc::O_RDWR | libc::O_NONBLOCK,
        )?;
        unsafe {
            // An 8 MiB kernel buffer reduces the risk of overflow (EOVERFLOW).
            let _ = libc::ioctl(
                dmx.as_raw_fd(),
                DMX_SET_BUFFER_SIZE as _,
                8 * 1024 * 1024 as libc::c_ulong,
            );
        }
        let mut f = DmxPesFilterParams {
            pid: 0x2000,
            input: 0,
            output: 2,
            pes_type: 20,
            flags: 4,
        };
        unsafe { ioctl(&dmx, DMX_SET_PES_FILTER, &mut f) }
            .context("DMX_SET_PES_FILTER (full TS)")?;
        let dvr = open_dev(
            &format!("{}/dvr0", self.path),
            libc::O_RDONLY | libc::O_NONBLOCK,
        )?;
        unsafe {
            // room for batched reads (the DVR ring buffer defaults to ~1.9 MiB)
            let _ = libc::ioctl(
                dvr.as_raw_fd(),
                DMX_SET_BUFFER_SIZE as _,
                8 * 1024 * 1024 as libc::c_ulong,
            );
        }
        self.demux = Some(dmx);
        self.dvr = Some(dvr);
        Ok(())
    }
}

impl LinuxSource {
    fn pes_filter(&self, pid: u16, start: bool) -> std::io::Result<()> {
        let Some(dmx) = &self.demux else {
            return Ok(());
        };
        let mut f = DmxPesFilterParams {
            pid,
            input: 0,
            output: 2,
            pes_type: 20,
            flags: if start { 4 } else { 0 },
        };
        unsafe { ioctl(dmx, DMX_SET_PES_FILTER, &mut f) }
    }

    fn pid_op(&self, op: u64, pid: u16) -> std::io::Result<()> {
        let Some(dmx) = &self.demux else {
            return Ok(());
        };
        let mut p = pid;
        unsafe { ioctl(dmx, op, &mut p) }
    }

    fn raw(&self, op: u64) {
        if let Some(d) = &self.demux {
            unsafe {
                let _ = libc::ioctl(d.as_raw_fd(), op as _);
            }
        }
    }

    /// Back to the whole multiplex (also the fallback after any PID-list error).
    fn full_ts(&mut self) {
        self.raw(DMX_STOP);
        if let Err(e) = self.pes_filter(0x2000, true) {
            tracing::warn!("{}: DMX_SET_PES_FILTER (full TS): {e}", self.path);
        }
        self.pids = None;
    }
}

impl Drop for LinuxSource {
    fn drop(&mut self) {
        if let Some(d) = &self.demux {
            unsafe {
                let _ = libc::ioctl(d.as_raw_fd(), DMX_STOP as _);
            }
        }
    }
}

impl Source for LinuxSource {
    fn tune(&mut self, p: &TuneParams, timeout: Duration) -> Result<bool> {
        // opened again by `wait_lock` once the new frequency is locked
        self.close_demux();
        let mut clear = [DtvProperty::new(DTV_CLEAR, 0)];
        set_props(&self.fe, &mut clear).context("DTV_CLEAR")?;
        if p.delsys == DeliverySystem::Dvbc {
            let modulation = match p
                .modulation
                .as_deref()
                .unwrap_or("auto")
                .to_ascii_lowercase()
                .as_str()
            {
                "qam16" => 1,
                "qam32" => 2,
                "qam64" => 3,
                "qam128" => 4,
                "qam256" => 5,
                _ => QAM_AUTO,
            };
            let mut props = vec![
                DtvProperty::new(DTV_DELIVERY_SYSTEM, SYS_DVBC_ANNEX_A),
                DtvProperty::new(DTV_FREQUENCY, p.frequency_hz as u32),
                DtvProperty::new(DTV_SYMBOL_RATE, p.symbol_rate.unwrap_or(6_900_000)),
                DtvProperty::new(DTV_MODULATION, modulation),
                DtvProperty::new(DTV_INNER_FEC, FEC_AUTO),
                DtvProperty::new(DTV_INVERSION, INVERSION_AUTO),
                DtvProperty::new(DTV_TUNE, 0),
            ];
            set_props(&self.fe, &mut props).with_context(|| format!("tuning {}", p.describe()))?;
            return self.wait_lock(timeout);
        }
        let sys = match p.delsys {
            DeliverySystem::Dvbt => SYS_DVBT,
            _ => SYS_DVBT2,
        };
        let mut props = vec![
            DtvProperty::new(DTV_DELIVERY_SYSTEM, sys),
            DtvProperty::new(DTV_FREQUENCY, p.frequency_hz as u32),
            DtvProperty::new(DTV_BANDWIDTH_HZ, p.bandwidth_hz),
            DtvProperty::new(DTV_INVERSION, INVERSION_AUTO),
            DtvProperty::new(DTV_MODULATION, QAM_AUTO),
            DtvProperty::new(DTV_CODE_RATE_HP, FEC_AUTO),
            DtvProperty::new(DTV_CODE_RATE_LP, FEC_AUTO),
            DtvProperty::new(DTV_GUARD_INTERVAL, GUARD_INTERVAL_AUTO),
            DtvProperty::new(DTV_TRANSMISSION_MODE, TRANSMISSION_MODE_AUTO),
        ];
        if p.delsys == DeliverySystem::Dvbt {
            props.push(DtvProperty::new(DTV_HIERARCHY, HIERARCHY_AUTO));
        } else {
            props.push(DtvProperty::new(
                DTV_STREAM_ID,
                p.plp_id.unwrap_or(NO_STREAM_ID_FILTER),
            ));
        }
        props.push(DtvProperty::new(DTV_TUNE, 0));
        set_props(&self.fe, &mut props).with_context(|| format!("tuning {}", p.describe()))?;
        self.wait_lock(timeout)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.read_dvr(buf)
    }

    fn status(&mut self) -> SignalStatus {
        self.read_status_full()
    }

    fn set_pids(&mut self, pids: Option<&[u16]>) -> bool {
        if self.demux.is_none() || self.pid_filter_failed {
            return false;
        }
        let Some(list) = pids.filter(|l| !l.is_empty()) else {
            if self.pids.is_some() {
                self.full_ts();
            }
            return true;
        };
        let want: std::collections::BTreeSet<u16> = list.iter().copied().collect();
        if self.pids.as_ref() == Some(&want) {
            return true;
        }
        let result = match self.pids.clone() {
            // switching from the whole multiplex: one short restart of the demux
            None => (|| -> std::io::Result<()> {
                self.raw(DMX_STOP);
                let mut it = want.iter();
                self.pes_filter(*it.next().unwrap(), false)?;
                for p in it {
                    self.pid_op(DMX_ADD_PID, *p)?;
                }
                if unsafe { libc::ioctl(self.demux.as_ref().unwrap().as_raw_fd(), DMX_START as _) }
                    < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })(),
            // already filtering: add/remove without interrupting the running stream
            Some(cur) => (|| -> std::io::Result<()> {
                for p in want.difference(&cur) {
                    self.pid_op(DMX_ADD_PID, *p)?;
                }
                for p in cur.difference(&want) {
                    self.pid_op(DMX_REMOVE_PID, *p)?;
                }
                Ok(())
            })(),
        };
        match result {
            Ok(()) => {
                tracing::debug!("{}: PID filter {:?}", self.path, want);
                self.pids = Some(want);
                true
            }
            Err(e) => {
                tracing::warn!(
                    "{}: kernel PID filtering not available ({e}) – reading the whole multiplex",
                    self.path
                );
                self.pid_filter_failed = true;
                self.full_ts();
                false
            }
        }
    }

    fn tuned_info(&mut self) -> Option<TunedInfo> {
        let mut props = [
            DtvProperty::new(DTV_MODULATION, 0),
            DtvProperty::new(DTV_CODE_RATE_HP, 0),
            DtvProperty::new(DTV_GUARD_INTERVAL, 0),
            DtvProperty::new(DTV_TRANSMISSION_MODE, 0),
        ];
        get_props(&self.fe, &mut props).ok()?;
        let v = |p: &DtvProperty| {
            let u = p.u;
            u32::from_ne_bytes([u[0], u[1], u[2], u[3]])
        };
        let modulation = match v(&props[0]) {
            0 => Some("QPSK"),
            1 => Some("QAM-16"),
            2 => Some("QAM-32"),
            3 => Some("QAM-64"),
            4 => Some("QAM-128"),
            5 => Some("QAM-256"),
            _ => None,
        };
        let code_rate = match v(&props[1]) {
            1 => Some("1/2"),
            2 => Some("2/3"),
            3 => Some("3/4"),
            4 => Some("4/5"),
            5 => Some("5/6"),
            6 => Some("6/7"),
            7 => Some("7/8"),
            8 => Some("8/9"),
            10 => Some("3/5"),
            11 => Some("9/10"),
            12 => Some("2/5"),
            13 => Some("1/3"),
            _ => None,
        };
        let guard_interval = match v(&props[2]) {
            0 => Some("1/32"),
            1 => Some("1/16"),
            2 => Some("1/8"),
            3 => Some("1/4"),
            5 => Some("1/128"),
            6 => Some("19/128"),
            7 => Some("19/256"),
            _ => None,
        };
        let transmission_mode = match v(&props[3]) {
            0 => Some("2k"),
            1 => Some("8k"),
            3 => Some("4k"),
            4 => Some("1k"),
            5 => Some("16k"),
            6 => Some("32k"),
            _ => None,
        };
        let t = TunedInfo {
            modulation: modulation.map(Into::into),
            code_rate: code_rate.map(Into::into),
            guard_interval: guard_interval.map(Into::into),
            transmission_mode: transmission_mode.map(Into::into),
        };
        (t != TunedInfo::default()).then_some(t)
    }
}

/// Bus/driver/product from sysfs and the frequency range/capabilities from FE_GET_INFO.
pub fn details(adapter_path: &str) -> DeviceDetails {
    let mut d = DeviceDetails::default();
    let num = adapter_path
        .rsplit("adapter")
        .next()
        .and_then(|n| n.parse::<u32>().ok());
    if let Ok(fe) = open_dev(
        &format!("{adapter_path}/frontend0"),
        libc::O_RDONLY | libc::O_NONBLOCK,
    ) {
        let mut info = FeInfo {
            name: [0; 128],
            rest: [0; 10],
        };
        if unsafe { ioctl(&fe, FE_GET_INFO, &mut info) }.is_ok() {
            // terrestrial/cable frontends report Hz
            if info.rest[1] > 0 {
                d.freq_min_mhz = Some(info.rest[1] as f64 / 1e6);
            }
            if info.rest[2] > 0 {
                d.freq_max_mhz = Some(info.rest[2] as f64 / 1e6);
            }
            let caps = info.rest[9];
            for (bit, name) in [
                (0x1, "inversion auto"),
                (0x200, "FEC auto"),
                (0x10000, "QAM auto"),
                (0x20000, "transmission mode auto"),
                (0x40000, "bandwidth auto"),
                (0x80000, "guard interval auto"),
                (0x100000, "hierarchy auto"),
                (0x10000000, "multistream (PLP)"),
                (0x20000000, "2nd generation (T2/C2/S2)"),
            ] {
                if caps & bit != 0 {
                    d.caps.push(name.into());
                }
            }
        }
    }
    let Some(num) = num else {
        return d;
    };
    let dev = std::path::PathBuf::from(format!("/sys/class/dvb/dvb{num}.frontend0/device"));
    let link_name = |p: std::path::PathBuf| {
        std::fs::read_link(p)
            .ok()
            .and_then(|l| l.file_name().map(|n| n.to_string_lossy().to_string()))
    };
    d.driver = link_name(dev.join("driver"));
    d.bus = link_name(dev.join("subsystem"));
    let read = |p: std::path::PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    match d.bus.as_deref() {
        Some("usb") => {
            // the frontend hangs off a USB interface; vendor data sits on its parent device
            let base = std::fs::canonicalize(&dev).unwrap_or(dev.clone());
            let usb = if base.join("idVendor").exists() {
                base
            } else {
                base.parent().map(|p| p.to_path_buf()).unwrap_or(base)
            };
            d.vendor = read(usb.join("manufacturer"));
            d.product = read(usb.join("product"));
            d.usb_speed = read(usb.join("speed"));
            if let (Some(v), Some(p)) = (read(usb.join("idVendor")), read(usb.join("idProduct"))) {
                d.ids = Some(format!("{v}:{p}"));
            }
        }
        Some("pci") => {
            let hex = |p| read(dev.join(p)).map(|s| s.trim_start_matches("0x").to_string());
            if let (Some(v), Some(p)) = (hex("vendor"), hex("device")) {
                d.ids = Some(format!("{v}:{p}"));
            }
            if let (Some(v), Some(p)) = (hex("subsystem_vendor"), hex("subsystem_device")) {
                d.product = Some(format!("subsystem {v}:{p}"));
            }
        }
        _ => {}
    }
    d
}

impl LinuxSource {
    fn wait_lock(&mut self, timeout: Duration) -> Result<bool> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(50));
            if read_status(&self.fe) & FE_HAS_LOCK != 0 {
                self.start_demux()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_dvr(&mut self, buf: &mut [u8]) -> Result<usize> {
        let Some(dvr) = &self.dvr else {
            std::thread::sleep(Duration::from_millis(100));
            return Ok(0);
        };
        let mut pfd = libc::pollfd {
            fd: dvr.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, 500) };
        if r <= 0 {
            return Ok(0);
        }
        let n = unsafe { libc::read(dvr.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => return Ok(0),
                Some(libc::EOVERFLOW) => {
                    self.overflows += 1;
                    if self.overflows % 50 == 1 {
                        tracing::warn!("{}: DVR buffer overflow ({}x)", self.path, self.overflows);
                    }
                    return Ok(0);
                }
                _ => bail!("reading dvr0: {e}"),
            }
        }
        // Read in batches: poll() wakes up as soon as a few packets are queued, which
        // means thousands of tiny reads (and subscriber wake-ups) per second. Letting the
        // kernel buffer fill for a moment cuts the CPU use several times; ~15 ms of data
        // is far below the DVR buffer even on a 50 Mbit/s mux.
        if (n as usize) < BATCH_BYTES {
            std::thread::sleep(BATCH_WAIT);
        }
        Ok(n as usize)
    }

    fn read_status_full(&mut self) -> SignalStatus {
        let st = read_status(&self.fe);
        let mut s = SignalStatus {
            locked: st & FE_HAS_LOCK != 0,
            has_signal: st & FE_HAS_SIGNAL != 0,
            has_carrier: st & FE_HAS_CARRIER != 0,
            has_viterbi: st & FE_HAS_VITERBI != 0,
            has_sync: st & FE_HAS_SYNC != 0,
            ..Default::default()
        };
        let mut props = [
            DtvProperty::new(DTV_STAT_SIGNAL_STRENGTH, 0),
            DtvProperty::new(DTV_STAT_CNR, 0),
            DtvProperty::new(DTV_STAT_ERROR_BLOCK_COUNT, 0),
            DtvProperty::new(DTV_STAT_POST_ERROR_BIT_COUNT, 0),
            DtvProperty::new(DTV_STAT_POST_TOTAL_BIT_COUNT, 0),
            DtvProperty::new(DTV_STAT_TOTAL_BLOCK_COUNT, 0),
        ];
        if get_props(&self.fe, &mut props).is_ok() {
            for (i, p) in props.iter().enumerate() {
                let u = p.u;
                if u[0] == 0 {
                    continue;
                }
                let scale = u[1];
                let raw = u64::from_ne_bytes([u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9]]);
                match (i, scale) {
                    (0, FE_SCALE_DECIBEL) => s.strength_dbm = Some(raw as i64 as f64 / 1000.0),
                    (0, FE_SCALE_RELATIVE) => s.strength_pct = Some(raw as f64 * 100.0 / 65535.0),
                    (1, FE_SCALE_DECIBEL) => s.snr_db = Some(raw as i64 as f64 / 1000.0),
                    (1, FE_SCALE_RELATIVE) => s.snr_pct = Some(raw as f64 * 100.0 / 65535.0),
                    (2, FE_SCALE_COUNTER) => s.uncorrected = Some(raw),
                    (3, FE_SCALE_COUNTER) => s.post_bit_errors = Some(raw),
                    (4, FE_SCALE_COUNTER) => s.post_bit_total = Some(raw),
                    (5, FE_SCALE_COUNTER) => s.block_total = Some(raw),
                    _ => {}
                }
            }
        }
        if s.strength_pct.is_none() {
            if let Some(dbm) = s.strength_dbm {
                // approximation: -90 dBm = 0%, -30 dBm = 100%
                s.strength_pct = Some(((dbm + 90.0) / 60.0 * 100.0).clamp(0.0, 100.0));
            }
        }
        s
    }
}
