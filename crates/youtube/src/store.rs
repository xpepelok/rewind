use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{Error, ErrorKind, Result, Write};
use std::path::Path;
use std::time::Duration;

const TEMP_SUFFIX: &str = "tmp";
const CORRUPT_SUFFIX: &str = "corrupt";
const ATTEMPTS: u32 = 3;
const PAUSE: Duration = Duration::from_millis(20);

pub(crate) fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(raw) = patiently(|| match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }) else {
        return T::default();
    };
    let Some(raw) = raw else {
        return T::default();
    };
    serde_json::from_slice(&raw).unwrap_or_else(|_| {
        let aside = path.with_extension(CORRUPT_SUFFIX);
        if std::fs::rename(path, &aside).is_err() {
            let _ = std::fs::copy(path, &aside);
        }
        T::default()
    })
}

pub(crate) fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_vec_pretty(value)
        .map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
    if std::fs::read(path).is_ok_and(|stored| stored == text) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(TEMP_SUFFIX);
    let written =
        write_through(&temp, &text).and_then(|()| patiently(|| std::fs::rename(&temp, path)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

fn write_through(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn patiently<T>(act: impl Fn() -> Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match act() {
            Err(_) if attempt < ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(PAUSE);
            }
            outcome => return outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "rewind-yt-store-{}-{name}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        directory
    }

    #[test]
    fn a_saved_value_round_trips_and_leaves_no_temporary_file() {
        let directory = temp_dir("roundtrip");
        let path = directory.join("nested").join("list.json");
        assert_eq!(load::<Vec<u32>>(&path), Vec::<u32>::new());

        save(&path, &vec![1, 2]).expect("first");
        save(&path, &vec![3, 4, 5]).expect("over the first");
        save(&path, &vec![3, 4, 5]).expect("the same again");
        assert_eq!(load::<Vec<u32>>(&path), [3, 4, 5]);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            serde_json::to_string_pretty(&vec![3, 4, 5]).expect("json"),
            "the format on disk is the one older builds read"
        );
        assert!(!path.with_extension(TEMP_SUFFIX).exists());

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_truncated_file_is_kept_aside_and_the_next_save_does_not_touch_it() {
        let directory = temp_dir("truncated");
        let path = directory.join("list.json");
        save(&path, &vec![10, 20, 30]).expect("save");
        let whole = std::fs::read(&path).expect("read");
        let half = &whole[..whole.len() / 2];
        std::fs::write(&path, half).expect("truncate");

        assert_eq!(load::<Vec<u32>>(&path), Vec::<u32>::new());
        assert!(!path.exists());
        save(&path, &vec![1]).expect("save");
        assert_eq!(load::<Vec<u32>>(&path), [1]);
        assert_eq!(
            std::fs::read(path.with_extension(CORRUPT_SUFFIX)).expect("kept"),
            half
        );

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_failed_write_reports_itself_and_leaves_the_old_file_as_it_was() {
        let directory = temp_dir("write");
        let path = directory.join("list.json");
        save(&path, &vec![1, 2]).expect("save");

        std::fs::create_dir(path.with_extension(TEMP_SUFFIX)).expect("block the temporary file");
        assert!(save(&path, &vec![9]).is_err());
        assert_eq!(load::<Vec<u32>>(&path), [1, 2]);

        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_failed_rename_reports_itself_and_clears_the_temporary_file() {
        let directory = temp_dir("rename");
        let path = directory.join("list.json");
        std::fs::create_dir_all(path.join("occupied")).expect("block the target");

        assert!(save(&path, &vec![9]).is_err());
        assert!(path.join("occupied").exists());
        assert!(!path.with_extension(TEMP_SUFFIX).exists());

        let _ = std::fs::remove_dir_all(&directory);
    }
}
