use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

const SETTLED: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Save {
    Replay,
    Copy,
    Moment(String),
}

struct Expected {
    save: Save,
    files: usize,
    arrived: Option<Instant>,
}

#[derive(Default)]
pub struct Saves {
    waiting: HashMap<u64, VecDeque<Expected>>,
}

pub fn files_from(ranges: &[(i64, i64)], start: i64) -> usize {
    ranges
        .iter()
        .filter(|(from, to)| *to >= start && to >= from)
        .count()
}

impl Saves {
    pub fn expect(&mut self, recorder: u64, save: Save, files: usize, now: Instant) {
        let queue = self.waiting.entry(recorder).or_default();
        queue.retain(|expected| {
            expected
                .arrived
                .is_none_or(|at| now.saturating_duration_since(at) < SETTLED)
        });
        queue.push_back(Expected {
            save,
            files: files.max(1),
            arrived: None,
        });
    }

    pub fn saved(&mut self, recorder: u64, now: Instant) -> Save {
        let Some(queue) = self.waiting.get_mut(&recorder) else {
            return Save::Replay;
        };
        let Some(front) = queue.front_mut() else {
            return Save::Replay;
        };
        front.files -= 1;
        front.arrived = Some(now);
        let save = front.save.clone();
        if front.files == 0 {
            queue.pop_front();
        }
        save
    }

    pub fn failed(&mut self, recorder: u64) -> Save {
        self.waiting
            .get_mut(&recorder)
            .and_then(VecDeque::pop_front)
            .map_or(Save::Replay, |expected| expected.save)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: u64 = 1;
    const SIDE: u64 = 2;

    fn moment(name: &str) -> Save {
        Save::Moment(name.to_owned())
    }

    #[test]
    fn saves_on_two_recorders_are_not_swapped() {
        let now = Instant::now();
        let mut saves = Saves::default();
        saves.expect(MAIN, moment("kill"), 1, now);
        saves.expect(SIDE, Save::Copy, 1, now);
        assert_eq!(saves.saved(SIDE, now), Save::Copy);
        assert_eq!(saves.saved(MAIN, now), moment("kill"));
        assert_eq!(saves.saved(MAIN, now), Save::Replay);
    }

    #[test]
    fn a_failure_forgets_only_its_own_save() {
        let now = Instant::now();
        let mut saves = Saves::default();
        saves.expect(MAIN, Save::Replay, 3, now);
        saves.expect(MAIN, moment("ace"), 1, now);
        saves.expect(SIDE, Save::Copy, 1, now);
        assert_eq!(saves.failed(MAIN), Save::Replay);
        assert_eq!(saves.saved(MAIN, now), moment("ace"));
        assert_eq!(saves.saved(SIDE, now), Save::Copy);
        assert_eq!(saves.failed(SIDE), Save::Replay);
    }

    #[test]
    fn a_save_of_several_files_covers_each_of_them() {
        let now = Instant::now();
        let mut saves = Saves::default();
        saves.expect(MAIN, Save::Replay, 2, now);
        saves.expect(MAIN, moment("ace"), 1, now);
        assert_eq!(saves.saved(MAIN, now), Save::Replay);
        assert_eq!(saves.saved(MAIN, now), Save::Replay);
        assert_eq!(saves.saved(MAIN, now), moment("ace"));
    }

    #[test]
    fn a_file_that_never_came_does_not_shift_the_next_save() {
        let now = Instant::now();
        let mut saves = Saves::default();
        saves.expect(MAIN, Save::Replay, 2, now);
        assert_eq!(saves.saved(MAIN, now), Save::Replay);
        let later = now + SETTLED;
        saves.expect(MAIN, moment("ace"), 1, later);
        assert_eq!(saves.saved(MAIN, later), moment("ace"));
    }

    #[test]
    fn ranges_that_left_the_buffer_give_no_file() {
        assert_eq!(files_from(&[(0, 5), (5, 10), (20, 30)], 10), 2);
        assert_eq!(files_from(&[(30, 20)], 10), 0);
    }
}
