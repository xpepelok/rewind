use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{ERROR_SUCCESS, FILETIME, HMODULE};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfEntry2, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_LUID_LH};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW,
    PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{HSTRING, PCSTR, PCWSTR, s, w};

use crate::platform::frames;

use rewind_trace::trace;

const AREA: &str = "sensors";
const EVERY: Duration = Duration::from_secs(1);
const RELIST: Duration = Duration::from_secs(30);
const NVML_OK: i32 = 0;
const CORE_TEMPERATURE: u32 = 0;
const GRAPHICS_CLOCK: u32 = 0;
const MEMORY_CLOCK: u32 = 2;
const THERMAL_LIMITS: u64 = 0x08 | 0x20 | 0x40;
const POWER_LIMITS: u64 = 0x04 | 0x80;
const CORES_ROOM: usize = 512;
const PER_CORE_TIMES: u32 = 8;
const HARDWARE_INTERFACE: u8 = 0x01;
const NO_BATTERY: u8 = 128;
const UNKNOWN_CHARGE: u8 = 255;
const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;
const BYTES_PER_MB: u64 = 1024 * 1024;
const MILLIWATTS: u32 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Nothing,
    Heat,
    Power,
}

pub fn limit_of(reasons: u64) -> Limit {
    if reasons & THERMAL_LIMITS != 0 {
        Limit::Heat
    } else if reasons & POWER_LIMITS != 0 {
        Limit::Power
    } else {
        Limit::Nothing
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub gpu_memory_clock_mhz: Option<u32>,
    pub gpu_encoder: Option<u32>,
    pub gpu_limit: Option<Limit>,
    pub cpu_clock_mhz: Option<u32>,
    pub cpu_busiest_core: Option<u32>,
    pub network_bytes: Option<(u64, u64)>,
    pub battery: Option<u32>,
    pub disk_free_gb: Option<u32>,
    pub gpu_load: Option<u32>,
    pub gpu_temperature: Option<u32>,
    pub gpu_memory_mb: Option<(u32, u32)>,
    pub gpu_clock_mhz: Option<u32>,
    pub gpu_fan: Option<u32>,
    pub gpu_power_watts: Option<u32>,
    pub cpu_load: Option<u32>,
    pub memory_mb: Option<(u32, u32)>,
}

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

type Device = *mut c_void;
type Number = unsafe extern "C" fn(Device, *mut u32) -> i32;
type Indexed = unsafe extern "C" fn(Device, u32, *mut u32) -> i32;

struct Nvml {
    device: Device,
    utilization: Option<unsafe extern "C" fn(Device, *mut Utilization) -> i32>,
    memory: Option<unsafe extern "C" fn(Device, *mut Memory) -> i32>,
    temperature: Option<Indexed>,
    clock: Option<Indexed>,
    fan: Option<Number>,
    power: Option<Number>,
    encoder: Option<unsafe extern "C" fn(Device, *mut u32, *mut u32) -> i32>,
    limits: Option<unsafe extern "C" fn(Device, *mut u64) -> i32>,
}

unsafe fn symbol<T: Copy>(library: HMODULE, name: PCSTR) -> Option<T> {
    let found = unsafe { GetProcAddress(library, name) }?;
    Some(unsafe { std::mem::transmute_copy(&found) })
}

impl Nvml {
    fn open() -> Option<Self> {
        let library =
            unsafe { LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
        let init: unsafe extern "C" fn() -> i32 = unsafe { symbol(library, s!("nvmlInit_v2")) }?;
        let by_index: unsafe extern "C" fn(u32, *mut Device) -> i32 =
            unsafe { symbol(library, s!("nvmlDeviceGetHandleByIndex_v2")) }?;
        let started = unsafe { init() };
        if started != NVML_OK {
            trace!(AREA, "FAILED start nvml, code {started}");
            return None;
        }
        let mut device: Device = std::ptr::null_mut();
        let found = unsafe { by_index(0, &mut device) };
        if found != NVML_OK || device.is_null() {
            trace!(AREA, "FAILED find the first nvidia card, code {found}");
            return None;
        }
        unsafe {
            Some(Self {
                device,
                utilization: symbol(library, s!("nvmlDeviceGetUtilizationRates")),
                memory: symbol(library, s!("nvmlDeviceGetMemoryInfo")),
                temperature: symbol(library, s!("nvmlDeviceGetTemperature")),
                clock: symbol(library, s!("nvmlDeviceGetClockInfo")),
                fan: symbol(library, s!("nvmlDeviceGetFanSpeed")),
                power: symbol(library, s!("nvmlDeviceGetPowerUsage")),
                encoder: symbol(library, s!("nvmlDeviceGetEncoderUtilization")),
                limits: symbol(library, s!("nvmlDeviceGetCurrentClocksThrottleReasons")),
            })
        }
    }

    fn number(&self, call: Option<Number>) -> Option<u32> {
        let mut value = 0u32;
        (unsafe { call?(self.device, &mut value) } == NVML_OK).then_some(value)
    }

    fn indexed(&self, call: Option<Indexed>, index: u32) -> Option<u32> {
        let mut value = 0u32;
        (unsafe { call?(self.device, index, &mut value) } == NVML_OK).then_some(value)
    }

    fn read(&self, reading: &mut Reading) {
        let mut utilization = Utilization::default();
        reading.gpu_load = self
            .utilization
            .filter(|call| unsafe { call(self.device, &mut utilization) } == NVML_OK)
            .map(|_| utilization.gpu);
        let mut memory = Memory::default();
        reading.gpu_memory_mb = self
            .memory
            .filter(|call| unsafe { call(self.device, &mut memory) } == NVML_OK)
            .map(|_| megabytes(memory.used, memory.total));
        reading.gpu_temperature = self.indexed(self.temperature, CORE_TEMPERATURE);
        reading.gpu_clock_mhz = self.indexed(self.clock, GRAPHICS_CLOCK);
        reading.gpu_memory_clock_mhz = self.indexed(self.clock, MEMORY_CLOCK);
        let (mut busy, mut period) = (0u32, 0u32);
        reading.gpu_encoder = self
            .encoder
            .filter(|call| unsafe { call(self.device, &mut busy, &mut period) } == NVML_OK)
            .map(|_| busy);
        let mut reasons = 0u64;
        reading.gpu_limit = self
            .limits
            .filter(|call| unsafe { call(self.device, &mut reasons) } == NVML_OK)
            .map(|_| limit_of(reasons));
        reading.gpu_fan = self.number(self.fan);
        reading.gpu_power_watts = self
            .number(self.power)
            .map(|milliwatts| (milliwatts + MILLIWATTS / 2) / MILLIWATTS);
    }
}

fn megabytes(used: u64, total: u64) -> (u32, u32) {
    let scale = |bytes: u64| u32::try_from(bytes / BYTES_PER_MB).unwrap_or(u32::MAX);
    (scale(used), scale(total))
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn processor_times() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = Default::default();
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    Some((ticks(idle), ticks(kernel) + ticks(user)))
}

pub fn load_between(before: (u64, u64), after: (u64, u64)) -> Option<u32> {
    let total = after.1.checked_sub(before.1).filter(|total| *total > 0)?;
    let idle = after.0.saturating_sub(before.0).min(total);
    Some(u32::try_from((total - idle) * 100 / total).unwrap_or(100))
}

fn memory() -> Option<(u32, u32)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(megabytes(
        status.ullTotalPhys.saturating_sub(status.ullAvailPhys),
        status.ullTotalPhys,
    ))
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CoreTimes {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupts: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, buffer: *mut c_void, size: u32, used: *mut u32) -> i32;
}

fn core_times() -> Vec<(u64, u64)> {
    let mut cores = vec![CoreTimes::default(); CORES_ROOM];
    let mut used = 0u32;
    let status = unsafe {
        NtQuerySystemInformation(
            PER_CORE_TIMES,
            cores.as_mut_ptr().cast(),
            (cores.len() * size_of::<CoreTimes>()) as u32,
            &mut used,
        )
    };
    if status < 0 {
        return Vec::new();
    }
    cores.truncate(used as usize / size_of::<CoreTimes>());
    cores
        .into_iter()
        .map(|core| {
            let positive = |ticks: i64| u64::try_from(ticks).unwrap_or(0);
            (
                positive(core.idle),
                positive(core.kernel) + positive(core.user),
            )
        })
        .collect()
}

fn busiest_core(before: &[(u64, u64)], after: &[(u64, u64)]) -> Option<u32> {
    before
        .iter()
        .zip(after)
        .filter_map(|(before, after)| load_between(*before, *after))
        .max()
}

struct Clock {
    query: PDH_HQUERY,
    nominal: PDH_HCOUNTER,
    performance: PDH_HCOUNTER,
}

impl Clock {
    fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != ERROR_SUCCESS.0 {
            return None;
        }
        let counter = |path: PCWSTR| {
            let mut counter = PDH_HCOUNTER::default();
            (unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) } == ERROR_SUCCESS.0)
                .then_some(counter)
        };
        let nominal = counter(w!("\\Processor Information(_Total)\\Processor Frequency"))?;
        let performance = counter(w!(
            "\\Processor Information(_Total)\\% Processor Performance"
        ))?;
        let _ = unsafe { PdhCollectQueryData(query) };
        Some(Self {
            query,
            nominal,
            performance,
        })
    }

    fn value(counter: PDH_HCOUNTER) -> Option<f64> {
        let mut value = PDH_FMT_COUNTERVALUE::default();
        let read =
            unsafe { PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut value) };
        (read == ERROR_SUCCESS.0).then_some(unsafe { value.Anonymous.doubleValue })
    }

    fn megahertz(&self) -> Option<u32> {
        if unsafe { PdhCollectQueryData(self.query) } != ERROR_SUCCESS.0 {
            return None;
        }
        let megahertz = Self::value(self.nominal)? * Self::value(self.performance)? / 100.0;
        (megahertz > 0.0).then_some(megahertz.round() as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Traffic {
    interface: u64,
    received: u64,
    sent: u64,
}

fn traffic_of(row: &MIB_IF_ROW2) -> Option<Traffic> {
    (row.OperStatus == IfOperStatusUp
        && row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE != 0)
        .then_some(Traffic {
            interface: unsafe { row.InterfaceLuid.Value },
            received: row.InOctets,
            sent: row.OutOctets,
        })
}

fn every_interface() -> Option<Vec<Traffic>> {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIfTable2(&mut table) } != ERROR_SUCCESS || table.is_null() {
        return None;
    }
    let rows = unsafe {
        std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize)
    };
    let found = rows.iter().filter_map(traffic_of).collect();
    unsafe { FreeMibTable(table.cast()) };
    Some(found)
}

fn one_interface(interface: u64) -> Option<Traffic> {
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: NET_LUID_LH { Value: interface },
        ..Default::default()
    };
    (unsafe { GetIfEntry2(&mut row) } == ERROR_SUCCESS)
        .then(|| traffic_of(&row))
        .flatten()
}

fn moved(before: &[Traffic], after: &[Traffic]) -> (u64, u64) {
    after
        .iter()
        .filter_map(|now| {
            let then = before.iter().find(|then| then.interface == now.interface)?;
            Some((
                now.received.saturating_sub(then.received),
                now.sent.saturating_sub(then.sent),
            ))
        })
        .fold((0, 0), |(down, up), (received, sent)| {
            (down + received, up + sent)
        })
}

struct Network {
    listed: Instant,
    last: Vec<Traffic>,
}

impl Network {
    fn open() -> Option<Self> {
        Some(Self {
            last: every_interface()?,
            listed: Instant::now(),
        })
    }

    fn step(&mut self) -> Option<(u64, u64)> {
        let known = (!self.last.is_empty() && self.listed.elapsed() < RELIST)
            .then(|| {
                self.last
                    .iter()
                    .map(|traffic| one_interface(traffic.interface))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        let now = match known {
            Some(now) => now,
            None => {
                self.listed = Instant::now();
                every_interface()?
            }
        };
        let bytes = moved(&self.last, &now);
        self.last = now;
        Some(bytes)
    }
}

fn battery() -> Option<u32> {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.ok()?;
    (status.BatteryFlag & NO_BATTERY == 0 && status.BatteryLifePercent != UNKNOWN_CHARGE)
        .then(|| u32::from(status.BatteryLifePercent))
}

fn disk_free_gb(folder: &Path) -> Option<u32> {
    let existing = folder.ancestors().find(|path| path.exists())?;
    let mut free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(existing.as_os_str()),
            Some(&mut free),
            None,
            None,
        )
    }
    .ok()?;
    Some(u32::try_from(free / BYTES_PER_GB).unwrap_or(u32::MAX))
}

fn foreground_process() -> Option<u32> {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return None;
    }
    let mut process = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    (process != 0 && process != std::process::id()).then_some(process)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Demand {
    pub sensors: bool,
    pub network: bool,
    pub frames: bool,
}

struct Shared {
    demand: Mutex<Demand>,
    changed: Condvar,
    folder: Mutex<PathBuf>,
    reading: Mutex<Reading>,
}

#[derive(Clone)]
pub struct Sensors {
    shared: Arc<Shared>,
}

impl Sensors {
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            demand: Mutex::new(Demand::default()),
            changed: Condvar::new(),
            folder: Mutex::new(PathBuf::new()),
            reading: Mutex::new(Reading::default()),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("rewind-sensors".to_owned())
            .spawn(move || watch(&worker))
            .ok();
        Self { shared }
    }

    pub fn want(&self, demand: Demand, folder: &Path) {
        {
            let mut known = self.shared.folder.lock();
            if known.as_path() != folder {
                *known = folder.to_owned();
            }
        }
        let before = std::mem::replace(&mut *self.shared.demand.lock(), demand);
        if before != demand {
            self.shared.changed.notify_one();
        }
    }

    pub fn reading(&self) -> Reading {
        *self.shared.reading.lock()
    }
}

fn watch(shared: &Shared) {
    let mut card: Option<Option<Nvml>> = None;
    let mut clock: Option<Option<Clock>> = None;
    let mut times = None;
    let mut cores: Vec<(u64, u64)> = Vec::new();
    let mut network: Option<Network> = None;
    loop {
        let demand = *shared.demand.lock();
        frames::want(demand.frames);
        if demand.frames
            && let Some(process) = foreground_process()
        {
            frames::follow(process);
        }
        if !demand.sensors {
            times = None;
            cores.clear();
            network = None;
            *shared.reading.lock() = Reading::default();
            if demand.frames {
                std::thread::sleep(EVERY);
            } else {
                let mut demand = shared.demand.lock();
                while *demand == Demand::default() {
                    shared.changed.wait(&mut demand);
                }
            }
            continue;
        }
        let card = card.get_or_insert_with(|| {
            let card = Nvml::open();
            trace!(AREA, "nvidia sensors available {}", card.is_some());
            card
        });
        let mut reading = Reading::default();
        if let Some(card) = card {
            card.read(&mut reading);
        }
        let now = processor_times();
        reading.cpu_load = times
            .zip(now)
            .and_then(|(before, after)| load_between(before, after));
        times = now;
        reading.memory_mb = memory();
        let cores_now = core_times();
        reading.cpu_busiest_core = busiest_core(&cores, &cores_now);
        cores = cores_now;
        reading.cpu_clock_mhz = clock
            .get_or_insert_with(Clock::open)
            .as_ref()
            .and_then(Clock::megahertz);
        if !demand.network {
            network = None;
        } else if let Some(known) = &mut network {
            reading.network_bytes = known.step();
            if reading.network_bytes.is_none() {
                network = None;
            }
        } else {
            network = Network::open();
        }
        reading.battery = battery();
        reading.disk_free_gb = disk_free_gb(&shared.folder.lock().clone());
        *shared.reading.lock() = reading;
        std::thread::sleep(EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_load_is_the_share_of_time_not_idle() {
        assert_eq!(load_between((0, 0), (750, 1000)), Some(25));
        assert_eq!(load_between((100, 1000), (100, 2000)), Some(100));
        assert_eq!(load_between((0, 0), (1000, 1000)), Some(0));
        assert_eq!(load_between((0, 500), (0, 500)), None);
    }

    #[test]
    fn the_hottest_reason_names_the_limit() {
        assert_eq!(limit_of(0), Limit::Nothing);
        assert_eq!(limit_of(0x01), Limit::Nothing);
        assert_eq!(limit_of(0x04), Limit::Power);
        assert_eq!(limit_of(0x04 | 0x20), Limit::Heat);
    }

    #[test]
    fn the_busiest_core_is_the_highest_load() {
        let before = [(0, 0), (0, 0)];
        let after = [(900, 1000), (200, 1000)];
        assert_eq!(busiest_core(&before, &after), Some(80));
        assert_eq!(busiest_core(&[], &after), None);
    }

    #[test]
    fn a_changed_set_of_interfaces_gives_no_jump() {
        let at = |interface: u64, received: u64, sent: u64| Traffic {
            interface,
            received,
            sent,
        };
        let before = [at(1, 1000, 100), at(2, 5000, 500)];
        assert_eq!(
            moved(&before, &[at(2, 5030, 503), at(1, 1010, 101)]),
            (40, 4)
        );
        assert_eq!(
            moved(&before, &[at(1, 1010, 101), at(3, 900_000, 90_000)]),
            (10, 1)
        );
        assert_eq!(moved(&before, &[at(1, 1010, 101)]), (10, 1));
        assert_eq!(moved(&before, &[at(3, 900_000, 90_000)]), (0, 0));
        assert_eq!(moved(&before, &[at(1, 5, 5), at(2, 5001, 500)]), (1, 0));
        assert_eq!(moved(&[], &[]), (0, 0));
    }

    #[test]
    #[ignore = "reads this machine"]
    fn single_reads_cover_the_same_interfaces_as_the_table() {
        let listed = every_interface().expect("table");
        for traffic in &listed {
            let single = one_interface(traffic.interface).expect("entry");
            assert_eq!(single.interface, traffic.interface);
            assert!(single.received >= traffic.received && single.sent >= traffic.sent);
        }
    }

    #[test]
    fn memory_is_counted_in_megabytes() {
        assert_eq!(megabytes(3 * BYTES_PER_MB, 8 * BYTES_PER_MB), (3, 8));
    }

    #[test]
    #[ignore = "reads this machine"]
    fn this_machine_reports_its_sensors() {
        let sensors = Sensors::start();
        let demand = Demand {
            sensors: true,
            network: true,
            frames: false,
        };
        sensors.want(demand, Path::new("C:\\"));
        std::thread::sleep(EVERY * 3);
        let reading = sensors.reading();
        println!("{reading:?}");
        assert!(reading.cpu_load.is_some() && reading.memory_mb.is_some());
    }
}
