use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::Error;
use crate::install::{self, BROADCASTER, SETTINGS};

const PIPES: &str = r"\\.\pipe\";
const BUS_PIPE: &str = "NvMessageBusBroadcast";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const START_TIMEOUT: Duration = Duration::from_secs(10);
const START_POLL: Duration = Duration::from_millis(100);

static RUNNING: Mutex<Weak<Broadcaster>> = Mutex::new(Weak::new());

struct Broadcaster(Mutex<Child>);

impl Broadcaster {
    fn alive(&self) -> bool {
        let mut child = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(child.try_wait(), Ok(None))
    }
}

impl Drop for Broadcaster {
    fn drop(&mut self) {
        let child = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct Host {
    shared: Option<Arc<Broadcaster>>,
    running: &'static Mutex<Weak<Broadcaster>>,
}

pub fn bus_is_up() -> bool {
    fs::read_dir(PIPES).is_ok_and(|pipes| {
        pipes
            .flatten()
            .any(|pipe| pipe.file_name().to_str() == Some(BUS_PIPE))
    })
}

fn stale(source: &Path, copy: &Path) -> bool {
    let (Ok(source), Ok(copy)) = (fs::metadata(source), fs::metadata(copy)) else {
        return true;
    };
    source.len() != copy.len() || source.modified().ok() != copy.modified().ok()
}

fn refresh(source: &Path, copy: &Path) -> Result<(), Error> {
    if stale(source, copy) {
        fs::copy(source, copy)?;
        let modified = fs::metadata(source)?.modified()?;
        fs::File::options()
            .write(true)
            .open(copy)?
            .set_modified(modified)?;
    }
    Ok(())
}

pub fn prepare(source: &Path, plugins: &Path) -> Result<(), Error> {
    fs::create_dir_all(plugins)?;
    for name in [BROADCASTER, SETTINGS] {
        refresh(&source.join(name), &plugins.join(name))?;
    }
    for entry in fs::read_dir(plugins)?.flatten() {
        let name = entry.file_name();
        if name.to_str() != Some(BROADCASTER) && name.to_str() != Some(SETTINGS) {
            return Err(Error::Foreign);
        }
    }
    Ok(())
}

fn launch(plugins: &Path) -> Result<Child, Error> {
    let source = install::bus_directory()?;
    let container = install::container()?;
    prepare(&source, plugins)?;
    Ok(Command::new(container)
        .arg("-d")
        .arg(plugins)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?)
}

fn wait_for<'a, T>(slot: &'a Mutex<T>, stop: &AtomicBool) -> Result<MutexGuard<'a, T>, Error> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }
        match slot.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => thread::sleep(START_POLL),
        }
    }
}

fn share(
    running: &'static Mutex<Weak<Broadcaster>>,
    stop: &AtomicBool,
    up: impl Fn() -> bool,
    launch: impl FnOnce() -> Result<Child, Error>,
) -> Result<Host, Error> {
    let mut slot = wait_for(running, stop)?;
    if let Some(shared) = slot.upgrade()
        && shared.alive()
    {
        return Ok(Host {
            shared: Some(shared),
            running,
        });
    }
    if up() {
        return Ok(Host {
            shared: None,
            running,
        });
    }
    let shared = Arc::new(Broadcaster(Mutex::new(launch()?)));
    let started = Instant::now();
    while !up() {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }
        if !shared.alive() || started.elapsed() > START_TIMEOUT {
            return Err(Error::Missing("канал сообщений не запустился"));
        }
        thread::sleep(START_POLL);
    }
    *slot = Arc::downgrade(&shared);
    Ok(Host {
        shared: Some(shared),
        running,
    })
}

impl Host {
    pub fn start(plugins: PathBuf) -> Result<Self, Error> {
        Self::start_unless(&plugins, &AtomicBool::new(false))
    }

    pub(crate) fn start_unless(plugins: &Path, stop: &AtomicBool) -> Result<Self, Error> {
        share(&RUNNING, stop, bus_is_up, || launch(plugins))
    }

    pub fn owned(&self) -> bool {
        self.shared.is_some()
    }

    pub fn alive(&mut self) -> bool {
        match &self.shared {
            Some(shared) => shared.alive(),
            None => bus_is_up(),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        let _running = shared
            .alive()
            .then(|| self.running.lock().unwrap_or_else(PoisonError::into_inner));
        drop(shared);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot() -> &'static Mutex<Weak<Broadcaster>> {
        Box::leak(Box::new(Mutex::new(Weak::new())))
    }

    fn sleeper() -> Result<Child, Error> {
        Ok(Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?)
    }

    #[test]
    fn workers_starting_at_once_share_one_broadcaster_until_the_last_leaves() {
        let running = slot();
        let up: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let launches: &'static std::sync::atomic::AtomicU32 =
            Box::leak(Box::new(std::sync::atomic::AtomicU32::new(0)));
        let start = move || {
            share(
                running,
                &AtomicBool::new(false),
                || up.load(Ordering::Acquire),
                || {
                    launches.fetch_add(1, Ordering::AcqRel);
                    let child = sleeper();
                    thread::spawn(|| {
                        thread::sleep(START_POLL * 2);
                        up.store(true, Ordering::Release);
                    });
                    child
                },
            )
            .unwrap()
        };
        let workers = [thread::spawn(start), thread::spawn(start)];
        let [first, mut second] = workers.map(|worker| worker.join().unwrap());
        assert_eq!(launches.load(Ordering::Acquire), 1);
        assert!(first.owned() && second.owned());
        drop(first);
        assert!(second.alive());
        drop(second);
        assert!(running.lock().unwrap().upgrade().is_none());
        up.store(false, Ordering::Release);
        assert!(start().alive());
        assert_eq!(launches.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_bus_someone_else_runs_is_used_but_not_owned() {
        let host = share(
            slot(),
            &AtomicBool::new(false),
            || true,
            || panic!("nothing should be launched"),
        )
        .unwrap();
        assert!(!host.owned());
    }

    #[test]
    fn a_stop_interrupts_both_the_start_and_the_wait_for_another_start() {
        let running = slot();
        let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
        let began = Instant::now();
        let workers = [(); 2].map(|()| {
            thread::spawn(move || share(running, stop, || false, sleeper).map(|host| host.owned()))
        });
        thread::sleep(START_POLL * 3);
        stop.store(true, Ordering::Release);
        for worker in workers {
            assert!(matches!(worker.join().unwrap(), Err(Error::Stopped)));
        }
        assert!(began.elapsed() < START_TIMEOUT / 2);
    }

    fn source() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join(BROADCASTER), b"broadcaster").unwrap();
        fs::write(directory.path().join(SETTINGS), b"{}").unwrap();
        fs::write(directory.path().join("_nvspcaps64.dll"), b"capture").unwrap();
        directory
    }

    #[test]
    fn only_the_broadcaster_and_its_settings_reach_the_plugin_folder() {
        let source = source();
        let plugins = tempfile::tempdir().unwrap();
        prepare(source.path(), plugins.path()).unwrap();
        let mut names: Vec<_> = fs::read_dir(plugins.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [BROADCASTER, SETTINGS]);
    }

    #[test]
    fn a_foreign_plugin_in_the_folder_stops_the_start() {
        let source = source();
        let plugins = tempfile::tempdir().unwrap();
        fs::write(plugins.path().join("_nvspcaps64.dll"), b"capture").unwrap();
        assert!(prepare(source.path(), plugins.path()).is_err());
    }

    #[test]
    fn an_updated_broadcaster_replaces_the_old_copy() {
        let source = source();
        let plugins = tempfile::tempdir().unwrap();
        prepare(source.path(), plugins.path()).unwrap();
        fs::write(source.path().join(BROADCASTER), b"newer broadcaster").unwrap();
        prepare(source.path(), plugins.path()).unwrap();
        assert_eq!(
            fs::read(plugins.path().join(BROADCASTER)).unwrap(),
            b"newer broadcaster"
        );
    }
}
