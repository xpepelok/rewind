use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};
use rewind_trace::{Traced, trace};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_INVALID_CALL,
    DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread, INFINITE,
    SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};
use windows::core::{HSTRING, w};

use crate::audio::{self, AudioControls, AudioSetup};
use crate::catalog;
use crate::clock;
use crate::com::Runtime;
use crate::convert::{Converter, fit};
use crate::device::Gpu;
use crate::duplication::{Acquired, Duplicator};
use crate::encoder::{Encoder, Output};
use crate::error::{CaptureError, Result};
use crate::foreground;
use crate::format::{AudioFormat, HNS_PER_SECOND, Packet, VideoCodec, VideoFormat};
use crate::mux::{Mp4Writer, write_clip};
use crate::naming::{self, Kind};
use crate::ring::Ring;
use crate::snapshot::Image;
use crate::window::WindowCapture;

const RESTART_DELAY: Duration = Duration::from_secs(1);
const IDLE_DELAY: Duration = Duration::from_millis(100);
const IDLE_WAIT: Duration = Duration::from_secs(1);
const ENCODER_POLL: Duration = Duration::from_millis(1);
const FOREGROUND_CHECK: Duration = Duration::from_millis(500);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
const STALE_FRAME: Duration = Duration::from_millis(250);
const IDLE_FRAME: Duration = Duration::from_millis(500);
const KEY_INTERVAL: Duration = Duration::from_secs(1);
const FORMAT_WAIT: Duration = Duration::from_secs(5);
const MAX_LAG_FRAMES: i64 = 4;
const THUMBNAIL_WIDTH: u32 = 320;
const RING_HEADROOM: f64 = 1.5;
const AUDIO_BYTES_PER_SECOND: u64 = 72_000;
const DISK_RESERVE: u64 = 10 * 1024 * 1024 * 1024;
const MEMORY_SHARE: u64 = 4;
const STARTUP_GRACE: Duration = Duration::from_secs(4);
const STALL_AFTER: Duration = Duration::from_secs(5);
const AREA: &str = "recorder";
const BATCH_DELAY: Duration = Duration::from_millis(50);
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const LOSS_DELAY_MAX: Duration = Duration::from_millis(500);
const LOSS_FORGOTTEN: Duration = Duration::from_secs(2);
const LOSS_PATIENCE: Duration = Duration::from_secs(10);
const MODE_SETTLE: Duration = Duration::from_secs(4);
const RENEW_DELAY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loss {
    Away,
    Brief,
    Real,
}

fn device_gone(error: &CaptureError) -> bool {
    matches!(error, CaptureError::Windows(inner) if inner.code() == DXGI_ERROR_DEVICE_REMOVED)
}

fn renewable(error: &CaptureError) -> bool {
    loss(error) != Loss::Real && !device_gone(error)
}

fn renew(shared: &Shared, gpu: &Gpu, size: (u32, u32), lost: u32) -> Result<Option<Duplicator>> {
    let since = Instant::now();
    let mut delay = (RENEW_DELAY * lost).min(LOSS_DELAY_MAX);
    loop {
        if shared.stop.load(Ordering::Relaxed) || !wanted(shared) {
            return Ok(None);
        }
        *shared.pulse.lock() = Some((Instant::now(), false));
        thread::sleep(delay);
        delay = RENEW_DELAY;
        match Duplicator::new(&gpu.device, &gpu.output) {
            Ok(duplicator) if (duplicator.width, duplicator.height) == size => {
                return Ok(Some(duplicator));
            }
            Ok(duplicator) => {
                if since.elapsed() >= MODE_SETTLE {
                    trace!(
                        AREA,
                        "the screen stays at {}x{} instead of {size:?}, taking the new size",
                        duplicator.width,
                        duplicator.height
                    );
                    return Ok(None);
                }
            }
            Err(error) => {
                let waited = match loss(&error) {
                    Loss::Away => !device_gone(&error),
                    Loss::Brief => since.elapsed() < LOSS_PATIENCE,
                    Loss::Real => false,
                };
                if !waited {
                    return Err(error).traced(AREA, "renew desktop duplication");
                }
            }
        }
    }
}

fn loss(error: &CaptureError) -> Loss {
    let CaptureError::Windows(inner) = error else {
        return Loss::Real;
    };
    let code = inner.code();
    if code == DXGI_ERROR_ACCESS_LOST
        || code == DXGI_ERROR_DEVICE_REMOVED
        || code == E_ACCESSDENIED
        || code == DXGI_ERROR_SESSION_DISCONNECTED
    {
        Loss::Away
    } else if code == DXGI_ERROR_INVALID_CALL
        || code == DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
        || code == DXGI_ERROR_UNSUPPORTED
    {
        Loss::Brief
    } else {
        Loss::Real
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioLayout {
    Single,
    Separate,
}

impl AudioLayout {
    pub const fn tracks(self) -> usize {
        audio::track_count(matches!(self, Self::Separate))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecorderConfig {
    pub codec: VideoCodec,
    pub fps: u32,
    pub bitrate: u32,
    pub height: Option<u32>,
    pub replay: Duration,
    pub audio: AudioLayout,
    pub microphone: Option<String>,
    pub capture_desktop: bool,
    pub window_only: bool,
    pub screen: Option<crate::device::Screen>,
    pub gallery: PathBuf,
    pub thumbnails: PathBuf,
    pub temp: PathBuf,
}

pub fn replay_bytes(bitrate: u32, replay: Duration) -> u64 {
    let per_second = u64::from(bitrate) / 8 + AUDIO_BYTES_PER_SECOND;
    (per_second as f64 * replay.as_secs_f64() * RING_HEADROOM) as u64
}

pub fn free_space(directory: &Path) -> Option<u64> {
    let mut probe = directory.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let mut available = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(probe.as_os_str()),
            Some(&mut available),
            None,
            None,
        )
    }
    .ok()?;
    Some(available)
}

fn spool_cap(needed: u64, free: Option<u64>) -> u64 {
    match free {
        Some(free) => needed.min(free.saturating_sub(DISK_RESERVE)),
        None => needed,
    }
}

pub fn free_memory() -> Option<u64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(status.ullAvailPhys)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingPlan {
    pub bytes: u64,
    pub on_disk: bool,
}

fn memory_budget() -> u64 {
    free_memory().map_or(0, |free| free / MEMORY_SHARE)
}

pub fn ring_plan(needed: u64, disk_free: Option<u64>, memory_free: Option<u64>) -> RingPlan {
    let disk = spool_cap(needed, disk_free);
    let memory = memory_free.map_or(0, |free| needed.min(free / MEMORY_SHARE));
    if disk >= memory {
        RingPlan {
            bytes: disk,
            on_disk: true,
        }
    } else {
        RingPlan {
            bytes: memory,
            on_disk: false,
        }
    }
}

impl RecorderConfig {
    fn ring_plan(&self) -> RingPlan {
        ring_plan(
            replay_bytes(self.bitrate, self.replay),
            free_space(&self.temp),
            free_memory(),
        )
    }

    fn ring(&self) -> Ring {
        let plan = self.ring_plan();
        Ring::new(
            self.replay,
            usize::try_from(plan.bytes).unwrap_or(usize::MAX),
            self.audio.tracks(),
            plan.on_disk.then_some(self.temp.as_path()),
        )
        .with_memory_budget(memory_budget)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecorderEvent {
    Encoder(String),
    ReplaySaved { path: PathBuf, thumbnail: PathBuf },
    ReplayFailed(String),
    RecordingStarted,
    RecordingSaved { path: PathBuf, thumbnail: PathBuf },
    ScreenshotSaved(PathBuf),
    Failed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub display_fps: u32,
    pub encoded_fps: u32,
    pub dropped: u32,
    pub buffered: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayHealth {
    Off,
    Starting,
    Running,
    Waiting,
    Stalled(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pulse {
    pub age: Duration,
    pub active: bool,
    pub encoded_fps: u32,
}

pub fn classify(
    replay: bool,
    uptime: Duration,
    pulse: Option<Pulse>,
    failure: Option<String>,
) -> ReplayHealth {
    if !replay {
        return ReplayHealth::Off;
    }
    match pulse {
        Some(pulse) if pulse.age <= STALL_AFTER => {
            if !pulse.active {
                ReplayHealth::Waiting
            } else if pulse.encoded_fps > 0 {
                ReplayHealth::Running
            } else if uptime < STARTUP_GRACE {
                ReplayHealth::Starting
            } else {
                ReplayHealth::Stalled(failure)
            }
        }
        _ if uptime < STARTUP_GRACE => ReplayHealth::Starting,
        _ => ReplayHealth::Stalled(failure),
    }
}

#[derive(Default)]
struct Requests {
    keyframe: bool,
    screenshot: Option<PathBuf>,
    thumbnail: Option<PathBuf>,
}

enum Delivery {
    Format(VideoFormat),
    Packets(Vec<Packet>),
}

#[derive(Default)]
struct Backlog {
    deliveries: Vec<Delivery>,
    bytes: usize,
    parked: bool,
    prompt: bool,
    closed: bool,
}

#[derive(Default)]
struct Inbox {
    backlog: Mutex<Backlog>,
    bell: Condvar,
}

impl Inbox {
    fn send(&self, delivery: Delivery) {
        let mut backlog = self.backlog.lock();
        if backlog.closed {
            return;
        }
        if let Delivery::Packets(packets) = &delivery {
            backlog.bytes += packets
                .iter()
                .map(|packet| packet.data.len())
                .sum::<usize>();
        }
        backlog.deliveries.push(delivery);
        if backlog.parked || backlog.prompt || backlog.bytes >= BATCH_BYTES {
            self.bell.notify_one();
        }
    }

    fn take(&self) -> Vec<Delivery> {
        let mut backlog = self.backlog.lock();
        backlog.bytes = 0;
        std::mem::take(&mut backlog.deliveries)
    }

    fn set_prompt(&self, prompt: bool) {
        self.backlog.lock().prompt = prompt;
    }

    fn close(&self) {
        self.backlog.lock().closed = true;
        self.bell.notify_one();
    }

    fn wait(&self, idle: bool) -> bool {
        let mut backlog = self.backlog.lock();
        if idle {
            while backlog.deliveries.is_empty() && !backlog.closed {
                backlog.parked = true;
                self.bell.wait(&mut backlog);
                backlog.parked = false;
            }
        }
        let deadline = Instant::now() + BATCH_DELAY;
        while !backlog.closed
            && backlog.bytes < BATCH_BYTES
            && !(backlog.prompt && !backlog.deliveries.is_empty())
            && !self.bell.wait_until(&mut backlog, deadline).timed_out()
        {}
        !backlog.closed
    }
}

struct Recording {
    sender: mpsc::Sender<Output>,
    briefed: bool,
    path: PathBuf,
    started: Instant,
}

type Events = Box<dyn Fn(RecorderEvent) + Send + Sync>;

#[derive(Default)]
struct Wake {
    generation: Mutex<u64>,
    condvar: Condvar,
}

impl Wake {
    fn seen(&self) -> u64 {
        *self.generation.lock()
    }

    fn nudge(&self) {
        *self.generation.lock() += 1;
        self.condvar.notify_all();
    }

    fn wait(&self, seen: u64, timeout: Duration) {
        let mut generation = self.generation.lock();
        if *generation == seen {
            self.condvar.wait_for(&mut generation, timeout);
        }
    }
}

struct Shared {
    config: RecorderConfig,
    controls: Arc<AudioControls>,
    stop: AtomicBool,
    replay: AtomicBool,
    saving: AtomicBool,
    monitor: AtomicBool,
    ring: Mutex<Ring>,
    video_format: Mutex<Option<VideoFormat>>,
    audio_formats: Mutex<Vec<AudioFormat>>,
    recording: Mutex<Option<Recording>>,
    requests: Mutex<Requests>,
    stats: Mutex<Stats>,
    pulse: Mutex<Option<(Instant, bool)>>,
    failure: Mutex<Option<String>>,
    marks: Mutex<Vec<i64>>,
    failed_window: Mutex<Option<isize>>,
    started: Instant,
    wake: Wake,
    inbox: Inbox,
    events: Events,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayWindow {
    pub start: i64,
    pub end: i64,
    pub marks: Vec<i64>,
}

impl Shared {
    fn new(
        config: RecorderConfig,
        controls: Arc<AudioControls>,
        replay: bool,
        events: impl Fn(RecorderEvent) + Send + Sync + 'static,
    ) -> Self {
        let ring = config.ring();
        Self {
            config,
            controls,
            stop: AtomicBool::new(false),
            replay: AtomicBool::new(replay),
            saving: AtomicBool::new(false),
            monitor: AtomicBool::new(false),
            ring: Mutex::new(ring),
            video_format: Mutex::new(None),
            audio_formats: Mutex::new(Vec::new()),
            recording: Mutex::new(None),
            requests: Mutex::new(Requests::default()),
            stats: Mutex::new(Stats::default()),
            pulse: Mutex::new(None),
            failure: Mutex::new(None),
            marks: Mutex::new(Vec::new()),
            failed_window: Mutex::new(None),
            started: Instant::now(),
            wake: Wake::default(),
            inbox: Inbox::default(),
            events: Box::new(events),
        }
    }

    fn deliver(&self, output: Output) {
        self.inbox.send(match output {
            Output::Format(format) => Delivery::Format(format),
            Output::Packet(packet) => Delivery::Packets(vec![packet]),
        });
    }

    fn ring(&self) -> MutexGuard<'_, Ring> {
        let mut ring = self.ring.lock();
        self.absorb(&mut ring, false);
        ring
    }

    fn absorb(&self, ring: &mut Ring, may_open: bool) -> bool {
        let deliveries = self.inbox.take();
        let any = !deliveries.is_empty();
        for delivery in deliveries {
            match delivery {
                Delivery::Format(format) => {
                    if let Some(recording) = self.recording.lock().as_mut() {
                        recording.briefed = true;
                        recording.sender.send(Output::Format(format.clone())).ok();
                    }
                    ring.adopt(format);
                }
                Delivery::Packets(packets) => {
                    for packet in packets {
                        self.store(ring, packet, may_open);
                    }
                }
            }
        }
        any
    }

    fn store(&self, ring: &mut Ring, packet: Packet, may_open: bool) {
        if let Some(recording) = self.recording.lock().as_mut() {
            if !std::mem::replace(&mut recording.briefed, true)
                && let Some(format) = ring.format()
            {
                recording.sender.send(Output::Format(format.clone())).ok();
            }
            recording.sender.send(Output::Packet(packet.clone())).ok();
        }
        if self.replay.load(Ordering::Relaxed) {
            ring.admit(packet, may_open);
        }
    }

    fn encoding(&self) -> bool {
        self.replay.load(Ordering::Relaxed) || self.recording.lock().is_some()
    }

    fn emit(&self, event: RecorderEvent) {
        (self.events)(event);
    }

    fn begin_save(&self) -> bool {
        !self.saving.swap(true, Ordering::AcqRel)
    }

    fn end_save(&self, outcome: Result<Vec<RecorderEvent>>) {
        self.saving.store(false, Ordering::Release);
        match outcome {
            Ok(events) => {
                trace!(AREA, "replay save finished: {events:?}");
                events.into_iter().for_each(|event| self.emit(event));
            }
            Err(error) => {
                trace!(AREA, "FAILED replay save: {error:?}");
                self.emit(RecorderEvent::ReplayFailed(error.to_string()));
            }
        }
    }

    fn take(
        &self,
        snapshot: impl FnOnce(&Ring) -> Option<crate::ring::Clip>,
        start_over: bool,
    ) -> Option<crate::ring::Clip> {
        let mut ring = self.ring();
        let clip = snapshot(&ring);
        if start_over && clip.is_some() {
            self.start_over(&mut ring);
        }
        clip
    }

    fn start_over(&self, ring: &mut Ring) {
        ring.clear();
        self.marks.lock().clear();
        self.requests.lock().keyframe = true;
        self.wake.nudge();
    }

    fn fail(&self, error: &CaptureError) {
        let reason = error.to_string();
        trace!(AREA, "FAILED capture, reported to the app: {error:?}");
        *self.failure.lock() = Some(reason.clone());
        self.emit(RecorderEvent::Failed(reason));
    }
}

pub struct Recorder {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct Previews {
    shared: Arc<Shared>,
}

impl Previews {
    pub fn render(&self, times: &[i64], directory: &Path, width: u32) -> Vec<Option<PathBuf>> {
        let Ok(_runtime) = Runtime::enter() else {
            return vec![None; times.len()];
        };
        let Some(video) = self.shared.video_format.lock().clone() else {
            return vec![None; times.len()];
        };
        std::fs::create_dir_all(directory).ok();
        times
            .iter()
            .enumerate()
            .map(|(index, time)| {
                let clip = self.shared.ring().keyframe_at(*time)?;
                let video = clip.format.as_ref().unwrap_or(&video);
                let movie = directory.join(format!("{index}.mp4"));
                let picture = directory.join(format!("{index}.png"));
                let made = write_clip(&movie, video, &[], &clip).is_ok()
                    && rewind_media::thumbnail(&movie, Duration::ZERO, width, &picture).is_ok();
                std::fs::remove_file(&movie).ok();
                made.then_some(picture)
            })
            .collect()
    }
}

impl Recorder {
    pub fn start(
        config: RecorderConfig,
        controls: Arc<AudioControls>,
        replay: bool,
        events: impl Fn(RecorderEvent) + Send + Sync + 'static,
    ) -> Self {
        trace!(
            AREA,
            "recorder starting, replay {replay}, plan {:?}, free disk {:?}, free memory {:?}, config {config:?}",
            config.ring_plan(),
            free_space(&config.temp),
            free_memory()
        );
        catalog::warm_up();
        let shared = Arc::new(Shared::new(config, controls, replay, events));
        let video = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("rewind-video".to_owned())
                .spawn(move || video_loop(&shared))
        };
        let audio = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("rewind-audio".to_owned())
                .spawn(move || audio_loop(&shared))
        };
        let store = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("rewind-store".to_owned())
                .spawn(move || store_loop(&shared))
        };
        let threads = [video, audio, store]
            .into_iter()
            .filter_map(|thread| match thread {
                Ok(thread) => Some(thread),
                Err(error) => {
                    shared.fail(&error.into());
                    None
                }
            })
            .collect();
        Self { shared, threads }
    }

    pub fn config(&self) -> &RecorderConfig {
        &self.shared.config
    }

    pub fn stats(&self) -> Stats {
        *self.shared.stats.lock()
    }

    pub fn replay_health(&self) -> ReplayHealth {
        let pulse = (*self.shared.pulse.lock()).map(|(at, active)| Pulse {
            age: at.elapsed(),
            active,
            encoded_fps: self.shared.stats.lock().encoded_fps,
        });
        classify(
            self.replay_enabled(),
            self.shared.started.elapsed(),
            pulse,
            self.shared.failure.lock().clone(),
        )
    }

    pub fn replay_enabled(&self) -> bool {
        self.shared.replay.load(Ordering::Relaxed)
    }

    pub fn set_replay(&self, enabled: bool) {
        trace!(AREA, "replay switched to {enabled}");
        drop(self.shared.ring());
        self.shared.replay.store(enabled, Ordering::Relaxed);
        if enabled {
            self.shared.requests.lock().keyframe = true;
        } else {
            self.shared.ring().clear();
        }
        self.shared.wake.nudge();
    }

    pub fn set_monitor(&self, enabled: bool) {
        self.shared.monitor.store(enabled, Ordering::Relaxed);
        self.shared.wake.nudge();
    }

    pub fn is_recording(&self) -> bool {
        self.shared.recording.lock().is_some()
    }

    pub fn recording_elapsed(&self) -> Option<Duration> {
        self.shared
            .recording
            .lock()
            .as_ref()
            .map(|recording| recording.started.elapsed())
    }

    pub fn is_saving(&self) -> bool {
        self.shared.saving.load(Ordering::Acquire)
    }

    pub fn save_replay(&self) -> bool {
        if !self.shared.begin_save() {
            trace!(AREA, "replay save refused, another save is still running");
            return false;
        }
        let path = naming::next_path(&self.shared.config.gallery, Kind::Replay);
        trace!(
            AREA,
            "saving the replay to {path:?}, buffered {:?}, health {:?}",
            self.shared.ring().buffered(),
            self.replay_health()
        );
        let thumbnail = naming::thumbnail_path(&self.shared.config.thumbnails, &path);
        self.shared.requests.lock().thumbnail = Some(thumbnail.clone());
        self.shared.wake.nudge();
        let clip = self
            .shared
            .take(|ring| ring.snapshot(self.shared.config.replay), true);
        let shared = self.shared.clone();
        let spawned = thread::Builder::new()
            .name("rewind-save".to_owned())
            .spawn(move || {
                let saved = write_snapshot(&shared, &path, clip)
                    .map(|()| vec![RecorderEvent::ReplaySaved { path, thumbnail }]);
                shared.end_save(saved);
            });
        if let Err(error) = spawned {
            self.shared.end_save(Err(error.into()));
        }
        true
    }

    pub fn previews(&self) -> Previews {
        Previews {
            shared: self.shared.clone(),
        }
    }

    pub fn mark(&self) -> bool {
        let Some(newest) = self.shared.ring().newest() else {
            return false;
        };
        self.shared.marks.lock().push(newest);
        true
    }

    pub fn replay_window(&self) -> Option<ReplayWindow> {
        let (start, end) = self.shared.ring().span()?;
        let mut marks = self.shared.marks.lock();
        marks.retain(|mark| *mark >= start);
        Some(ReplayWindow {
            start,
            end,
            marks: marks.clone(),
        })
    }

    pub fn save_replay_ranges(&self, ranges: Vec<(i64, i64)>, start_over: bool) -> bool {
        if !self.shared.begin_save() {
            trace!(
                AREA,
                "replay range save refused, another save is still running"
            );
            return false;
        }
        trace!(
            AREA,
            "saving replay ranges {ranges:?}, start over {start_over}, buffer span {:?}",
            self.shared.ring().span()
        );
        let clips: Vec<_> = ranges
            .into_iter()
            .filter_map(|(from, to)| {
                self.shared
                    .take(|ring| ring.snapshot_range(from, to), false)
            })
            .collect();
        if start_over && !clips.is_empty() {
            self.shared.start_over(&mut self.shared.ring());
        }
        let shared = self.shared.clone();
        let spawned = thread::Builder::new()
            .name("rewind-save".to_owned())
            .spawn(move || {
                let saved = save_clips(&shared, clips);
                shared.end_save(saved);
            });
        if let Err(error) = spawned {
            self.shared.end_save(Err(error.into()));
        }
        true
    }

    pub fn toggle_recording(&self) {
        self.shared.inbox.set_prompt(true);
        drop(self.shared.ring());
        let mut recording = self.shared.recording.lock();
        if let Some(active) = recording.take() {
            trace!(
                AREA,
                "recording stop requested for {:?} after {:?}",
                active.path,
                active.started.elapsed()
            );
            let thumbnail = naming::thumbnail_path(&self.shared.config.thumbnails, &active.path);
            self.shared.requests.lock().thumbnail = Some(thumbnail);
            self.shared.wake.nudge();
            self.shared.inbox.set_prompt(false);
            return;
        }
        let path = naming::next_path(&self.shared.config.gallery, Kind::Recording);
        trace!(AREA, "recording start requested, file {path:?}");
        let (sender, receiver) = mpsc::channel();
        let shared = self.shared.clone();
        let writer_path = path.clone();
        let spawned = thread::Builder::new()
            .name("rewind-record".to_owned())
            .spawn(move || {
                let mut saved = Vec::new();
                let outcome = record(&shared, &writer_path, &receiver, &mut saved);
                if let Err(error) = outcome {
                    trace!(AREA, "FAILED recording to {writer_path:?}: {error:?}");
                    shared.fail(&error);
                    if !saved.is_empty() {
                        receiver.iter().for_each(drop);
                    }
                }
                for path in saved {
                    let thumbnail = naming::thumbnail_path(&shared.config.thumbnails, &path);
                    trace!(AREA, "recording written to {path:?}");
                    shared.emit(RecorderEvent::RecordingSaved { path, thumbnail });
                }
            });
        match spawned {
            Ok(_) => {
                *recording = Some(Recording {
                    sender,
                    briefed: false,
                    path,
                    started: Instant::now(),
                });
                self.shared.requests.lock().keyframe = true;
                self.shared.wake.nudge();
                self.shared.emit(RecorderEvent::RecordingStarted);
            }
            Err(error) => {
                self.shared.inbox.set_prompt(false);
                self.shared.fail(&error.into());
            }
        }
    }

    pub fn screenshot(&self) {
        let path = naming::next_path(&self.shared.config.gallery, Kind::Screenshot);
        trace!(AREA, "screenshot requested, file {path:?}");
        self.shared.requests.lock().screenshot = Some(path);
        self.shared.wake.nudge();
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        trace!(
            AREA,
            "recorder stopping, recording active {}, replay {}",
            self.is_recording(),
            self.replay_enabled()
        );
        drop(self.shared.ring());
        self.shared.recording.lock().take();
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.inbox.close();
        self.shared.wake.nudge();
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                trace!(AREA, "FAILED a recorder thread panicked");
            }
        }
        trace!(AREA, "recorder stopped");
    }
}

fn save_clips(shared: &Shared, clips: Vec<crate::ring::Clip>) -> Result<Vec<RecorderEvent>> {
    if clips.is_empty() {
        return Err(CaptureError::Empty);
    }
    let mut saved = Vec::with_capacity(clips.len());
    for clip in clips {
        let path = naming::next_path(&shared.config.gallery, Kind::Replay);
        let thumbnail = naming::thumbnail_path(&shared.config.thumbnails, &path);
        write_snapshot(shared, &path, Some(clip))?;
        rewind_media::thumbnail(&path, Duration::ZERO, THUMBNAIL_WIDTH, &thumbnail)
            .traced(AREA, "make a thumbnail of the saved replay")
            .ok();
        saved.push(RecorderEvent::ReplaySaved { path, thumbnail });
    }
    Ok(saved)
}

fn write_snapshot(shared: &Shared, path: &Path, clip: Option<crate::ring::Clip>) -> Result<()> {
    let _runtime = Runtime::enter().traced(AREA, "enter the COM runtime for a save")?;
    let clip = clip
        .ok_or(CaptureError::Empty)
        .traced(AREA, "take frames out of the replay buffer, it is empty")?;
    let video = clip
        .format
        .clone()
        .or_else(|| shared.video_format.lock().clone())
        .ok_or(CaptureError::NoFormat)
        .traced(
            AREA,
            "read the video format, the encoder has produced nothing yet",
        )?;
    let audio = shared.audio_formats.lock().clone();
    trace!(
        AREA,
        "writing a clip to {path:?}, video {}x{}, audio tracks {}",
        video.width,
        video.height,
        audio.len()
    );
    write_clip(path, &video, &audio, &clip).traced(AREA, "write the clip file")
}

fn wait_for_formats(shared: &Shared) -> Result<(VideoFormat, Vec<AudioFormat>)> {
    let deadline = Instant::now() + FORMAT_WAIT;
    loop {
        if let Some(video) = shared.video_format.lock().clone() {
            return Ok((video, shared.audio_formats.lock().clone()));
        }
        if Instant::now() > deadline {
            trace!(
                AREA,
                "FAILED the encoder gave no video format in {FORMAT_WAIT:?}"
            );
            return Err(CaptureError::NoFormat);
        }
        thread::sleep(IDLE_DELAY);
    }
}

fn record(
    shared: &Shared,
    path: &Path,
    feed: &mpsc::Receiver<Output>,
    saved: &mut Vec<PathBuf>,
) -> Result<()> {
    let _runtime = Runtime::enter().traced(AREA, "enter the COM runtime for a recording")?;
    let mut path = path.to_path_buf();
    let mut format = None;
    loop {
        let first = loop {
            match feed.recv() {
                Ok(Output::Format(next)) => format = Some(next),
                Ok(Output::Packet(packet))
                    if packet.track == crate::format::Track::Video && packet.keyframe =>
                {
                    break packet;
                }
                Ok(Output::Packet(_)) => {}
                Err(_) if !saved.is_empty() => return Ok(()),
                Err(_) => {
                    return Err(CaptureError::Empty).traced(
                        AREA,
                        "wait for the first keyframe, the recording ended before it",
                    );
                }
            }
        };
        if let Some(previous) = saved.last() {
            let next = naming::next_part(previous);
            if let Some(active) = shared.recording.lock().as_mut()
                && active.path == *previous
            {
                active.path.clone_from(&next);
            }
            path = next;
        }
        let (published, audio) = wait_for_formats(shared)?;
        let video = format.take().unwrap_or(published);
        format = record_part(&path, &video, &audio, first, feed)?;
        saved.push(path.clone());
        if format.is_none() {
            return Ok(());
        }
        trace!(
            AREA,
            "the video format changed, {path:?} is finished and the recording goes on in a new file"
        );
    }
}

fn record_part(
    path: &Path,
    video: &VideoFormat,
    audio: &[AudioFormat],
    first: Packet,
    feed: &mpsc::Receiver<Output>,
) -> Result<Option<VideoFormat>> {
    let mut writer = Mp4Writer::create(path, video, audio, first.pts)
        .traced(AREA, "create the recording file")?;
    trace!(
        AREA,
        "recording file {path:?} created, video {}x{}, audio tracks {}",
        video.width,
        video.height,
        audio.len()
    );
    let mut pending = first;
    let mut changed = None;
    while let Ok(output) = feed.recv() {
        let packet = match output {
            Output::Packet(packet) => packet,
            Output::Format(format) if format.shares_track_with(video) => continue,
            Output::Format(format) => {
                changed = Some(format);
                break;
            }
        };
        if packet.track == crate::format::Track::Video {
            let mut previous = std::mem::replace(&mut pending, packet);
            if pending.pts > previous.pts {
                previous.duration = pending.pts - previous.pts;
            }
            writer
                .write(&previous)
                .traced(AREA, "write a video packet to the recording")?;
        } else {
            writer
                .write(&packet)
                .traced(AREA, "write an audio packet to the recording")?;
        }
    }
    writer
        .write(&pending)
        .traced(AREA, "write the last video packet to the recording")?;
    writer
        .finish()
        .traced(AREA, "finalize the recording file")?;
    Ok(changed)
}

fn store_loop(shared: &Shared) {
    let mut run = Vec::new();
    let mut idle = true;
    loop {
        let open = shared.inbox.wait(idle);
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let (absorbed, batch) = {
            let mut ring = shared.ring.lock();
            (shared.absorb(&mut ring, true), ring.batch())
        };
        idle = !absorbed && batch.is_none();
        if let Some(batch) = batch {
            let written = batch.write(&mut run);
            drop(batch);
            let leftover = shared.ring.lock().settle(written);
            if let Some(leftover) = leftover {
                leftover.cut();
            }
        }
        if !open {
            return;
        }
    }
}

fn audio_loop(shared: &Shared) {
    let setup = AudioSetup {
        separate_tracks: shared.config.audio == AudioLayout::Separate,
        microphone: shared.config.microphone.clone(),
    };
    while !shared.stop.load(Ordering::Relaxed) {
        let seen = shared.wake.seen();
        if !shared.encoding() {
            shared.wake.wait(seen, IDLE_WAIT);
            continue;
        }
        let result = audio::run(
            &setup,
            &shared.controls,
            || !shared.stop.load(Ordering::Relaxed) && shared.encoding(),
            |formats| *shared.audio_formats.lock() = formats,
            |packets| shared.inbox.send(Delivery::Packets(packets)),
        );
        if let Err(error) = result {
            trace!(
                AREA,
                "audio session ended with an error, restarting in {RESTART_DELAY:?}"
            );
            shared.fail(&error);
            thread::sleep(RESTART_DELAY);
        }
    }
}

fn video_loop(shared: &Shared) {
    let _boost = Boost::enter();
    let mut losses = 0u32;
    let mut outage: Option<Instant> = None;
    let mut last_loss: Option<Instant> = None;
    while !shared.stop.load(Ordering::Relaxed) {
        let seen = shared.wake.seen();
        if !wanted(shared) {
            shared.wake.wait(seen, IDLE_WAIT);
            continue;
        }
        let began = Instant::now();
        let settling = last_loss.is_some_and(|at| at.elapsed() < MODE_SETTLE);
        let outcome = video_session(shared, settling);
        if began.elapsed() > LOSS_FORGOTTEN {
            losses = 0;
            outage = None;
        }
        if let Err(error) = outcome {
            let kind = loss(&error);
            let since = *outage.get_or_insert_with(Instant::now);
            let lost = match kind {
                Loss::Away => true,
                Loss::Brief => since.elapsed() < LOSS_PATIENCE,
                Loss::Real => false,
            };
            trace!(
                AREA,
                "FAILED video session, {kind:?}, desktop access lost {lost}, outage lasts {:?}, restarting: {error:?}",
                since.elapsed()
            );
            if lost {
                last_loss = Some(Instant::now());
                *shared.pulse.lock() = Some((Instant::now(), false));
            } else {
                shared.fail(&error);
            }
            losses = if lost { losses + 1 } else { 0 };
            thread::sleep(if lost {
                (IDLE_DELAY * losses).min(LOSS_DELAY_MAX)
            } else {
                RESTART_DELAY
            });
        }
    }
}

struct Boost {
    task: Option<HANDLE>,
}

impl Boost {
    fn enter() -> Self {
        let mut index = 0u32;
        let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut index) }.ok();
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        Self { task }
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = unsafe { AvRevertMmThreadCharacteristics(task) };
        }
    }
}

struct Pacer {
    timer: HANDLE,
    interval: i64,
    next: i64,
}

impl Pacer {
    fn new(fps: u32) -> Result<Self> {
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }?;
        Ok(Self {
            timer,
            interval: HNS_PER_SECOND / i64::from(fps.max(1)),
            next: clock::now(),
        })
    }

    fn catch_up(&mut self, tick: i64) -> i64 {
        let now = clock::now();
        if now - tick < self.interval {
            return tick;
        }
        self.next = now + self.interval;
        now
    }

    fn wait(&mut self) -> i64 {
        let now = clock::now();
        if self.next > now {
            let due = -(self.next - now);
            if unsafe { SetWaitableTimer(self.timer, &due, 0, None, None, false) }.is_ok() {
                unsafe { WaitForSingleObject(self.timer, INFINITE) };
            }
        } else if now - self.next > self.interval * MAX_LAG_FRAMES {
            self.next = now;
        }
        let tick = self.next;
        self.next += self.interval;
        tick
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.timer) };
    }
}

struct Counters {
    window: Instant,
    presents: u32,
    encoded: u32,
    dropped: u32,
}

impl Counters {
    fn new() -> Self {
        Self {
            window: Instant::now(),
            presents: 0,
            encoded: 0,
            dropped: 0,
        }
    }

    fn publish(&mut self, shared: &Shared, active: bool) {
        let elapsed = self.window.elapsed();
        if elapsed < STATS_INTERVAL {
            return;
        }
        *shared.pulse.lock() = Some((Instant::now(), active));
        let scale = |count: u32| (f64::from(count) / elapsed.as_secs_f64()).round() as u32;
        let fresh = shared.ring.try_lock().map(|ring| ring.buffered());
        let mut stats = shared.stats.lock();
        let buffered = fresh.unwrap_or(stats.buffered);
        *stats = Stats {
            display_fps: scale(self.presents),
            encoded_fps: scale(self.encoded),
            dropped: self.dropped,
            buffered,
        };
        *self = Self::new();
    }
}

fn snapshot_requests(shared: &Shared, gpu: &Gpu, texture: &ID3D11Texture2D) -> Result<()> {
    let (screenshot, thumbnail) = {
        let mut requests = shared.requests.lock();
        (requests.screenshot.take(), requests.thumbnail.take())
    };
    if screenshot.is_none() && thumbnail.is_none() {
        return Ok(());
    }
    let image = Arc::new(Image::capture(&gpu.device, &gpu.context, texture)?);
    let saved = screenshot.clone();
    let targets = [(screenshot, None), (thumbnail, Some(THUMBNAIL_WIDTH))];
    for (path, max_width) in targets {
        let Some(path) = path else {
            continue;
        };
        let image = image.clone();
        thread::Builder::new()
            .name("rewind-snapshot".to_owned())
            .spawn(move || {
                image
                    .save(&[(&path, max_width)])
                    .traced(AREA, "save a screenshot or thumbnail")
                    .ok();
            })?;
    }
    if let Some(path) = saved {
        shared.emit(RecorderEvent::ScreenshotSaved(path));
    }
    Ok(())
}

fn wanted(shared: &Shared) -> bool {
    shared.encoding() || shared.monitor.load(Ordering::Relaxed) || pending_snapshot(shared)
}

fn pending_snapshot(shared: &Shared) -> bool {
    let requests = shared.requests.lock();
    requests.screenshot.is_some() || requests.thumbnail.is_some()
}

enum Source {
    Desktop(Duplicator),
    Window(WindowCapture),
}

impl Source {
    fn open(shared: &Shared, gpu: &Gpu) -> Result<Self> {
        if shared.config.window_only
            && let Some(window) = foreground::game_window()
            && *shared.failed_window.lock() != Some(window.0 as isize)
        {
            match WindowCapture::new(&gpu.device, window)
                .traced(AREA, "capture only the game window")
            {
                Ok(capture) => {
                    trace!(AREA, "capturing only the game window {:?}", window.0);
                    return Ok(Self::Window(capture));
                }
                Err(_) => {
                    trace!(
                        AREA,
                        "window {:?} cannot be captured alone, using the whole screen for it",
                        window.0
                    );
                    *shared.failed_window.lock() = Some(window.0 as isize);
                }
            }
        }
        trace!(AREA, "capturing the whole screen");
        Ok(Self::Desktop(
            Duplicator::new(&gpu.device, &gpu.output).traced(AREA, "start desktop duplication")?,
        ))
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Desktop(duplicator) => (duplicator.width, duplicator.height),
            Self::Window(capture) => (capture.width, capture.height),
        }
    }

    fn acquire(&mut self, wait: Duration) -> Result<Option<Acquired>> {
        match self {
            Self::Desktop(duplicator) => duplicator
                .acquire(u32::try_from(wait.as_millis()).unwrap_or(u32::MAX))
                .map(Some),
            Self::Window(capture) => capture.acquire(),
        }
    }

    fn release(&mut self) {
        match self {
            Self::Desktop(duplicator) => duplicator.release(),
            Self::Window(capture) => capture.release(),
        }
    }

    fn outdated(&self, shared: &Shared) -> bool {
        if !shared.config.window_only {
            return false;
        }
        match self {
            Self::Window(capture) => !capture.is_open(),
            Self::Desktop(_) => foreground::game_window()
                .is_some_and(|window| *shared.failed_window.lock() != Some(window.0 as isize)),
        }
    }

    const fn is_window(&self) -> bool {
        matches!(self, Self::Window(_))
    }
}

fn video_session(shared: &Shared, settling: bool) -> Result<()> {
    trace!(AREA, "video session starting");
    let _runtime = Runtime::enter().traced(AREA, "enter the COM runtime for video")?;
    let config = &shared.config;
    let gpu = Gpu::open(config.screen).traced(AREA, "open the graphics adapter")?;
    let mut capture = Source::open(shared, &gpu)?;
    let source = capture.size();
    let target = fit(source, config.height);
    trace!(AREA, "capture size {source:?}, encoded size {target:?}");
    let resized = shared
        .video_format
        .lock()
        .as_ref()
        .is_some_and(|format| (format.width, format.height) != target);
    if settling && resized {
        trace!(
            AREA,
            "the screen mode is still changing, size {target:?} is not kept, waiting for it to settle"
        );
        *shared.pulse.lock() = Some((Instant::now(), false));
        thread::sleep(IDLE_DELAY);
        return Ok(());
    }
    let mut converter = Converter::new(&gpu.device, &gpu.context, source, target, config.fps)
        .traced(AREA, "create the colour converter")?;
    let mut encoder = Encoder::new(
        &gpu.device,
        gpu.luid,
        config.codec,
        target,
        config.fps,
        config.bitrate,
    )
    .traced(AREA, "create the video encoder")?;
    shared.failure.lock().take();
    shared.emit(RecorderEvent::Encoder(encoder.name.clone()));

    let mut pacer = Pacer::new(config.fps).traced(AREA, "create the frame timer")?;
    let mut counters = Counters::new();
    let mut last: Option<ID3D11Texture2D> = None;
    let mut force_keyframe = true;
    let mut allowed = true;
    let mut checked = Instant::now() - FOREGROUND_CHECK;
    let mut fresh = Instant::now();
    let mut published = false;
    let mut last_encoded = Instant::now() - IDLE_FRAME;
    let mut last_key = Instant::now() - KEY_INTERVAL;
    let mut retry = false;
    let mut lost = 0u32;

    let frame_interval = Duration::from_secs(1) / config.fps.max(1);

    while !shared.stop.load(Ordering::Relaxed) {
        let mut fresh_frame = false;
        let encoding = shared.encoding();
        if !wanted(shared) {
            trace!(AREA, "video session idle, nothing needs frames");
            return Ok(());
        }
        let mut pts = pacer.wait();
        if checked.elapsed() >= FOREGROUND_CHECK {
            checked = Instant::now();
            if capture.outdated(shared) {
                trace!(
                    AREA,
                    "the captured window changed, reopening the video session"
                );
                return Ok(());
            }
            let now_allowed =
                capture.is_window() || config.capture_desktop || foreground::is_fullscreen_app();
            if now_allowed && !allowed {
                force_keyframe = true;
            }
            if now_allowed != allowed {
                trace!(AREA, "capture allowed is now {now_allowed}");
            }
            allowed = now_allowed;
        }
        let monitor = shared.monitor.load(Ordering::Relaxed);
        let wait =
            if capture.is_window() || !(encoding && allowed || monitor) || pending_snapshot(shared)
            {
                Duration::ZERO
            } else if !encoder.settled() {
                frame_interval
            } else if encoding && allowed && last.is_some() {
                IDLE_DELAY.min(IDLE_FRAME.saturating_sub(last_encoded.elapsed()))
            } else {
                IDLE_DELAY
            };
        let acquired = match capture.acquire(wait) {
            Err(error) if !capture.is_window() && renewable(&error) => {
                lost += 1;
                trace!(
                    AREA,
                    "desktop duplication lost, loss {lost} in a row, renewing it and keeping the encoder: {error:?}"
                );
                capture.release();
                drop(capture);
                let Some(renewed) = renew(shared, &gpu, source, lost)? else {
                    trace!(
                        AREA,
                        "desktop duplication was not renewed at the same size, reopening the video session"
                    );
                    return Ok(());
                };
                trace!(AREA, "desktop duplication renewed");
                capture = Source::Desktop(renewed);
                continue;
            }
            other => other.traced(AREA, "acquire a frame")?,
        };
        let Some(acquired) = acquired else {
            trace!(
                AREA,
                "the captured window closed, reopening the video session"
            );
            return Ok(());
        };
        if !wait.is_zero() {
            pts = pacer.catch_up(pts);
        }
        match acquired {
            Acquired::Frame { texture, presents } => {
                fresh = Instant::now();
                lost = 0;
                counters.presents += presents;
                snapshot_requests(shared, &gpu, &texture)
                    .traced(AREA, "take a screenshot or thumbnail of the frame")?;
                if encoding && allowed {
                    if retry {
                        counters.dropped += 1;
                    }
                    last = Some(
                        converter
                            .convert(&texture)
                            .traced(AREA, "convert a frame for the encoder")?,
                    );
                    fresh_frame = true;
                }
            }
            Acquired::Timeout => {
                if !capture.is_window() && pending_snapshot(shared) && fresh.elapsed() > STALE_FRAME
                {
                    capture.release();
                    drop(capture);
                    trace!(
                        AREA,
                        "no fresh frame for a pending snapshot, restarting duplication"
                    );
                    capture = Source::Desktop(
                        Duplicator::new(&gpu.device, &gpu.output)
                            .traced(AREA, "restart desktop duplication")?,
                    );
                    fresh = Instant::now();
                }
            }
        }
        capture.release();
        if !(encoding && allowed) {
            encoder
                .poll(&mut |output| shared.deliver(output))
                .traced(AREA, "collect encoder output")?;
            last = None;
            retry = false;
            counters.publish(shared, false);
            if !shared.monitor.load(Ordering::Relaxed) && !pending_snapshot(shared) {
                thread::sleep(IDLE_DELAY);
            }
            continue;
        }
        let Some(frame) = &last else {
            continue;
        };
        if !fresh_frame && !retry && last_encoded.elapsed() < IDLE_FRAME {
            encoder
                .poll(&mut |output| shared.deliver(output))
                .traced(AREA, "collect encoder output")?;
            counters.publish(shared, true);
            continue;
        }
        encoder
            .poll(&mut |output| shared.deliver(output))
            .traced(AREA, "collect encoder output")?;
        let busy_since = Instant::now();
        while !encoder.ready() && busy_since.elapsed() < frame_interval {
            thread::sleep(ENCODER_POLL);
            encoder
                .poll(&mut |output| shared.deliver(output))
                .traced(AREA, "collect encoder output")?;
        }
        let requested = std::mem::take(&mut shared.requests.lock().keyframe);
        let keyframe = force_keyframe || requested || last_key.elapsed() >= KEY_INTERVAL;
        if encoder
            .encode(frame, pts, keyframe, &mut |output| shared.deliver(output))
            .traced(AREA, "encode a frame")?
        {
            counters.encoded += 1;
            retry = false;
            force_keyframe = false;
            last_encoded = Instant::now();
            if keyframe {
                last_key = last_encoded;
            }
        } else {
            retry = true;
        }
        if !published && let Some(format) = encoder.format() {
            trace!(
                AREA,
                "first encoded frame, video format {}x{}", format.width, format.height
            );
            *shared.video_format.lock() = Some(format);
            published = true;
        }
        counters.publish(shared, true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spool_never_eats_the_reserve() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(spool_cap(5 * gib, Some(100 * gib)), 5 * gib);
        assert_eq!(spool_cap(500 * gib, Some(100 * gib)), 90 * gib);
        assert_eq!(spool_cap(5 * gib, Some(4 * gib)), 0);
        assert_eq!(spool_cap(5 * gib, None), 5 * gib);
        assert!(free_space(&std::env::temp_dir()).is_some_and(|free| free > 0));
    }

    #[test]
    fn a_disk_below_the_reserve_keeps_the_replay_in_memory() {
        let gib = 1024 * 1024 * 1024;
        let needed = replay_bytes(130_000_000, Duration::from_secs(300));
        let plan = ring_plan(needed, Some(8 * gib), Some(7 * gib));
        assert!(!plan.on_disk);
        assert_eq!(plan.bytes, 7 * gib / MEMORY_SHARE);
        let roomy = ring_plan(needed, Some(100 * gib), Some(7 * gib));
        assert_eq!(
            roomy,
            RingPlan {
                bytes: needed,
                on_disk: true
            }
        );
        let small = ring_plan(gib, Some(8 * gib), Some(32 * gib));
        assert_eq!(
            small,
            RingPlan {
                bytes: gib,
                on_disk: false
            }
        );
        assert_eq!(ring_plan(needed, None, None).bytes, needed);
        assert!(free_memory().is_some_and(|free| free > 0));
    }

    #[test]
    fn a_full_disk_still_buffers_the_whole_replay() {
        use crate::format::Track;
        let frame = HNS_PER_SECOND / 10;
        let bytes_per_frame = 1_000usize;
        let replay = Duration::from_secs(30);
        let bitrate = (bytes_per_frame * 10 * 8) as u32;
        let needed = replay_bytes(bitrate, replay);
        let disk_free = Some(DISK_RESERVE - 1);
        let plan = ring_plan(needed, disk_free, Some(needed * MEMORY_SHARE));
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::new(
            replay,
            plan.bytes as usize,
            1,
            plan.on_disk.then_some(directory.path()),
        );
        let fill = |ring: &mut Ring| {
            for index in 0..600i64 {
                ring.push(Packet {
                    track: Track::Video,
                    pts: index * frame,
                    duration: frame,
                    keyframe: index % 10 == 0,
                    data: Arc::from(vec![0u8; bytes_per_frame]),
                });
            }
        };
        fill(&mut ring);
        assert!(ring.buffered() >= Duration::from_secs(29));
        let clip = ring.snapshot(replay).unwrap();
        assert!(clip.video.len() >= 290);
        let mut starved = Ring::new(replay, spool_cap(needed, disk_free) as usize, 1, None);
        fill(&mut starved);
        assert!(starved.buffered() < Duration::from_secs(1));
    }

    #[test]
    fn a_desktop_taken_away_is_waited_out_quietly() {
        let windows = |code: windows::core::HRESULT| CaptureError::Windows(code.into());
        assert_eq!(loss(&windows(E_ACCESSDENIED)), Loss::Away);
        assert_eq!(loss(&windows(DXGI_ERROR_ACCESS_LOST)), Loss::Away);
        assert_eq!(loss(&windows(DXGI_ERROR_SESSION_DISCONNECTED)), Loss::Away);
        assert_eq!(loss(&windows(DXGI_ERROR_INVALID_CALL)), Loss::Brief);
        assert_eq!(
            loss(&windows(windows::Win32::Foundation::E_OUTOFMEMORY)),
            Loss::Real
        );
    }

    fn pulse(age: u64, active: bool, encoded_fps: u32) -> Option<Pulse> {
        Some(Pulse {
            age: Duration::from_secs(age),
            active,
            encoded_fps,
        })
    }

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn each_layout_has_its_track_count() {
        assert_eq!(AudioLayout::Single.tracks(), 1);
        assert_eq!(AudioLayout::Separate.tracks(), 3);
    }

    #[test]
    fn the_replay_estimate_covers_three_audio_tracks() {
        let ten = Duration::from_secs(10);
        let audio_only = replay_bytes(0, ten);
        assert!(audio_only as f64 >= 3.0 * 24_000.0 * 10.0);
    }

    #[test]
    fn replay_switched_off_is_off() {
        assert_eq!(
            classify(false, LONG, pulse(0, true, 30), None),
            ReplayHealth::Off
        );
    }

    #[test]
    fn fresh_encoding_pulse_is_running() {
        assert_eq!(
            classify(true, LONG, pulse(1, true, 30), None),
            ReplayHealth::Running
        );
    }

    #[test]
    fn nothing_to_capture_is_waiting_not_broken() {
        assert_eq!(
            classify(true, LONG, pulse(1, false, 0), None),
            ReplayHealth::Waiting
        );
    }

    #[test]
    fn a_new_recorder_gets_a_grace_period() {
        assert_eq!(
            classify(true, Duration::from_secs(1), None, None),
            ReplayHealth::Starting
        );
    }

    #[test]
    fn a_silent_capture_thread_is_stalled_with_its_reason() {
        let reason = Some("no hardware video encoder".to_owned());
        assert_eq!(
            classify(true, LONG, None, reason.clone()),
            ReplayHealth::Stalled(reason.clone())
        );
        assert_eq!(
            classify(true, LONG, pulse(30, true, 30), reason.clone()),
            ReplayHealth::Stalled(reason)
        );
    }

    #[test]
    fn an_encoder_that_stops_producing_is_stalled() {
        assert_eq!(
            classify(true, LONG, pulse(1, true, 0), None),
            ReplayHealth::Stalled(None)
        );
    }

    const STEP: i64 = HNS_PER_SECOND / 10;

    fn parameters(width: u32, height: u32) -> Vec<u8> {
        fn golomb(bits: &mut Vec<bool>, value: u32) {
            let value = value + 1;
            let length = 32 - value.leading_zeros();
            bits.extend(std::iter::repeat_n(false, length as usize - 1));
            bits.extend((0..length).rev().map(|bit| value >> bit & 1 == 1));
        }
        fn unit(header: &[u8], mut bits: Vec<bool>) -> Vec<u8> {
            bits.push(true);
            let mut bytes = vec![0, 0, 0, 1];
            bytes.extend_from_slice(header);
            bytes.extend(bits.chunks(8).map(|chunk| {
                chunk
                    .iter()
                    .enumerate()
                    .fold(0u8, |byte, (at, bit)| byte | u8::from(*bit) << (7 - at))
            }));
            bytes
        }
        let mut sps = Vec::new();
        for value in [0, 0, 2, 1] {
            golomb(&mut sps, value);
        }
        sps.push(false);
        golomb(&mut sps, width / 16 - 1);
        golomb(&mut sps, height / 16 - 1);
        sps.extend([true, true, false, false]);
        let mut pps = Vec::new();
        for value in [0, 0] {
            golomb(&mut pps, value);
        }
        pps.extend([false, false]);
        for value in [0, 0, 0] {
            golomb(&mut pps, value);
        }
        pps.extend([false, false, false]);
        for value in [0, 0, 0] {
            golomb(&mut pps, value);
        }
        pps.extend([false, false, false]);
        let mut header = unit(&[0x67, 66, 0xC0, 31], sps);
        header.extend(unit(&[0x68], pps));
        header
    }

    fn video_format(width: u32, height: u32) -> VideoFormat {
        VideoFormat {
            codec: VideoCodec::H264,
            width,
            height,
            fps: 10,
            bitrate: 1_000_000,
            sequence_header: parameters(width, height),
        }
    }

    fn picture(index: i64, keyframe: bool) -> Packet {
        Packet {
            track: crate::format::Track::Video,
            pts: index * STEP,
            duration: STEP,
            keyframe,
            data: Arc::from(vec![
                0,
                0,
                0,
                1,
                if keyframe { 0x65 } else { 0x41 },
                0x88,
                0x84,
            ]),
        }
    }

    fn pictures(range: std::ops::Range<i64>) -> Delivery {
        let start = range.start;
        Delivery::Packets(range.map(|index| picture(index, index == start)).collect())
    }

    fn bench(root: &Path, replay: bool) -> Arc<Shared> {
        let config = RecorderConfig {
            codec: VideoCodec::H264,
            fps: 10,
            bitrate: 1_000_000,
            height: None,
            replay: Duration::from_secs(60),
            audio: AudioLayout::Single,
            microphone: None,
            capture_desktop: true,
            window_only: false,
            screen: None,
            gallery: root.join("gallery"),
            thumbnails: root.join("thumbnails"),
            temp: root.join("temp"),
        };
        let controls = Arc::new(AudioControls::new(1.0, 1.0, || true));
        Arc::new(Shared::new(config, controls, replay, |_| {}))
    }

    fn recorded(
        shared: &Arc<Shared>,
        first: &Path,
        feed: impl FnOnce(&mpsc::Sender<Output>),
    ) -> (Vec<PathBuf>, Result<()>, PathBuf) {
        let (sender, receiver) = mpsc::channel();
        *shared.recording.lock() = Some(Recording {
            sender: sender.clone(),
            briefed: false,
            path: first.to_path_buf(),
            started: Instant::now(),
        });
        let worker = {
            let (shared, first) = (shared.clone(), first.to_path_buf());
            thread::spawn(move || {
                let mut saved = Vec::new();
                let outcome = record(&shared, &first, &receiver, &mut saved);
                (saved, outcome)
            })
        };
        feed(&sender);
        drop(sender);
        let active = loop {
            thread::sleep(Duration::from_millis(50));
            let mut recording = shared.recording.lock();
            let settled = worker.is_finished()
                || recording
                    .as_ref()
                    .is_some_and(|active| active.path != first);
            if settled || recording.as_ref().unwrap().started.elapsed() > LONG_ENOUGH {
                break recording.take().unwrap().path;
            }
        };
        let (saved, outcome) = worker.join().unwrap();
        (saved, outcome, active)
    }

    const LONG_ENOUGH: Duration = Duration::from_secs(2);

    fn look(path: &Path) -> (u32, u32, Duration) {
        let _runtime = rewind_media::Runtime::enter().unwrap();
        let info = rewind_media::probe(path).unwrap();
        (info.width, info.height, info.duration)
    }

    fn send(sender: &mpsc::Sender<Output>, delivery: Delivery) {
        match delivery {
            Delivery::Format(format) => sender.send(Output::Format(format)).unwrap(),
            Delivery::Packets(packets) => packets
                .into_iter()
                .for_each(|packet| sender.send(Output::Packet(packet)).unwrap()),
        }
    }

    #[test]
    fn a_new_frame_size_continues_the_recording_in_a_second_file() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), false);
        *shared.video_format.lock() = Some(video_format(1280, 720));
        let first = root.path().join("Peak").join("Peak 1.mp4");
        let (saved, outcome, active) = recorded(&shared, &first, |sender| {
            send(sender, Delivery::Format(video_format(1280, 720)));
            send(sender, pictures(0..20));
            send(sender, Delivery::Format(video_format(1280, 720)));
            send(sender, pictures(20..30));
            send(sender, Delivery::Format(video_format(640, 480)));
            send(sender, Delivery::Packets(vec![picture(35, false)]));
            send(sender, pictures(40..60));
        });
        outcome.unwrap();
        assert_eq!(saved.len(), 2, "{saved:?}");
        assert_eq!(saved[0], first);
        assert_eq!(saved[1].parent(), first.parent());
        assert_eq!(active, saved[1]);
        assert_eq!(look(&saved[0]), (1280, 720, Duration::from_secs(3)));
        assert_eq!(look(&saved[1]), (640, 480, Duration::from_secs(2)));
    }

    #[test]
    fn a_recording_that_ends_right_after_a_size_change_keeps_its_finished_file() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), false);
        *shared.video_format.lock() = Some(video_format(1280, 720));
        let first = root.path().join("Peak").join("Peak 1.mp4");
        let (saved, outcome, active) = recorded(&shared, &first, |sender| {
            send(sender, Delivery::Format(video_format(1280, 720)));
            send(sender, pictures(0..10));
            send(sender, Delivery::Format(video_format(640, 480)));
        });
        outcome.unwrap();
        assert_eq!(saved, std::slice::from_ref(&first));
        assert_eq!(active, first);
        assert_eq!(
            std::fs::read_dir(first.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn a_recording_without_a_size_change_is_the_file_a_plain_writer_makes() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), false);
        let format = video_format(1280, 720);
        *shared.video_format.lock() = Some(format.clone());
        let first = root.path().join("Peak").join("Peak 1.mp4");
        let (saved, outcome, _) = recorded(&shared, &first, |sender| {
            send(sender, Delivery::Format(format.clone()));
            send(sender, pictures(5..25));
        });
        outcome.unwrap();
        assert_eq!(saved, std::slice::from_ref(&first));
        let plain = root.path().join("plain.mp4");
        let _runtime = Runtime::enter().unwrap();
        let mut writer = Mp4Writer::create(&plain, &format, &[], 5 * STEP).unwrap();
        for index in 5..25 {
            writer.write(&picture(index, index == 5)).unwrap();
        }
        writer.finish().unwrap();
        let media = |path: &Path| {
            let bytes = std::fs::read(path).unwrap();
            let at = bytes.windows(4).position(|name| name == b"mdat").unwrap();
            let length = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap()) as usize;
            (
                bytes.len(),
                bytes[at - 4..(at - 4 + length).min(bytes.len())].to_vec(),
            )
        };
        assert_eq!(media(&first), media(&plain));
        assert_eq!(look(&first), look(&plain));
    }

    #[test]
    fn packets_queued_before_a_size_change_never_reach_the_new_buffer() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        shared.inbox.send(Delivery::Format(video_format(1280, 720)));
        shared.inbox.send(pictures(0..10));
        shared.inbox.send(pictures(10..20));
        shared.inbox.send(Delivery::Format(video_format(640, 480)));
        shared.inbox.send(pictures(30..35));
        shared.inbox.close();
        store_loop(&shared);
        let clip = shared.ring.lock().snapshot(LONG).unwrap();
        assert_eq!(clip.start, 30 * STEP);
        assert_eq!(clip.video.len(), 5);
        assert_eq!(clip.format, Some(video_format(640, 480)));
    }

    #[test]
    fn a_request_sees_packets_that_no_thread_has_stored_yet() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        shared.inbox.send(Delivery::Format(video_format(640, 480)));
        shared.inbox.send(pictures(0..10));
        let clip = shared.take(|ring| ring.snapshot(LONG), true).unwrap();
        assert_eq!(clip.video.len(), 10);
        assert!(shared.ring().span().is_none());
        shared.inbox.send(pictures(10..15));
        shared.inbox.close();
        store_loop(&shared);
        let clip = shared.ring().snapshot(LONG).unwrap();
        assert_eq!((clip.start, clip.video.len()), (10 * STEP, 5));
    }

    #[test]
    fn a_busy_store_thread_never_loses_or_reorders_a_packet() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        let store = {
            let shared = shared.clone();
            thread::spawn(move || store_loop(&shared))
        };
        shared.inbox.send(Delivery::Format(video_format(640, 480)));
        let body = |index: i64| vec![index as u8; 100 + index as usize * 7 % 900];
        let mut start = 0;
        for index in 0..3_000i64 {
            let packet = Packet {
                data: Arc::from(body(index)),
                ..picture(index, index % 10 == 0)
            };
            shared.inbox.send(Delivery::Packets(vec![packet]));
            if index % 97 == 0 {
                thread::sleep(Duration::from_millis(3));
            }
            if index % 61 == 60 {
                let over = index % 10 == 9;
                let clip = shared.take(|ring| ring.snapshot(LONG), over).unwrap();
                let newest = clip.video.back().unwrap().pts;
                assert_eq!(newest, index * STEP);
                assert!(clip.start >= start);
                for (frame, at) in clip.video.iter().zip(clip.start / STEP..) {
                    assert_eq!(frame.pts, at * STEP);
                    let mut data = vec![0; frame.size()];
                    clip.fill(&frame, &mut data).unwrap();
                    assert_eq!(data, body(at));
                }
                if over {
                    start = (index + 1) * STEP;
                }
            }
        }
        shared.inbox.close();
        store.join().unwrap();
        assert_eq!(shared.ring().newest(), Some(2_999 * STEP));
    }

    #[test]
    fn a_recording_gets_each_packet_at_once() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        let store = {
            let shared = shared.clone();
            thread::spawn(move || store_loop(&shared))
        };
        let (sender, receiver) = mpsc::channel();
        *shared.recording.lock() = Some(Recording {
            sender,
            briefed: true,
            path: PathBuf::new(),
            started: Instant::now(),
        });
        shared.inbox.set_prompt(true);
        let began = Instant::now();
        for index in 0..100 {
            shared.inbox.send(pictures(index..index + 1));
            receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert!(began.elapsed() < BATCH_DELAY * 50, "{:?}", began.elapsed());
        shared.inbox.close();
        store.join().unwrap();
    }

    #[test]
    fn a_recording_started_mid_stream_learns_the_format_before_its_first_packet() {
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), false);
        let (sender, receiver) = mpsc::channel();
        *shared.recording.lock() = Some(Recording {
            sender,
            briefed: false,
            path: PathBuf::new(),
            started: Instant::now(),
        });
        let format = video_format(640, 480);
        shared.ring.lock().adopt(format.clone());
        shared.inbox.send(pictures(0..2));
        drop(shared.ring());
        shared.recording.lock().take();
        let seen: Vec<_> = receiver
            .iter()
            .map(|output| matches!(output, Output::Format(known) if known == format))
            .collect();
        assert_eq!(seen, [true, false, false]);
    }

    #[test]
    #[ignore = "needs a gpu encoder"]
    fn reused_textures_keep_every_picture_apart() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        const FRAMES: i64 = 240;
        const RATE: i64 = 120;
        let shade = |index: i64| 30 + index * 67 % 190;
        let _runtime = Runtime::enter().unwrap();
        let gpu = Gpu::open(None).unwrap();
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        let store = {
            let shared = shared.clone();
            thread::spawn(move || store_loop(&shared))
        };
        let size = (2560, 1440);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut source = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut source)) }.unwrap();
        let source = source.unwrap();
        let mut view = None;
        unsafe {
            gpu.device
                .CreateRenderTargetView(&source, None, Some(&mut view))
        }
        .unwrap();
        let view = view.unwrap();
        let mut converter =
            Converter::new(&gpu.device, &gpu.context, size, size, RATE as u32).unwrap();
        {
            let mut encoder = Encoder::new(
                &gpu.device,
                gpu.luid,
                VideoCodec::H264,
                size,
                RATE as u32,
                60_000_000,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut sink = |output| shared.deliver(output);
            for index in 0..FRAMES {
                let level = shade(index) as f32 / 255.0;
                unsafe {
                    gpu.context
                        .ClearRenderTargetView(&view, &[level, level, level, 1.0])
                };
                let texture = converter.convert(&source).unwrap();
                let pts = index * HNS_PER_SECOND / RATE;
                while !encoder
                    .encode(&texture, pts, index == 0, &mut sink)
                    .unwrap()
                {
                    assert!(Instant::now() < deadline);
                    thread::yield_now();
                }
            }
            while !encoder.settled() {
                assert!(Instant::now() < deadline);
                encoder.poll(&mut sink).unwrap();
                thread::sleep(ENCODER_POLL);
            }
            *shared.video_format.lock() = encoder.format();
        }
        shared.inbox.close();
        store.join().unwrap();
        println!("textures in use {}", converter.pool_size());
        let clip = shared.ring.lock().snapshot(LONG).unwrap();
        assert_eq!(clip.video.len(), FRAMES as usize);
        let path = root.path().join("shades.mp4");
        write_snapshot(&shared, &path, Some(clip)).unwrap();
        let _media = rewind_media::Runtime::enter().unwrap();
        let picked = (0..FRAMES).step_by(11);
        for index in picked {
            let moment = Duration::from_nanos((index * 2 + 1) as u64 * 500_000_000 / RATE as u64);
            let frame = rewind_media::frame_at(&path, moment).unwrap();
            let middle = frame.pixels.len() / 8 * 4 + 1;
            let seen = i64::from(frame.pixels[middle]);
            assert!(
                (seen - shade(index)).abs() <= 6,
                "frame {index} shows {seen}, expected {}",
                shade(index)
            );
        }
    }

    #[test]
    #[ignore = "needs a gpu encoder"]
    fn both_parts_of_a_resized_recording_play() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        let _runtime = Runtime::enter().unwrap();
        let gpu = Gpu::open(None).unwrap();
        let root = tempfile::tempdir().unwrap();
        let shared = bench(root.path(), true);
        let store = {
            let shared = shared.clone();
            thread::spawn(move || store_loop(&shared))
        };
        let first = root.path().join("Peak").join("Peak 1.mp4");
        let (saved, outcome, _) = recorded(&shared, &first, |_| {
            let mut pts = 0;
            for size in [(1920, 1080), (1280, 720)] {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                let mut texture = None;
                unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.unwrap();
                let texture = texture.unwrap();
                let mut encoder =
                    Encoder::new(&gpu.device, gpu.luid, VideoCodec::H264, size, 30, 4_000_000)
                        .unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut encoded = 0;
                while encoded < 60 || !encoder.settled() {
                    assert!(Instant::now() < deadline);
                    encoder.poll(&mut |output| shared.deliver(output)).unwrap();
                    if encoded < 60
                        && encoder
                            .encode(&texture, pts, encoded == 0, &mut |output| {
                                shared.deliver(output);
                            })
                            .unwrap()
                    {
                        encoded += 1;
                        pts += HNS_PER_SECOND / 30;
                    }
                    *shared.video_format.lock() = encoder.format();
                    thread::sleep(ENCODER_POLL);
                }
            }
            shared.inbox.close();
        });
        store.join().unwrap();
        outcome.unwrap();
        assert_eq!(saved.len(), 2, "{saved:?}");
        let _media = rewind_media::Runtime::enter().unwrap();
        for (path, size) in saved.iter().zip([(1920, 1080), (1280, 720)]) {
            let info = rewind_media::probe(path).unwrap();
            assert_eq!((info.width, info.height), size);
            assert!(info.duration.abs_diff(Duration::from_secs(2)) < Duration::from_millis(200));
            let moments = [Duration::ZERO, Duration::from_millis(1800)];
            let frames = rewind_media::frames_at(path, &moments, None).unwrap();
            assert_eq!(frames.len(), 2);
        }
        let clip = shared.ring.lock().snapshot(LONG).unwrap();
        assert_eq!(clip.video.len(), 60);
        let replay = root.path().join("replay.mp4");
        write_snapshot(&shared, &replay, Some(clip)).unwrap();
        assert_eq!(rewind_media::probe(&replay).unwrap().width, 1280);
    }
}
