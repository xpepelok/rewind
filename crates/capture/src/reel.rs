use std::collections::VecDeque;
use std::sync::Arc;

use crate::format::Packet;

const BLOCK: usize = 1024;
const MEMORY_ONLY: u64 = u64::MAX;
const LONGEST_FRAME: i64 = (u32::MAX >> 1) as i64;

#[derive(Clone)]
pub struct Frame {
    pub pts: i64,
    at: u64,
    held: Option<Arc<Packet>>,
    len: u32,
    timing: u32,
}

impl Frame {
    pub fn new(packet: Arc<Packet>, at: Option<u64>) -> Self {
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

    pub fn end(&self) -> i64 {
        self.pts + self.duration()
    }

    pub fn resident(&self) -> usize {
        if self.at == MEMORY_ONLY {
            self.size()
        } else {
            0
        }
    }

    pub fn spooled_at(&self) -> Option<u64> {
        (self.at != MEMORY_ONLY).then_some(self.at)
    }

    pub fn held(&self) -> Option<&Packet> {
        self.held.as_deref()
    }

    pub fn settled(&self) -> bool {
        self.at != MEMORY_ONLY && self.held.is_none()
    }
}

struct Entry {
    pts: u32,
    at: u32,
    len: u32,
    timing: u32,
}

struct Block {
    pts: i64,
    at: u64,
    entries: Box<[Entry]>,
}

impl Block {
    fn entry(&self, frame: &Frame) -> Option<Entry> {
        if !frame.settled() {
            return None;
        }
        Some(Entry {
            pts: u32::try_from(frame.pts.checked_sub(self.pts)?).ok()?,
            at: u32::try_from(frame.at.checked_sub(self.at)?).ok()?,
            len: frame.len,
            timing: frame.timing,
        })
    }

    fn frame(&self, index: usize) -> Frame {
        let entry = &self.entries[index];
        Frame {
            pts: self.pts + i64::from(entry.pts),
            at: self.at + u64::from(entry.at),
            held: None,
            len: entry.len,
            timing: entry.timing,
        }
    }

    fn upto(&self, count: usize) -> Self {
        Self {
            pts: self.pts,
            at: self.at,
            entries: self.entries[..count]
                .iter()
                .map(|entry| Entry { ..*entry })
                .collect(),
        }
    }
}

#[derive(Default)]
pub struct Reel {
    blocks: VecDeque<Arc<Block>>,
    skipped: usize,
    sealed: usize,
    recent: VecDeque<Frame>,
}

impl Reel {
    pub fn len(&self) -> usize {
        self.sealed + self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn spans(&self) -> impl DoubleEndedIterator<Item = (&Arc<Block>, usize)> {
        self.blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block, if index == 0 { self.skipped } else { 0 }))
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Frame> {
        self.spans()
            .flat_map(|(block, from)| (from..block.entries.len()).map(|index| block.frame(index)))
            .chain(self.recent.iter().cloned())
    }

    pub fn front(&self) -> Option<Frame> {
        self.iter().next()
    }

    pub fn back(&self) -> Option<Frame> {
        self.iter().next_back()
    }

    pub fn get(&self, index: usize) -> Option<Frame> {
        if index >= self.sealed {
            return self.recent.get(index - self.sealed).cloned();
        }
        let mut left = index;
        for (block, from) in self.spans() {
            let count = block.entries.len() - from;
            if left < count {
                return Some(block.frame(from + left));
            }
            left -= count;
        }
        None
    }

    pub fn last_index(&self, until: i64, wanted: impl Fn(&Frame) -> bool) -> Option<usize> {
        let fits = |frame: &Frame| frame.pts <= until && wanted(frame);
        if let Some(index) = self.recent.iter().rposition(fits) {
            return Some(self.sealed + index);
        }
        let mut end = self.sealed;
        for (block, from) in self.spans().rev() {
            end -= block.entries.len() - from;
            if block.pts > until {
                continue;
            }
            if let Some(index) = (from..block.entries.len())
                .rev()
                .find(|index| fits(&block.frame(*index)))
            {
                return Some(end + index - from);
            }
        }
        None
    }

    pub fn first_from(&self, time: i64) -> usize {
        let mut passed = 0;
        for (block, from) in self.spans() {
            let count = block.entries.len();
            if block.frame(count - 1).pts < time {
                passed += count - from;
                continue;
            }
            return passed
                + (from..count)
                    .take_while(|index| block.frame(*index).pts < time)
                    .count();
        }
        passed + self.recent.partition_point(|frame| frame.pts < time)
    }

    pub fn slice(&self, start: usize, end: usize) -> Self {
        let mut part = Self::default();
        let mut passed = 0;
        for (block, from) in self.spans() {
            let count = block.entries.len() - from;
            let low = start.max(passed);
            let high = end.min(passed + count);
            if low < high {
                if part.blocks.is_empty() {
                    part.skipped = from + low - passed;
                }
                let until = from + high - passed;
                part.blocks.push_back(if until == block.entries.len() {
                    block.clone()
                } else {
                    Arc::new(block.upto(until))
                });
                part.sealed += high - low;
            }
            passed += count;
        }
        let high = end.saturating_sub(self.sealed).min(self.recent.len());
        let low = start.saturating_sub(self.sealed).min(high);
        part.recent = self.recent.range(low..high).cloned().collect();
        part
    }

    pub fn push(&mut self, frame: Frame) {
        self.recent.push_back(frame);
    }

    pub fn pop_front(&mut self) -> Option<Frame> {
        let Some(block) = self.blocks.front() else {
            return self.recent.pop_front();
        };
        let frame = block.frame(self.skipped);
        self.skipped += 1;
        self.sealed -= 1;
        if self.skipped == block.entries.len() {
            self.blocks.pop_front();
            self.skipped = 0;
        }
        Some(frame)
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.recent.clear();
        self.skipped = 0;
        self.sealed = 0;
    }

    pub fn settle(&mut self, written: u64, failed: bool) -> usize {
        let mut kept = 0;
        for frame in self.recent.iter_mut().rev() {
            if frame.at == MEMORY_ONLY {
                continue;
            }
            if frame.held.is_none() {
                break;
            }
            if frame.at < written {
                frame.held = None;
            } else if failed {
                frame.at = MEMORY_ONLY;
                kept += frame.size();
            }
        }
        self.seal();
        kept
    }

    fn seal(&mut self) {
        while self.recent.len() >= BLOCK {
            let Some(first) = self.recent.front().filter(|frame| frame.settled()) else {
                return;
            };
            let mut block = Block {
                pts: first.pts,
                at: first.at,
                entries: Box::default(),
            };
            let entries: Vec<Entry> = self
                .recent
                .range(..BLOCK)
                .map_while(|frame| block.entry(frame))
                .collect();
            if self
                .recent
                .get(entries.len())
                .is_some_and(|next| entries.len() < BLOCK && next.held.is_some())
                && self.recent[entries.len()].at != MEMORY_ONLY
            {
                return;
            }
            self.recent.drain(..entries.len());
            self.sealed += entries.len();
            block.entries = entries.into_boxed_slice();
            self.blocks.push_back(Arc::new(block));
            if self.recent.capacity() > 8 * BLOCK && self.recent.len() < BLOCK {
                self.recent.shrink_to(2 * BLOCK);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Track;

    fn frame(index: u64, pts: i64, settled: bool) -> Frame {
        let packet = Packet {
            track: Track::Video,
            pts,
            duration: 7,
            keyframe: index.is_multiple_of(10),
            data: Arc::from(vec![0u8; 1 + (index % 5) as usize]),
        };
        let mut frame = Frame::new(Arc::new(packet), Some(index * 10));
        if settled {
            frame.held = None;
        }
        frame
    }

    fn key(frame: &Frame) -> (i64, u64, u32, u32, bool) {
        (
            frame.pts,
            frame.at,
            frame.len,
            frame.timing,
            frame.held.is_some(),
        )
    }

    fn keys(reel: &Reel) -> Vec<(i64, u64, u32, u32, bool)> {
        reel.iter().map(|frame| key(&frame)).collect()
    }

    fn check(reel: &Reel, model: &VecDeque<Frame>, probe: usize) {
        assert_eq!(reel.len(), model.len());
        assert_eq!(reel.is_empty(), model.is_empty());
        assert_eq!(keys(reel), model.iter().map(key).collect::<Vec<_>>());
        assert_eq!(
            reel.front().as_ref().map(key),
            model.front().map(key),
            "front"
        );
        assert_eq!(reel.back().as_ref().map(key), model.back().map(key), "back");
        let last = model.len().max(1);
        let (low, high) = (
            (probe * 7919 % last).min(model.len()),
            (probe * 104_729 % (last + 1)).min(model.len()),
        );
        assert_eq!(reel.get(low).as_ref().map(key), model.get(low).map(key));
        let time = model.get(low).map_or(0, |frame| frame.pts);
        for time in [time, time + 1, time - 1, i64::MIN, i64::MAX] {
            assert_eq!(
                reel.first_from(time),
                model.partition_point(|frame| frame.pts < time)
            );
            assert_eq!(
                reel.last_index(time, |frame| frame.keyframe()),
                model
                    .iter()
                    .rposition(|frame| frame.pts <= time && frame.keyframe())
            );
        }
        let expected: Vec<_> = if low < high {
            model.range(low..high).map(key).collect()
        } else {
            Vec::new()
        };
        let part = reel.slice(low, high);
        assert_eq!(part.len(), expected.len());
        assert_eq!(keys(&part), expected);
        assert_eq!(part.first_from(time), {
            expected.iter().filter(|frame| frame.0 < time).count()
        });
    }

    #[test]
    fn sealed_and_recent_frames_behave_like_one_queue() {
        let mut reel = Reel::default();
        let mut model = VecDeque::new();
        for index in 0..9_000u64 {
            let gap = if index == 2_500 {
                i64::from(u32::MAX) + 5
            } else {
                0
            };
            let pts = model.back().map_or(-50, |last: &Frame| last.pts) + 83_333 + gap;
            let next = frame(index, pts, false);
            reel.push(next.clone());
            model.push_back(next);
            if index % 6 == 5 {
                let written = (index - index % 4) * 10;
                assert_eq!(reel.settle(written, false), 0);
                for frame in model.iter_mut().filter(|frame| frame.at < written) {
                    frame.held = None;
                }
            }
            if index > 4_000 && index % 3 != 0 {
                assert_eq!(
                    reel.pop_front().as_ref().map(key),
                    model.pop_front().as_ref().map(key)
                );
            }
            if index % 97 == 0 {
                check(&reel, &model, index as usize);
            }
        }
        assert!(reel.blocks.len() > 2);
        assert!(reel.recent.len() < BLOCK + 16);
        while let Some(expected) = model.pop_front() {
            assert_eq!(reel.pop_front().as_ref().map(key), Some(key(&expected)));
        }
        assert!(reel.is_empty() && reel.pop_front().is_none() && reel.blocks.is_empty());
    }

    #[test]
    fn frames_kept_in_memory_are_never_sealed() {
        let mut reel = Reel::default();
        for index in 0..3_000u64 {
            reel.push(frame(index, index as i64, false));
        }
        assert!(reel.settle(15_000, true) > 0);
        assert_eq!(reel.sealed, 1_500);
        assert!(reel.recent.iter().all(|frame| frame.held().is_some()));
        assert!(reel.iter().take(1_500).all(|frame| frame.settled()));
        assert!(
            reel.iter()
                .skip(1_500)
                .all(|frame| frame.spooled_at().is_none())
        );
        assert_eq!(reel.len(), 3_000);
    }

    #[test]
    fn a_part_shares_its_blocks_with_the_whole() {
        let mut reel = Reel::default();
        for index in 0..5_000u64 {
            reel.push(frame(index, index as i64, false));
        }
        reel.settle(u64::MAX, false);
        let part = reel.slice(100, 5_000);
        assert!(Arc::ptr_eq(&part.blocks[0], &reel.blocks[0]));
        reel.clear();
        assert_eq!(part.len(), 4_900);
        assert_eq!(part.front().map(|frame| frame.pts), Some(100));
        assert_eq!(size_of::<Entry>(), 16);
    }
}
