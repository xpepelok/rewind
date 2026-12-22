use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use rewind_trace::trace;

const AREA: &str = "frames";
const SESSION: &str = "RewindFrames";
const NAME_ROOM: usize = 64;
const PRECISE_CLOCK: u32 = 1;
const LEVEL_INFORMATION: u8 = 4;
const TICKS_PER_SECOND: u64 = 10_000_000;
const WINDOW: Duration = Duration::from_secs(30);
const GRAPH: usize = 90;
const STALE: u64 = TICKS_PER_SECOND * 4;
const RETRY_AFTER: Duration = Duration::from_secs(30);
const LONGEST_FRAME: u64 = TICKS_PER_SECOND * 2;

const KERNEL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);
const KERNEL_PRESENT: u16 = 184;
const KERNEL_PRESENT_KEYWORD: u64 = 0x0800_0000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frames {
    pub fps: u32,
    pub frame_ms: f32,
    pub low_1: Option<u32>,
    pub low_01: Option<u32>,
    pub graph: Vec<f32>,
}

#[derive(Default)]
struct Track {
    process: u32,
    last: u64,
    frames: VecDeque<(u64, u32)>,
}

impl Track {
    fn present(&mut self, at: u64) {
        let known = self.last != 0;
        let gap = at.saturating_sub(self.last);
        self.last = at;
        if !known || gap == 0 || gap > LONGEST_FRAME {
            return;
        }
        self.frames
            .push_back((at, u32::try_from(gap).unwrap_or(u32::MAX)));
        let oldest = at.saturating_sub(WINDOW.as_secs() * TICKS_PER_SECOND);
        while self.frames.front().is_some_and(|(seen, _)| *seen < oldest) {
            self.frames.pop_front();
        }
    }
}

static TARGET: AtomicU32 = AtomicU32::new(0);
static TRACK: Mutex<Option<Track>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);
static REFUSED: Mutex<Option<Instant>> = Mutex::new(None);

fn too_early(refused: Option<Instant>, now: Instant) -> bool {
    refused.is_some_and(|at| now.saturating_duration_since(at) < RETRY_AFTER)
}

fn milliseconds(ticks: u32) -> f32 {
    ticks as f32 * 1000.0 / TICKS_PER_SECOND as f32
}

fn rate(ticks: f64) -> u32 {
    if ticks <= 0.0 {
        return 0;
    }
    (TICKS_PER_SECOND as f64 / ticks).round() as u32
}

pub fn summarize(gaps: &[(u64, u32)], now: u64) -> Option<Frames> {
    let (sum, count) = gaps
        .iter()
        .filter(|(at, _)| now.saturating_sub(*at) <= TICKS_PER_SECOND)
        .fold((0u64, 0u64), |(sum, count), (_, gap)| {
            (sum + u64::from(*gap), count + 1)
        });
    if count == 0 {
        return None;
    }
    let mean = sum as f64 / count as f64;
    let mut slowest: Vec<u32> = gaps.iter().map(|(_, gap)| *gap).collect();
    let mut low = |share: usize| {
        let count = slowest.len() / share;
        (count > 0).then(|| {
            slowest.select_nth_unstable_by(count - 1, |a, b| b.cmp(a));
            let sum: u64 = slowest[..count].iter().map(|gap| u64::from(*gap)).sum();
            rate(sum as f64 / count as f64)
        })
    };
    let from = gaps.len().saturating_sub(GRAPH);
    Some(Frames {
        fps: rate(mean),
        frame_ms: milliseconds(mean.round() as u32),
        low_1: low(100),
        low_01: low(1000),
        graph: gaps[from..]
            .iter()
            .map(|(_, gap)| milliseconds(*gap))
            .collect(),
    })
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let Some(record) = (unsafe { record.as_ref() }) else {
        return;
    };
    let header = &record.EventHeader;
    let process = header.ProcessId;
    if process == 0 || process != TARGET.load(Ordering::Relaxed) {
        return;
    }
    if header.ProviderId != KERNEL || header.EventDescriptor.Id != KERNEL_PRESENT {
        return;
    }
    let at = u64::try_from(header.TimeStamp).unwrap_or(0);
    let mut track = TRACK.lock();
    let track = track.get_or_insert_with(Track::default);
    if track.process != process {
        *track = Track {
            process,
            ..Track::default()
        };
    }
    track.present(at);
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[repr(C)]
struct Properties {
    base: EVENT_TRACE_PROPERTIES,
    name: [u16; NAME_ROOM],
}

fn properties() -> Properties {
    let mut properties: Properties = unsafe { std::mem::zeroed() };
    properties.base.Wnode.BufferSize = size_of::<Properties>() as u32;
    properties.base.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    properties.base.Wnode.ClientContext = PRECISE_CLOCK;
    properties.base.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    properties.base.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    properties
}

fn stop_session() -> WIN32_ERROR {
    let name = wide(SESSION);
    let mut properties = properties();
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(name.as_ptr()),
            &mut properties.base,
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

fn start_session() -> Result<CONTROLTRACE_HANDLE, WIN32_ERROR> {
    let _ = stop_session();
    let name = wide(SESSION);
    let mut properties = properties();
    let mut session = CONTROLTRACE_HANDLE::default();
    let started = unsafe { StartTraceW(&mut session, PCWSTR(name.as_ptr()), &mut properties.base) };
    if started != ERROR_SUCCESS {
        return Err(started);
    }
    let enabled = unsafe {
        EnableTraceEx2(
            session,
            &KERNEL,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
            LEVEL_INFORMATION,
            KERNEL_PRESENT_KEYWORD,
            0,
            0,
            None,
        )
    };
    if enabled != ERROR_SUCCESS {
        let _ = stop_session();
        return Err(enabled);
    }
    Ok(session)
}

fn consume() {
    let mut name = wide(SESSION);
    let mut log = EVENT_TRACE_LOGFILEW {
        LoggerName: PWSTR(name.as_mut_ptr()),
        ..Default::default()
    };
    log.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    log.Anonymous2.EventRecordCallback = Some(on_event);
    let handle = unsafe { OpenTraceW(&mut log) };
    if handle.Value == u64::MAX {
        trace!(AREA, "FAILED open the frame trace for reading");
        return;
    }
    let ended = unsafe { ProcessTrace(&[handle], None, None) };
    trace!(AREA, "frame trace reader ended, code {ended:?}");
    let _ = unsafe { CloseTrace(handle) };
}

pub fn want(wanted: bool) {
    if !wanted {
        *REFUSED.lock() = None;
    } else if too_early(*REFUSED.lock(), Instant::now()) {
        return;
    }
    if RUNNING.swap(wanted, Ordering::AcqRel) == wanted {
        return;
    }
    if !wanted {
        let stopped = stop_session();
        trace!(AREA, "frame trace stopped, code {stopped:?}");
        *TRACK.lock() = None;
        return;
    }
    match start_session() {
        Ok(_) => {
            trace!(AREA, "frame trace started");
            std::thread::Builder::new()
                .name("rewind-frames".to_owned())
                .spawn(consume)
                .ok();
        }
        Err(code) => {
            trace!(AREA, "FAILED start the frame trace, code {code:?}");
            *REFUSED.lock() = Some(Instant::now());
            RUNNING.store(false, Ordering::Release);
        }
    }
}

pub fn follow(process: u32) {
    TARGET.store(process, Ordering::Relaxed);
}

pub fn read() -> Option<Frames> {
    let (gaps, last) = {
        let track = TRACK.lock();
        let track = track.as_ref()?;
        if now().saturating_sub(track.last) > STALE {
            return None;
        }
        let gaps: Vec<(u64, u32)> = track.frames.iter().copied().collect();
        (gaps, track.last)
    };
    summarize(&gaps, last)
}

fn now() -> u64 {
    let time = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_trace_is_tried_again_after_a_pause() {
        let refused = Instant::now();
        assert!(!too_early(None, refused));
        assert!(too_early(Some(refused), refused + Duration::from_secs(1)));
        assert!(!too_early(Some(refused), refused + RETRY_AFTER));
    }

    const FRAME_60: u32 = (TICKS_PER_SECOND / 60) as u32;

    fn steady(count: u64, gap: u32) -> Vec<(u64, u32)> {
        (1..=count).map(|n| (n * u64::from(gap), gap)).collect()
    }

    #[test]
    fn a_steady_game_has_equal_rate_and_lows() {
        let gaps = steady(1200, FRAME_60);
        let frames = summarize(&gaps, gaps.last().unwrap().0).unwrap();
        assert_eq!(frames.fps, 60);
        assert_eq!(frames.low_1, Some(60));
        assert_eq!(frames.low_01, Some(60));
        assert!((frames.frame_ms - 16.67).abs() < 0.05);
        assert_eq!(frames.graph.len(), GRAPH);
    }

    #[test]
    fn stutters_pull_the_lows_down_but_not_the_rate() {
        let mut gaps = steady(1000, FRAME_60);
        for index in (0..1000).step_by(100) {
            gaps[index].1 = FRAME_60 * 4;
        }
        let frames = summarize(&gaps, gaps.last().unwrap().0).unwrap();
        assert_eq!(frames.low_1, Some(15));
        assert!(frames.fps >= 55);
    }

    #[test]
    fn a_game_that_stopped_presenting_reports_nothing() {
        let gaps = steady(100, FRAME_60);
        let later = gaps.last().unwrap().0 + TICKS_PER_SECOND * 3;
        assert_eq!(summarize(&gaps, later), None);
    }

    fn summarize_by_sorting(gaps: &[(u64, u32)], now: u64) -> Option<Frames> {
        let recent: Vec<u32> = gaps
            .iter()
            .filter(|(at, _)| now.saturating_sub(*at) <= TICKS_PER_SECOND)
            .map(|(_, gap)| *gap)
            .collect();
        if recent.is_empty() {
            return None;
        }
        let mean = |values: &[u32]| {
            values.iter().map(|gap| f64::from(*gap)).sum::<f64>() / values.len() as f64
        };
        let mut sorted: Vec<u32> = gaps.iter().map(|(_, gap)| *gap).collect();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let low = |share: usize| {
            let count = sorted.len() / share;
            (count > 0).then(|| rate(mean(&sorted[..count])))
        };
        let from = gaps.len().saturating_sub(GRAPH);
        Some(Frames {
            fps: rate(mean(&recent)),
            frame_ms: milliseconds(mean(&recent).round() as u32),
            low_1: low(100),
            low_01: low(1000),
            graph: gaps[from..]
                .iter()
                .map(|(_, gap)| milliseconds(*gap))
                .collect(),
        })
    }

    #[test]
    fn the_summary_matches_a_full_sort_of_the_frames() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for count in [0, 1, 99, 100, 101, 999, 1000, 4321, 15_000] {
            let mut at = 0u64;
            let gaps: Vec<(u64, u32)> = (0..count)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let gap = 1 + (seed % (LONGEST_FRAME >> (seed >> 60))) as u32;
                    at += u64::from(gap);
                    (at, gap)
                })
                .collect();
            for now in [at, at + TICKS_PER_SECOND / 2, at + TICKS_PER_SECOND * 3] {
                assert_eq!(summarize(&gaps, now), summarize_by_sorting(&gaps, now));
            }
        }
    }

    #[test]
    fn frames_older_than_the_window_are_forgotten() {
        let mut track = Track::default();
        let gap = u64::from(FRAME_60);
        let count = (WINDOW.as_secs() + 5) * 60;
        for frame in 1..=count {
            track.present(frame * gap);
        }
        assert!(track.frames.len() as u64 <= WINDOW.as_secs() * 60 + 1);
        let mut paused = Track::default();
        paused.present(gap);
        paused.present(gap + LONGEST_FRAME * 2);
        assert!(paused.frames.is_empty());
    }

    #[test]
    #[ignore = "needs administrator rights and a window drawing in front"]
    fn the_window_in_front_gets_a_frame_rate() {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        let mut process = 0u32;
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process)) };
        if let Some(chosen) = std::env::var("REWIND_TEST_PROCESS")
            .ok()
            .and_then(|text| text.parse().ok())
        {
            process = chosen;
        }
        follow(process);
        want(true);
        std::thread::sleep(Duration::from_secs(4));
        let frames = read();
        want(false);
        println!("process {process}: {frames:?}");
        assert!(frames.is_some_and(|frames| frames.fps > 0));
    }

    #[test]
    #[ignore = "needs administrator rights and something drawing on screen"]
    fn presents_of_a_running_program_are_seen() {
        use std::collections::HashMap;
        type Seen = HashMap<(u32, u32, u16), u32>;
        static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
        unsafe extern "system" fn count(record: *mut EVENT_RECORD) {
            let header = unsafe { &(*record).EventHeader };
            *SEEN
                .lock()
                .get_or_insert_with(HashMap::new)
                .entry((
                    header.ProcessId,
                    header.ProviderId.data1,
                    header.EventDescriptor.Id,
                ))
                .or_default() += 1;
        }
        start_session().expect("start the trace session");
        let reader = std::thread::spawn(|| {
            let mut name = wide(SESSION);
            let mut log = EVENT_TRACE_LOGFILEW {
                LoggerName: PWSTR(name.as_mut_ptr()),
                ..Default::default()
            };
            log.Anonymous1.ProcessTraceMode =
                PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
            log.Anonymous2.EventRecordCallback = Some(count);
            let handle = unsafe { OpenTraceW(&mut log) };
            let _ = unsafe { ProcessTrace(&[handle], None, None) };
            let _ = unsafe { CloseTrace(handle) };
        });
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(stop_session(), ERROR_SUCCESS);
        reader.join().unwrap();
        let seen = SEEN.lock().take().unwrap_or_default();
        let mut rows: Vec<_> = seen.into_iter().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));
        for ((process, provider, id), count) in
            rows.iter().filter(|row| row.0.2 == KERNEL_PRESENT).take(20)
        {
            println!("pid {process} provider {provider:08x} event {id} seen {count}");
        }
        assert!(
            rows.iter()
                .any(|row| row.0.2 == KERNEL_PRESENT && row.1 > 30)
        );
    }
}
