use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};

struct Slot<T> {
    pending: Option<T>,
    writing: bool,
    closed: bool,
}

struct Shared<T> {
    slot: Mutex<Slot<T>>,
    changed: Condvar,
    settled: Condvar,
    write: Box<dyn Fn(T) + Send + Sync>,
}

pub struct Writer<T> {
    shared: Arc<Shared<T>>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Writer<T> {
    pub fn start(name: &str, write: impl Fn(T) + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot {
                pending: None,
                writing: false,
                closed: false,
            }),
            changed: Condvar::new(),
            settled: Condvar::new(),
            write: Box::new(write),
        });
        let served = shared.clone();
        let worker = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || serve(&served))
            .ok();
        Self { shared, worker }
    }

    pub fn save(&self, value: T) {
        if self.worker.is_none() {
            (self.shared.write)(value);
            return;
        }
        self.shared.slot.lock().pending = Some(value);
        self.shared.changed.notify_one();
    }

    pub fn drain(&self) {
        let mut slot = self.shared.slot.lock();
        while slot.pending.is_some() || slot.writing {
            self.shared.settled.wait(&mut slot);
        }
    }
}

impl<T> Drop for Writer<T> {
    fn drop(&mut self) {
        self.shared.slot.lock().closed = true;
        self.shared.changed.notify_one();
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
    }
}

fn serve<T>(shared: &Shared<T>) {
    let mut slot = shared.slot.lock();
    loop {
        if let Some(value) = slot.pending.take() {
            slot.writing = true;
            drop(slot);
            (shared.write)(value);
            slot = shared.slot.lock();
            slot.writing = false;
            shared.settled.notify_all();
        } else if slot.closed {
            return;
        } else {
            shared.changed.wait(&mut slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rewind_config::{Settings, Store};

    use super::*;

    #[test]
    fn many_quick_saves_end_with_the_newest_settings_on_disk() {
        let folder = tempfile::tempdir().expect("folder");
        let store = Store::new(folder.path().join("settings.json"));
        let writes = Arc::new(AtomicUsize::new(0));
        let (target, counted) = (store.clone(), writes.clone());
        let writer = Writer::start("test-writer", move |settings: Settings| {
            target.save(&settings).expect("save");
            counted.fetch_add(1, Ordering::SeqCst);
        });
        let mut settings = Settings::default();
        for round in 1..=5 {
            for step in 0..200 {
                settings.video.replay_seconds = round * 1000 + step;
                writer.save(settings.clone());
            }
            writer.drain();
            assert_eq!(store.load().expect("load"), settings);
        }
        assert!(writes.load(Ordering::SeqCst) < 1000);
    }

    #[test]
    fn a_drain_returns_only_after_the_last_write() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let log = written.clone();
        let writer = Writer::start("test-writer", move |value: u32| {
            std::thread::sleep(Duration::from_millis(30));
            log.lock().push(value);
        });
        writer.drain();
        writer.save(1);
        std::thread::sleep(Duration::from_millis(10));
        writer.save(2);
        writer.save(3);
        writer.drain();
        assert_eq!(written.lock().last(), Some(&3));
        assert!(written.lock().is_sorted());
    }

    #[test]
    fn a_dropped_writer_still_writes_what_was_pending() {
        let written = Arc::new(Mutex::new(0));
        let last = written.clone();
        let writer = Writer::start("test-writer", move |value: u32| {
            std::thread::sleep(Duration::from_millis(20));
            *last.lock() = value;
        });
        writer.save(1);
        writer.save(2);
        drop(writer);
        assert_eq!(*written.lock(), 2);
    }
}
