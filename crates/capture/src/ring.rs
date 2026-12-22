use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rewind_trace::{Traced, trace};

use crate::error::{CaptureError, Result};
use crate::format::{HNS_PER_SECOND, Packet, Track, VideoFormat};

const AUDIO_SLACK_HNS: i64 = HNS_PER_SECOND;
const SPOOL_RETRY_HNS: i64 = 5 * HNS_PER_SECOND;
const RUN_BYTES: u64 = 1024 * 1024;
const MEMORY_ONLY: u64 = u64::MAX;
const LONGEST_FRAME: i64 = (u32::MAX >> 1) as i64;
const SPOOL_PREFIX: &str = "Rewind.replay";
const AREA: &str = "ring";

#[cfg(windows)]
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
#[cfg(windows)]
const FILE_SHARE_ALL: u32 = 0x7;

trait Storage: Send + Sync {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, buffer: &[u8], offset: u64) -> io::Result<usize>;
    fn truncate(&self, len: u64) -> io::Result<()>;
}

impl Storage for File {
    #[cfg(windows)]
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buffer, offset)
    }

    #[cfg(windows)]
    fn write_at(&self, buffer: &[u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(self, buffer, offset)
    }

    #[cfg(unix)]
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buffer, offset)
    }

    #[cfg(unix)]
    fn write_at(&self, buffer: &[u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(self, buffer, offset)
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

fn read_exact_at(file: &dyn Storage, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        match file.read_at(buffer, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            read => {
                buffer = &mut buffer[read..];
                offset += read as u64;
            }
        }
    }
    Ok(())
}

fn write_all_at(
    file: &dyn Storage,
    buffer: &[u8],
    offset: u64,
    written: &mut usize,
) -> io::Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        match file.write_at(&buffer[done..], offset + done as u64)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            count => {
                done += count;
                *written += count;
            }
        }
    }
    Ok(())
}

static SPOOL_SERIAL: AtomicU64 = AtomicU64::new(0);

fn open_spool(directory: &Path) -> io::Result<File> {
    std::fs::create_dir_all(directory)?;
    let serial = SPOOL_SERIAL.fetch_add(1, Ordering::Relaxed);
    let path = directory.join(format!(
        "{SPOOL_PREFIX}.{}.{serial}.tmp",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .share_mode(FILE_SHARE_ALL);
    }
    let file = options.open(&path)?;
    #[cfg(unix)]
    std::fs::remove_file(&path).ok();
    Ok(file)
}

struct Spool {
    file: Arc<dyn Storage>,
    capacity: u64,
    head: Arc<AtomicU64>,
}

impl Spool {
    fn new(file: Arc<dyn Storage>, capacity: u64) -> Self {
        Self {
            file,
            capacity: capacity.max(1),
            head: Arc::new(AtomicU64::new(0)),
        }
    }

    fn reserve(&self, len: usize) -> u64 {
        self.head.fetch_add(len as u64, Ordering::AcqRel)
    }

    fn reader(&self) -> SpoolReader {
        SpoolReader {
            file: self.file.clone(),
            capacity: self.capacity,
            head: self.head.clone(),
        }
    }
}

pub struct Batch {
    file: Arc<dyn Storage>,
    capacity: u64,
    packets: Vec<(u64, Arc<Packet>)>,
}

pub struct Written {
    end: u64,
    failed: Option<(u64, Arc<Packet>)>,
}

pub struct Leftover {
    file: Arc<dyn Storage>,
    len: u64,
}

impl Leftover {
    pub fn cut(self) {
        self.file.truncate(self.len).ok();
    }
}

impl Batch {
    pub fn write(&self, run: &mut Vec<u8>) -> Written {
        let mut end = 0;
        let mut rest = self.packets.as_slice();
        while let Some((at, first)) = rest.first() {
            let mut count = 1;
            let mut length = first.data.len();
            while let Some((next, packet)) = rest.get(count)
                && *next == at + length as u64
                && (length + packet.data.len()) as u64 <= self.capacity.min(RUN_BYTES)
            {
                length += packet.data.len();
                count += 1;
            }
            let (together, later) = rest.split_at(count);
            let data = if count == 1 {
                &first.data[..]
            } else {
                run.clear();
                for (_, packet) in together {
                    run.extend_from_slice(&packet.data);
                }
                run.as_slice()
            };
            let mut written = 0;
            let outcome = self
                .write_run(*at, data, &mut written)
                .traced(AREA, "write a packet to the replay spool file");
            if outcome.is_err() {
                let reached = at + written as u64;
                let failed = together
                    .iter()
                    .find(|(at, packet)| at + packet.data.len() as u64 > reached)
                    .cloned();
                return Written {
                    end: failed.as_ref().map_or(reached, |(at, _)| *at),
                    failed,
                };
            }
            end = at + length as u64;
            rest = later;
        }
        Written { end, failed: None }
    }

    fn write_run(&self, at: u64, data: &[u8], written: &mut usize) -> io::Result<()> {
        let offset = at % self.capacity;
        let first = ((self.capacity - offset) as usize).min(data.len());
        write_all_at(&*self.file, &data[..first], offset, written)?;
        write_all_at(&*self.file, &data[first..], 0, written)
    }
}

#[derive(Clone)]
pub struct SpoolReader {
    file: Arc<dyn Storage>,
    capacity: u64,
    head: Arc<AtomicU64>,
}

impl SpoolReader {
    fn read(&self, at: u64, data: &mut [u8]) -> Result<()> {
        let offset = at % self.capacity;
        let first = ((self.capacity - offset) as usize).min(data.len());
        read_exact_at(&*self.file, &mut data[..first], offset)?;
        if first < data.len() {
            read_exact_at(&*self.file, &mut data[first..], 0)?;
        }
        let head = self.head.load(Ordering::Acquire);
        if head.saturating_sub(self.capacity) > at {
            return Err(CaptureError::Empty);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Frame {
    pub pts: i64,
    at: u64,
    held: Option<Arc<Packet>>,
    len: u32,
    timing: u32,
}

pub struct Clip {
    pub start: i64,
    pub video: Vec<Frame>,
    pub audio: Vec<Vec<Frame>>,
    pub end: i64,
    pub format: Option<VideoFormat>,
    reader: Option<SpoolReader>,
}

impl Frame {
    fn new(packet: Arc<Packet>, at: Option<u64>) -> Self {
        let duration = packet.duration.clamp(0, LONGEST_FRAME) as u32;
        Self {
            pts: packet.pts,
            at: at.unwrap_or(MEMORY_ONLY),
            len: u32::try_from(packet.data.len()).unwrap_or(u32::MAX),
            timing: duration << 1 | u32::from(packet.keyframe),
            held: Some(packet),
        }
    }

    pub fn size(&self) -> usize {
        self.len as usize
    }

    pub fn duration(&self) -> i64 {
        i64::from(self.timing >> 1)
    }

    pub fn keyframe(&self) -> bool {
        self.timing & 1 == 1
    }

    fn end(&self) -> i64 {
        self.pts + self.duration()
    }

    fn resident(&self) -> usize {
        if self.at == MEMORY_ONLY {
            self.size()
        } else {
            0
        }
    }
}

impl Clip {
    pub fn fill(&self, frame: &Frame, into: &mut [u8]) -> Result<()> {
        if into.len() != frame.size() {
            return Err(CaptureError::Empty);
        }
        match (&frame.held, &self.reader) {
            (Some(packet), _) => {
                into.copy_from_slice(&packet.data);
                Ok(())
            }
            (None, Some(reader)) => reader.read(frame.at, into),
            (None, None) => Err(CaptureError::Empty),
        }
    }
}

fn oldest_on_disk(frames: &VecDeque<Frame>) -> Option<u64> {
    frames
        .iter()
        .map(|frame| frame.at)
        .find(|at| *at != MEMORY_ONLY)
}

type MemoryBudget = Box<dyn Fn() -> u64 + Send>;

pub struct Ring {
    window: i64,
    cap_bytes: usize,
    bytes: usize,
    resident: usize,
    resident_cap: usize,
    directory: Option<PathBuf>,
    spool: Option<Spool>,
    retry_at: Option<i64>,
    budget: MemoryBudget,
    unwritten: Vec<(u64, Arc<Packet>)>,
    format: Option<VideoFormat>,
    video: VecDeque<Frame>,
    audio: Vec<VecDeque<Frame>>,
}

fn hns(duration: Duration) -> i64 {
    (duration.as_nanos() / 100).min(i64::MAX as u128) as i64
}

impl Ring {
    pub fn new(
        window: Duration,
        cap_bytes: usize,
        audio_tracks: usize,
        spool: Option<&Path>,
    ) -> Self {
        let directory = spool.map(Path::to_path_buf);
        trace!(
            AREA,
            "replay buffer of {cap_bytes} bytes for {window:?}, {audio_tracks} audio tracks, spool {spool:?}"
        );
        let spool = spool
            .and_then(|directory| {
                open_spool(directory)
                    .traced(AREA, "create the replay spool file")
                    .ok()
            })
            .map(|file| Spool::new(Arc::new(file), cap_bytes as u64));
        Self {
            window: hns(window),
            cap_bytes,
            bytes: 0,
            resident: 0,
            resident_cap: usize::MAX,
            directory,
            spool,
            retry_at: None,
            budget: Box::new(|| u64::MAX),
            unwritten: Vec::new(),
            format: None,
            video: VecDeque::with_capacity(4096),
            audio: (0..audio_tracks)
                .map(|_| VecDeque::with_capacity(4096))
                .collect(),
        }
    }

    pub fn with_memory_budget(mut self, budget: impl Fn() -> u64 + Send + 'static) -> Self {
        self.budget = Box::new(budget);
        self
    }

    pub fn adopt(&mut self, format: VideoFormat) {
        if self
            .format
            .as_ref()
            .is_some_and(|known| (known.width, known.height) != (format.width, format.height))
        {
            self.clear();
        }
        self.format = Some(format);
    }

    pub fn format(&self) -> Option<&VideoFormat> {
        self.format.as_ref()
    }

    pub fn admit(&mut self, packet: Packet, may_open: bool) {
        if let Track::Audio(index) = packet.track
            && index >= self.audio.len()
        {
            return;
        }
        if packet.track == Track::Video && self.video.is_empty() && !packet.keyframe {
            return;
        }
        let packet = Arc::new(packet);
        let at = self.reserve(&packet, may_open);
        if let Some(at) = at {
            self.unwritten.push((at, packet.clone()));
        }
        let track = packet.track;
        let frame = Frame::new(packet, at);
        self.bytes += frame.size();
        self.resident += frame.resident();
        match track {
            Track::Video => self.video.push_back(frame),
            Track::Audio(index) => self.audio[index].push_back(frame),
        }
        self.evict();
    }

    pub fn batch(&mut self) -> Option<Batch> {
        if self.unwritten.is_empty() {
            return None;
        }
        let spool = self.spool.as_ref()?;
        Some(Batch {
            file: spool.file.clone(),
            capacity: spool.capacity,
            packets: std::mem::take(&mut self.unwritten),
        })
    }

    pub fn settle(&mut self, written: Written) -> Option<Leftover> {
        let failed = written.failed.is_some();
        let mut kept = 0;
        for frames in std::iter::once(&mut self.video).chain(&mut self.audio) {
            for frame in frames.iter_mut().rev() {
                if frame.at == MEMORY_ONLY {
                    continue;
                }
                if frame.held.is_none() {
                    break;
                }
                if frame.at < written.end {
                    frame.held = None;
                } else if failed {
                    frame.at = MEMORY_ONLY;
                    kept += frame.size();
                }
            }
        }
        let Some((at, packet)) = written.failed else {
            self.retry_at = None;
            return None;
        };
        self.unwritten.clear();
        self.resident += kept;
        self.degrade(packet.pts);
        self.evict();
        let spool = self.spool.as_ref()?;
        if at + packet.data.len() as u64 > spool.capacity {
            return None;
        }
        spool.head.store(at, Ordering::Release);
        Some(Leftover {
            file: spool.file.clone(),
            len: at,
        })
    }

    fn reserve(&mut self, packet: &Packet, may_open: bool) -> Option<u64> {
        if let Some(retry_at) = self.retry_at
            && packet.pts < retry_at
            && packet.pts >= retry_at.saturating_sub(SPOOL_RETRY_HNS)
        {
            return None;
        }
        if self.spool.is_none() {
            if !may_open {
                return None;
            }
            let directory = self.directory.as_deref()?;
            match open_spool(directory).traced(AREA, "reopen the replay spool file") {
                Ok(file) => {
                    trace!(AREA, "the replay spool file is back");
                    self.spool = Some(Spool::new(Arc::new(file), self.cap_bytes as u64));
                }
                Err(_) => {
                    self.degrade(packet.pts);
                    return None;
                }
            }
        }
        let len = packet.data.len();
        let floor = self
            .spool
            .as_ref()
            .filter(|spool| (len as u64) < spool.capacity)
            .map(|spool| {
                (spool.head.load(Ordering::Acquire) + len as u64).saturating_sub(spool.capacity)
            })?;
        self.make_room(floor);
        self.spool.as_ref().map(|spool| spool.reserve(len))
    }

    fn degrade(&mut self, pts: i64) {
        self.retry_at = Some(pts.saturating_add(SPOOL_RETRY_HNS));
        self.resident_cap = usize::try_from((self.budget)()).unwrap_or(usize::MAX);
        trace!(
            AREA,
            "the spool is unusable, keeping the replay in memory within {} bytes and retrying the disk later",
            self.resident_cap
        );
    }

    fn make_room(&mut self, floor: u64) {
        while oldest_on_disk(&self.video).is_some_and(|at| at < floor) {
            let next_key = self
                .video
                .iter()
                .skip(1)
                .position(|frame| frame.keyframe())
                .map_or(self.video.len(), |offset| offset + 1);
            self.drop_front(next_key);
        }
        for index in 0..self.audio.len() {
            while oldest_on_disk(&self.audio[index]).is_some_and(|at| at < floor) {
                if let Some(frame) = self.audio[index].pop_front() {
                    self.release(&frame);
                }
            }
        }
    }

    fn release(&mut self, frame: &Frame) {
        self.bytes -= frame.size();
        self.resident -= frame.resident();
    }

    fn drop_front(&mut self, count: usize) {
        let (bytes, resident) = self
            .video
            .drain(..count)
            .fold((0, 0), |(bytes, resident), frame| {
                (bytes + frame.size(), resident + frame.resident())
            });
        self.bytes -= bytes;
        self.resident -= resident;
    }

    pub fn clear(&mut self) {
        self.unwritten.clear();
        if self.resident > 0 {
            let video = std::mem::take(&mut self.video);
            let audio: Vec<_> = self.audio.iter_mut().map(std::mem::take).collect();
            thread::Builder::new()
                .name("rewind-release".to_owned())
                .spawn(move || drop((video, audio)))
                .ok();
        }
        self.video.clear();
        self.audio.iter_mut().for_each(VecDeque::clear);
        self.bytes = 0;
        self.resident = 0;
    }

    pub fn buffered(&self) -> Duration {
        let (Some(first), Some(last)) = (self.video.front(), self.video.back()) else {
            return Duration::ZERO;
        };
        Duration::from_nanos(((last.pts - first.pts).max(0) as u64) * 100)
    }

    pub fn newest(&self) -> Option<i64> {
        self.video.back().map(|frame| frame.pts)
    }

    pub fn span(&self) -> Option<(i64, i64)> {
        Some((self.video.front()?.pts, self.video.back()?.pts))
    }

    pub fn snapshot(&self, length: Duration) -> Option<Clip> {
        let newest = self.newest()?;
        self.snapshot_range(newest - hns(length), i64::MAX)
    }

    pub fn keyframe_at(&self, time: i64) -> Option<Clip> {
        let index = self
            .video
            .iter()
            .rposition(|frame| frame.keyframe() && frame.pts <= time)
            .or_else(|| self.video.iter().position(|frame| frame.keyframe()))?;
        let frame = self.video[index].clone();
        Some(Clip {
            start: frame.pts,
            end: frame.end(),
            video: vec![frame],
            audio: Vec::new(),
            format: self.format.clone(),
            reader: self.spool.as_ref().map(Spool::reader),
        })
    }

    pub fn snapshot_range(&self, from: i64, to: i64) -> Option<Clip> {
        let start_index = self
            .video
            .iter()
            .rposition(|frame| frame.keyframe() && frame.pts <= from)
            .or_else(|| self.video.iter().position(|frame| frame.keyframe()))?;
        let end_index = self.video.iter().rposition(|frame| frame.pts <= to)?;
        if end_index < start_index {
            return None;
        }
        let start = self.video[start_index].pts;
        let last = &self.video[end_index];
        let live = end_index + 1 == self.video.len();
        let heard = self
            .audio
            .iter()
            .filter_map(|track| track.back().map(|frame| frame.end()))
            .max()
            .unwrap_or(i64::MIN);
        let end = if live {
            last.end().max(heard.min(to))
        } else {
            last.end()
        };
        Some(Clip {
            start,
            end,
            video: self.video.range(start_index..=end_index).cloned().collect(),
            audio: self
                .audio
                .iter()
                .map(|track| {
                    let first = track.partition_point(|frame| frame.pts < start);
                    let last = track.partition_point(|frame| frame.pts < end);
                    track.range(first..last.max(first)).cloned().collect()
                })
                .collect(),
            format: self.format.clone(),
            reader: self.spool.as_ref().map(Spool::reader),
        })
    }

    fn evict(&mut self) {
        if let Some(newest) = self.video.back().map(|frame| frame.pts) {
            while let Some(next_key) = self
                .video
                .iter()
                .skip(1)
                .position(|frame| frame.keyframe())
                .map(|offset| offset + 1)
            {
                let covered = newest - self.video[next_key].pts >= self.window;
                if !covered && self.bytes <= self.cap_bytes && self.resident <= self.resident_cap {
                    break;
                }
                self.drop_front(next_key);
            }
        }
        let floor = match self.video.front() {
            Some(first) => first.pts,
            None => {
                let newest_audio = self
                    .audio
                    .iter()
                    .filter_map(|track| track.back().map(|frame| frame.pts))
                    .max()
                    .unwrap_or(0);
                newest_audio - self.window
            }
        } - AUDIO_SLACK_HNS;
        for index in 0..self.audio.len() {
            while self.audio[index]
                .front()
                .is_some_and(|frame| frame.end() < floor)
            {
                if let Some(frame) = self.audio[index].pop_front() {
                    self.release(&frame);
                }
            }
        }
    }
}

#[cfg(test)]
impl Ring {
    pub fn push(&mut self, packet: Packet) {
        self.admit(packet, true);
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(batch) = self.batch() {
            let written = batch.write(&mut Vec::new());
            if let Some(leftover) = self.settle(written) {
                leftover.cut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::VideoCodec;

    const FRAME: i64 = HNS_PER_SECOND / 10;

    fn video(pts: i64, keyframe: bool) -> Packet {
        Packet {
            track: Track::Video,
            pts,
            duration: FRAME,
            keyframe,
            data: Arc::from(vec![(pts / FRAME) as u8; 100]),
        }
    }

    fn audio(pts: i64) -> Packet {
        Packet {
            track: Track::Audio(0),
            pts,
            duration: FRAME,
            keyframe: true,
            data: Arc::from(vec![0u8; 10]),
        }
    }

    fn read(clip: &Clip, frame: &Frame) -> Result<Vec<u8>> {
        let mut data = vec![0u8; frame.size()];
        clip.fill(frame, &mut data)?;
        Ok(data)
    }

    fn fill(ring: &mut Ring, seconds: i64) {
        for frame in 0..seconds * 10 {
            let pts = frame * FRAME;
            ring.push(video(pts, frame % 10 == 0));
            ring.push(audio(pts));
        }
    }

    #[test]
    fn keeps_at_least_the_window() {
        let mut ring = Ring::new(Duration::from_secs(3), usize::MAX, 1, None);
        fill(&mut ring, 10);
        assert!(ring.buffered() >= Duration::from_millis(2900));
        assert!(ring.buffered() < Duration::from_secs(5));
    }

    #[test]
    fn snapshot_starts_on_keyframe_and_covers_request() {
        let mut ring = Ring::new(Duration::from_secs(5), usize::MAX, 1, None);
        fill(&mut ring, 10);
        let clip = ring.snapshot(Duration::from_secs(2)).unwrap();
        assert!(clip.video[0].keyframe());
        let newest = clip.video.last().unwrap().pts;
        assert!(newest - clip.start >= 2 * HNS_PER_SECOND);
        assert!(clip.audio[0].iter().all(|frame| frame.pts >= clip.start));
    }

    #[test]
    fn byte_cap_drops_whole_gops() {
        let mut ring = Ring::new(Duration::from_secs(60), 2_500, 1, None);
        fill(&mut ring, 10);
        assert!(ring.video.front().unwrap().keyframe());
        assert!(ring.bytes <= 2_500 + 10 * 110);
    }

    #[test]
    fn clear_resets_everything() {
        let mut ring = Ring::new(Duration::from_secs(5), usize::MAX, 1, None);
        fill(&mut ring, 2);
        ring.clear();
        assert!(ring.snapshot(Duration::from_secs(1)).is_none());
        assert_eq!(ring.bytes, 0);
    }

    #[test]
    fn cleared_frames_are_released_and_the_buffer_fills_again() {
        let mut ring = Ring::new(Duration::from_secs(5), usize::MAX, 1, None);
        let first = video(0, true);
        ring.push(first.clone());
        ring.push(audio(0));
        assert_eq!(Arc::strong_count(&first.data), 2);
        ring.clear();
        assert_eq!((ring.bytes, ring.resident), (0, 0));
        assert!(ring.span().is_none());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&first.data) > 1 {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        fill(&mut ring, 2);
        let clip = ring.snapshot(Duration::from_secs(5)).unwrap();
        assert_eq!(clip.video.len(), 20);
        assert_eq!(clip.audio[0].len(), 20);
        assert_eq!(ring.resident, resident(&ring));
    }

    fn format(width: u32, height: u32) -> VideoFormat {
        VideoFormat {
            codec: VideoCodec::H264,
            width,
            height,
            fps: 10,
            bitrate: 8_000,
            sequence_header: vec![1],
        }
    }

    #[test]
    fn a_new_frame_size_starts_the_buffer_over_and_the_same_size_keeps_it() {
        let mut ring = Ring::new(Duration::from_secs(60), usize::MAX, 1, None);
        ring.adopt(format(1920, 1080));
        fill(&mut ring, 2);
        let before = ring.snapshot(Duration::from_secs(60)).unwrap();
        ring.adopt(format(1920, 1080));
        assert_eq!(ring.video.len(), 20);
        ring.adopt(format(1280, 720));
        assert!(ring.span().is_none());
        ring.push(video(30 * FRAME, false));
        assert!(ring.span().is_none());
        ring.push(video(31 * FRAME, true));
        let after = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(before.format, Some(format(1920, 1080)));
        assert_eq!(after.format, Some(format(1280, 720)));
        assert_eq!(after.video.len(), 1);
    }

    #[test]
    fn a_frame_stays_small() {
        assert!(size_of::<Frame>() <= 32);
    }

    #[test]
    fn a_clip_taken_during_a_write_has_every_packet_and_stays_whole() {
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::new(Duration::from_secs(60), 1_000, 1, Some(directory.path()));
        for frame in 0..10 {
            ring.push(video(frame * FRAME, true));
        }
        let old = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(old.video.len(), 10);
        for frame in 10..13 {
            ring.admit(video(frame * FRAME, true), true);
        }
        let batch = ring.batch().unwrap();
        ring.admit(video(13 * FRAME, true), false);
        let during = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(during.video.len(), 10);
        assert_eq!(during.video[9].pts, 13 * FRAME);
        assert!(read(&old, &old.video[3]).is_err());
        assert!(read(&old, &old.video[4]).is_ok());
        assert!(intact(&during));
        let written = batch.write(&mut Vec::new());
        assert!(intact(&during));
        assert!(ring.settle(written).is_none());
        assert!(ring.video.range(..9).all(on_disk));
        assert!(!on_disk(&ring.video[9]));
        assert!(intact(&ring.snapshot(Duration::from_secs(60)).unwrap()));
        ring.flush();
        assert!(ring.video.iter().all(on_disk));
        assert!(intact(&ring.snapshot(Duration::from_secs(60)).unwrap()));
        assert_eq!(ring.resident, 0);
    }

    #[test]
    fn packets_cleared_before_or_during_their_write_do_not_come_back() {
        let directory = tempfile::tempdir().unwrap();
        for in_flight in [false, true] {
            let mut ring = Ring::new(Duration::from_secs(60), 100_000, 1, Some(directory.path()));
            fill(&mut ring, 1);
            ring.admit(video(10 * FRAME, true), true);
            let batch = if in_flight { ring.batch() } else { None };
            ring.clear();
            assert!(ring.batch().is_none());
            ring.admit(video(11 * FRAME, true), true);
            if let Some(batch) = batch {
                assert!(ring.settle(batch.write(&mut Vec::new())).is_none());
                assert!(!on_disk(&ring.video[0]));
            }
            ring.flush();
            let clip = ring.snapshot(Duration::from_secs(60)).unwrap();
            assert_eq!(clip.video.len(), 1);
            assert_eq!(clip.start, 11 * FRAME);
            assert!(on_disk(&ring.video[0]));
            assert!(intact(&clip));
            assert_eq!((ring.bytes, ring.resident), (100, 0));
        }
    }

    #[test]
    fn a_write_failing_inside_a_batch_keeps_the_rest_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let (mut ring, faulty) = faulty_ring(directory.path(), 1_000_000, 555, u64::MAX);
        for frame in 0..10 {
            ring.admit(video(frame * FRAME, frame == 0), true);
        }
        let batch = ring.batch().unwrap();
        ring.admit(video(10 * FRAME, false), true);
        let during = ring.snapshot(Duration::from_secs(60)).unwrap();
        let leftover = ring.settle(batch.write(&mut Vec::new())).unwrap();
        leftover.cut();
        assert_eq!(faulty.attempts.load(Ordering::Relaxed), 2);
        assert_eq!(faulty.len(), 500);
        assert_eq!(
            ring.spool.as_ref().unwrap().head.load(Ordering::Acquire),
            500
        );
        assert_eq!(ring.retry_at, Some(5 * FRAME + SPOOL_RETRY_HNS));
        assert!(ring.video.range(..5).all(on_disk));
        assert!(!ring.video.range(5..).any(on_disk));
        assert_eq!(ring.resident, 600);
        assert_eq!(ring.resident, resident(&ring));
        assert!(ring.batch().is_none());
        assert!(intact(&during));
        assert!(intact(&ring.snapshot(Duration::from_secs(60)).unwrap()));
        faulty.quota.store(u64::MAX, Ordering::Relaxed);
        feed(&mut ring, 11..100);
        assert!(ring.retry_at.is_none());
        assert!(ring.video.back().is_some_and(on_disk));
        let clip = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(clip.video.len(), 100);
        assert!(intact(&clip));
    }

    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % sides
        }
    }

    type Shape = (i64, i64, Vec<(i64, i64, bool, Vec<u8>)>);

    fn contents(clip: &Clip) -> Shape {
        let frames = clip
            .video
            .iter()
            .chain(clip.audio.iter().flatten())
            .map(|frame| {
                let data = read(clip, frame).unwrap();
                (frame.pts, frame.duration(), frame.keyframe(), data)
            })
            .collect();
        (clip.start, clip.end, frames)
    }

    #[test]
    fn batches_of_any_size_give_the_same_clips_as_single_writes() {
        let directory = tempfile::tempdir().unwrap();
        for seed in 1..=60u64 {
            let mut dice = Dice(seed * 0x9E37_79B9_7F4A_7C15);
            let capacity = [3_000, 20_000, 3_000_000][seed as usize % 3];
            let largest = [300, 5_000, 1_400_000][seed as usize % 3];
            let spool = (seed % 5 != 0).then_some(directory.path());
            let window = Duration::from_secs(1 + dice.roll(8));
            let mut single = Ring::new(window, capacity, 2, spool);
            let mut batched = Ring::new(window, capacity, 2, spool);
            let (mut run, mut in_flight, mut clips) = (Vec::new(), None::<Batch>, 0);
            for step in 0..400i64 {
                let sound = dice.roll(3) == 0;
                let length = if sound { 40 } else { largest };
                let packet = Packet {
                    track: if sound {
                        Track::Audio(dice.roll(3) as usize)
                    } else {
                        Track::Video
                    },
                    pts: step * FRAME / 4,
                    duration: FRAME / 4,
                    keyframe: sound || dice.roll(12) == 0,
                    data: Arc::from(vec![step as u8; dice.roll(length) as usize]),
                };
                single.push(packet.clone());
                batched.admit(packet, true);
                match dice.roll(40) {
                    0 => {
                        single.clear();
                        batched.clear();
                    }
                    1 => {
                        let format = format(640 + 2 * dice.roll(2) as u32, 480);
                        single.adopt(format.clone());
                        batched.adopt(format);
                    }
                    2..=7 => {
                        let written = in_flight.take().map(|batch| batch.write(&mut run));
                        if let Some(written) = written {
                            assert!(batched.settle(written).is_none());
                        }
                        in_flight = batched.batch();
                    }
                    8..=11 => {
                        let now = step * FRAME / 4;
                        let from = now - dice.roll(6) as i64 * HNS_PER_SECOND;
                        let to = from + dice.roll(6) as i64 * HNS_PER_SECOND;
                        let ours = batched.snapshot_range(from, to);
                        let theirs = single.snapshot_range(from, to);
                        assert_eq!(ours.as_ref().map(contents), theirs.as_ref().map(contents));
                        clips += usize::from(ours.is_some());
                    }
                    _ => {}
                }
                assert_eq!(batched.span(), single.span(), "seed {seed}, step {step}");
                assert_eq!(batched.bytes, single.bytes);
                assert_eq!(batched.resident, single.resident);
            }
            if let Some(batch) = in_flight {
                assert!(batched.settle(batch.write(&mut run)).is_none());
            }
            batched.flush();
            let whole = Duration::from_secs(1_000);
            let ours = batched.snapshot(whole).as_ref().map(contents);
            assert_eq!(ours, single.snapshot(whole).as_ref().map(contents));
            assert!(clips > 0, "seed {seed}");
        }
    }

    #[test]
    fn spooled_frames_round_trip_across_wraps() {
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::new(Duration::from_secs(3), 4_000, 1, Some(directory.path()));
        assert!(ring.spool.is_some());
        fill(&mut ring, 10);
        let clip = ring.snapshot(Duration::from_secs(2)).unwrap();
        assert!(clip.video[0].keyframe());
        for frame in &clip.video {
            let data = read(&clip, frame).unwrap();
            assert_eq!(data.len(), 100);
            assert!(data.iter().all(|byte| *byte == (frame.pts / FRAME) as u8));
        }
    }

    #[test]
    fn a_range_starts_on_a_keyframe_and_stops_at_its_end() {
        let mut ring = Ring::new(Duration::from_secs(60), usize::MAX, 1, None);
        fill(&mut ring, 300);
        let (first, last) = ring.span().unwrap();
        assert!(first < last);
        let from = first + 3 * HNS_PER_SECOND;
        let to = first + 5 * HNS_PER_SECOND;
        let clip = ring.snapshot_range(from, to).unwrap();
        assert!(clip.video[0].keyframe());
        assert!(clip.start <= from);
        assert!(clip.video.iter().all(|frame| frame.pts <= to));
        let end = clip.end;
        assert!(
            clip.audio[0]
                .iter()
                .all(|frame| frame.pts >= clip.start && frame.pts < end)
        );
        assert!(ring.snapshot_range(last + 1, last + 2).is_some());
        assert!(ring.snapshot_range(first, first - 1).is_none());
    }

    #[test]
    fn a_live_clip_keeps_the_sound_after_the_last_frame() {
        let mut ring = Ring::new(Duration::from_secs(60), usize::MAX, 1, None);
        ring.push(video(0, true));
        for step in 0..20 {
            ring.push(audio(step * FRAME));
        }
        let clip = ring.snapshot(Duration::from_secs(10)).unwrap();
        let end = clip.end;
        assert_eq!(end, 20 * FRAME);
        assert_eq!(clip.audio[0].len(), 20);
        let early = ring.snapshot_range(0, 5 * FRAME).unwrap();
        assert_eq!(early.end - early.video[0].pts, 5 * FRAME);
    }

    #[test]
    fn a_keyframe_preview_holds_one_frame_and_no_audio() {
        let mut ring = Ring::new(Duration::from_secs(60), usize::MAX, 1, None);
        fill(&mut ring, 10);
        let clip = ring.keyframe_at(5 * HNS_PER_SECOND + FRAME * 3).unwrap();
        assert_eq!(clip.video.len(), 1);
        assert!(clip.video[0].keyframe());
        assert_eq!(clip.video[0].pts, 5 * HNS_PER_SECOND);
        assert!(clip.audio.is_empty());
    }

    #[test]
    fn spooled_audio_round_trips_and_leaves_memory_empty() {
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::new(Duration::from_secs(3), 4_000, 1, Some(directory.path()));
        fill(&mut ring, 10);
        assert!(
            ring.audio[0]
                .iter()
                .all(|frame| frame.at != MEMORY_ONLY && frame.held.is_none())
        );
        let clip = ring.snapshot(Duration::from_secs(2)).unwrap();
        assert!(!clip.audio[0].is_empty());
        for frame in &clip.audio[0] {
            assert_eq!(read(&clip, frame).unwrap().len(), 10);
        }
    }

    #[test]
    fn spool_never_overwrites_live_frames() {
        let directory = tempfile::tempdir().unwrap();
        let mut ring = Ring::new(Duration::from_secs(60), 1_150, 1, Some(directory.path()));
        fill(&mut ring, 5);
        let clip = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert!(clip.video[0].keyframe());
        assert!(clip.video.iter().all(|frame| read(&clip, frame).is_ok()));
    }

    #[test]
    fn filling_needs_a_buffer_of_the_frame_size() {
        let mut ring = Ring::new(Duration::from_secs(60), usize::MAX, 1, None);
        fill(&mut ring, 2);
        let clip = ring.snapshot(Duration::from_secs(1)).unwrap();
        let frame = &clip.video[0];
        let mut short = vec![0u8; frame.size() - 1];
        assert!(clip.fill(frame, &mut short).is_err());
        let data = read(&clip, frame).unwrap();
        assert!(data.iter().all(|byte| *byte == (frame.pts / FRAME) as u8));
    }

    struct Faulty {
        file: File,
        quota: AtomicU64,
        attempts: AtomicU64,
    }

    impl Faulty {
        fn new(directory: &Path, quota: u64) -> Arc<Self> {
            Arc::new(Self {
                file: tempfile::tempfile_in(directory).unwrap(),
                quota: AtomicU64::new(quota),
                attempts: AtomicU64::new(0),
            })
        }

        fn len(&self) -> u64 {
            self.file.metadata().unwrap().len()
        }
    }

    impl Storage for Faulty {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            Storage::read_at(&self.file, buffer, offset)
        }

        fn write_at(&self, buffer: &[u8], offset: u64) -> io::Result<usize> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            let allowed = self.quota.load(Ordering::Relaxed).min(buffer.len() as u64);
            if allowed == 0 {
                return Err(io::Error::other("disk full"));
            }
            self.quota.fetch_sub(allowed, Ordering::Relaxed);
            Storage::write_at(&self.file, &buffer[..allowed as usize], offset)
        }

        fn truncate(&self, len: u64) -> io::Result<()> {
            self.file.set_len(len)
        }
    }

    fn faulty_ring(directory: &Path, cap: usize, quota: u64, budget: u64) -> (Ring, Arc<Faulty>) {
        let faulty = Faulty::new(directory, quota);
        let mut ring =
            Ring::new(Duration::from_secs(60), cap, 1, None).with_memory_budget(move || budget);
        ring.spool = Some(Spool::new(faulty.clone(), cap as u64));
        (ring, faulty)
    }

    fn feed(ring: &mut Ring, frames: std::ops::Range<i64>) {
        for frame in frames {
            let pts = frame * FRAME;
            ring.push(video(pts, frame % 10 == 0));
            ring.push(audio(pts));
        }
    }

    fn resident(ring: &Ring) -> usize {
        ring.video
            .iter()
            .chain(ring.audio.iter().flatten())
            .map(|frame| frame.resident())
            .sum()
    }

    fn on_disk(frame: &Frame) -> bool {
        frame.at != MEMORY_ONLY && frame.held.is_none()
    }

    fn intact(clip: &Clip) -> bool {
        clip.video
            .iter()
            .all(|frame| read(clip, frame).unwrap() == vec![(frame.pts / FRAME) as u8; 100])
            && clip.audio[0]
                .iter()
                .all(|frame| read(clip, frame).unwrap() == vec![0u8; 10])
    }

    #[test]
    fn a_failing_spool_keeps_memory_within_the_budget() {
        let directory = tempfile::tempdir().unwrap();
        let (mut ring, faulty) = faulty_ring(directory.path(), 1_000_000, 5_500, 5_000);
        feed(&mut ring, 0..50);
        assert!(ring.retry_at.is_none());
        let written = faulty.attempts.load(Ordering::Relaxed);
        feed(&mut ring, 50..300);
        assert!(ring.retry_at.is_some());
        assert_eq!(ring.resident, resident(&ring));
        assert!(ring.resident <= 5_000 + 2 * 1_100);
        assert!(ring.buffered() >= Duration::from_secs(3));
        assert!(faulty.attempts.load(Ordering::Relaxed) - written <= 6);
        let clip = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert!(intact(&clip));
    }

    #[test]
    fn memory_eviction_drops_whole_keyframe_groups() {
        let directory = tempfile::tempdir().unwrap();
        let (mut ring, _faulty) = faulty_ring(directory.path(), 1_000_000, 5_500, 2_000);
        feed(&mut ring, 0..300);
        assert!(ring.video.front().unwrap().keyframe());
        assert!(
            ring.video
                .iter()
                .zip(ring.video.iter().skip(1))
                .all(|(earlier, later)| later.pts - earlier.pts == FRAME)
        );
        assert!(
            ring.audio[0]
                .iter()
                .all(|frame| frame.end() >= ring.video.front().unwrap().pts - AUDIO_SLACK_HNS)
        );
    }

    #[test]
    fn a_clip_spans_spooled_and_resident_frames_and_the_spool_comes_back() {
        let directory = tempfile::tempdir().unwrap();
        let (mut ring, faulty) = faulty_ring(directory.path(), 1_000_000, 5_550, u64::MAX);
        feed(&mut ring, 0..100);
        let head = ring.spool.as_ref().unwrap().head.load(Ordering::Acquire);
        assert_eq!(head, 5_500);
        assert_eq!(faulty.len(), head);
        assert!(ring.video.range(..50).all(on_disk));
        assert!(!ring.video.range(50..).any(on_disk));
        let degraded = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(degraded.video.len(), 100);
        assert!(intact(&degraded));
        faulty.quota.store(u64::MAX, Ordering::Relaxed);
        feed(&mut ring, 100..200);
        assert!(ring.retry_at.is_none());
        assert!(ring.video.range(100..).all(on_disk));
        let recovered = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(recovered.video.len(), 200);
        assert!(intact(&recovered));
        assert!(intact(&degraded));
    }

    #[test]
    fn a_torn_write_never_feeds_stale_bytes_to_a_clip() {
        let directory = tempfile::tempdir().unwrap();
        let (mut ring, faulty) = faulty_ring(directory.path(), 4_000, u64::MAX, u64::MAX);
        for frame in 0..100 {
            ring.push(video(frame * FRAME, true));
        }
        let before = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert_eq!(before.video.len(), 40);
        assert!(intact(&before));
        faulty.quota.store(30, Ordering::Relaxed);
        ring.push(video(100 * FRAME, true));
        assert!(ring.retry_at.is_some());
        assert_eq!(faulty.len(), 4_000);
        let mut torn = 0;
        for frame in &before.video {
            match read(&before, frame) {
                Ok(data) => assert_eq!(data, vec![(frame.pts / FRAME) as u8; 100]),
                Err(_) => torn += 1,
            }
        }
        assert_eq!(torn, 1);
        let after = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert!(!on_disk(after.video.last().unwrap()));
        assert!(intact(&after));
    }

    #[test]
    fn an_unopenable_spool_stays_bounded_and_opens_later() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("spool");
        std::fs::write(&blocked, b"").unwrap();
        let mut ring = Ring::new(Duration::from_secs(60), 1_000_000, 1, Some(&blocked))
            .with_memory_budget(|| 2_000);
        assert!(ring.spool.is_none());
        feed(&mut ring, 0..100);
        assert!(ring.resident <= 2_000 + 2 * 1_100);
        std::fs::remove_file(&blocked).unwrap();
        feed(&mut ring, 100..200);
        assert!(ring.spool.is_some());
        assert!(ring.video.back().is_some_and(on_disk));
        let clip = ring.snapshot(Duration::from_secs(60)).unwrap();
        assert!(clip.video.iter().any(on_disk));
        assert!(intact(&clip));
    }
}
