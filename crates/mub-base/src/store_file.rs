//! Safe reading and writing of the launcher's JSON stores (`accounts.json`, `profiles.json`, ...).
//!
//! The rule everything here follows: a file that could not be read is never written over. Each save
//! also keeps the previous readable version next to the file as `<name>.bak`.

use std::fs::File;
use std::path::{Path, PathBuf};

use chrono::Utc;
use fs2::FileExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::Result;
use crate::fs_util::{atomic_write_bytes, atomic_write_json};

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Where [`save`] keeps the previous version of `path`.
pub fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".bak")
}

/// Exclusive lock (across threads and processes) for a read-modify-write of one store file.
/// Released on drop. Taking it twice in one thread deadlocks.
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        let lock_path = sibling(path, ".lock");
        if let Some(dir) = lock_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        FileExt::lock_exclusive(&file)?;
        Ok(Self(file))
    }
}

/// Load a store. Only a file that does not exist counts as empty; anything else is an error.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(raw) => Ok(serde_json::from_slice(&raw)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Atomically replace a store, first keeping its current contents as a backup if they are readable.
pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Ok(old) = std::fs::read(path)
        && serde_json::from_slice::<serde::de::IgnoredAny>(&old).is_ok()
        && let Err(e) = atomic_write_bytes(&backup_path(path), &old)
    {
        tracing::warn!(error = %e, path = %path.display(), "Failed writing store backup");
    }
    atomic_write_json(path, value)
}

/// Lock a store file, load the current contents, apply `change`, and save atomically.
/// Nothing is written if the file cannot be read.
pub fn update<T: DeserializeOwned + Default + Serialize, R>(
    path: &Path,
    change: impl FnOnce(&mut T) -> R,
) -> Result<(T, R)> {
    let _lock = FileLock::acquire(path)?;
    let mut store = load::<T>(path)?;
    let out = change(&mut store);
    save(path, &store)?;
    Ok((store, out))
}

/// Result of [`load_or_recover`].
#[derive(Debug)]
pub struct Recovered<T> {
    pub value: T,
    /// `false` when the file could not be read or restored: `value` is then only a placeholder and
    /// must not be saved.
    pub can_save: bool,
    /// What went wrong, for the user. `None` when the file loaded normally.
    pub problem: Option<String>,
}

/// Load a store for a program that has to start either way. A damaged file is set aside and the
/// backup restored; if that is not possible the file is left alone and saving is refused.
pub fn load_or_recover<T: DeserializeOwned + Default>(path: &Path) -> Recovered<T> {
    let error = match load::<T>(path) {
        Ok(value) => {
            return Recovered {
                value,
                can_save: true,
                problem: None,
            };
        }
        Err(e) => e,
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Only restore over a file we did read: an I/O error may be temporary, and the file fine.
    if let Ok(damaged) = std::fs::read(path)
        && let Ok(raw) = std::fs::read(backup_path(path))
        && let Ok(value) = serde_json::from_slice::<T>(&raw)
    {
        let aside = sibling(
            path,
            &format!(".damaged-{}", Utc::now().format("%Y%m%d-%H%M%S%3f")),
        );
        if atomic_write_bytes(&aside, &damaged).is_ok() && atomic_write_bytes(path, &raw).is_ok() {
            return Recovered {
                value,
                can_save: true,
                problem: Some(format!(
                    "{name} was damaged ({error}). Restored the previous version; the damaged file is kept as {}. The latest change may be missing.",
                    aside.file_name().unwrap_or_default().to_string_lossy()
                )),
            };
        }
    }
    Recovered {
        value: T::default(),
        can_save: false,
        problem: Some(format!(
            "Could not read {} ({error}). It is left untouched, and changes to it are not saved until it is readable again.",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mub-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("store.json");
        (dir, file)
    }

    #[test]
    fn save_keeps_the_previous_version_but_never_a_damaged_one() {
        let (dir, file) = temp_file();
        save(&file, &vec![1]).unwrap();
        assert!(!backup_path(&file).exists());
        save(&file, &vec![1, 2]).unwrap();
        assert_eq!(load::<Vec<i32>>(&backup_path(&file)).unwrap(), [1]);

        std::fs::write(&file, "[1, 2").unwrap();
        save(&file, &vec![3]).unwrap();
        assert_eq!(load::<Vec<i32>>(&backup_path(&file)).unwrap(), [1]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_missing_file_loads_as_empty() {
        let (dir, file) = temp_file();
        assert!(load::<Vec<i32>>(&file).unwrap().is_empty());
        for damaged in ["", "[1", "{}"] {
            std::fs::write(&file, damaged).unwrap();
            assert!(load::<Vec<i32>>(&file).is_err(), "{damaged:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_file_is_set_aside_and_backup_restored() {
        let (dir, file) = temp_file();
        save(&file, &vec![1, 2]).unwrap();
        save(&file, &vec![1, 2, 3]).unwrap();
        std::fs::write(&file, "[1, 2, 3").unwrap();

        let got = load_or_recover::<Vec<i32>>(&file);
        assert_eq!(got.value, [1, 2]);
        assert!(got.can_save && got.problem.is_some());
        assert_eq!(load::<Vec<i32>>(&file).unwrap(), [1, 2]);
        let aside = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().contains(".damaged-"))
            .expect("damaged file kept");
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "[1, 2, 3");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn without_a_backup_the_damaged_file_stays_and_saving_is_refused() {
        let (dir, file) = temp_file();
        std::fs::write(&file, "[1, 2").unwrap();
        let got = load_or_recover::<Vec<i32>>(&file);
        assert!(got.value.is_empty() && !got.can_save && got.problem.is_some());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[1, 2");
        let _ = std::fs::remove_dir_all(dir);
    }
}
