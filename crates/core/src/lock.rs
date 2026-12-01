//! One refresh at a time: every refresh (CLI, desktop app, background job)
//! holds an OS-level exclusive lock on `refresh.lock` while it builds or
//! installs. The desktop app uses the same mechanism on `app.lock` to stay a
//! single instance.
//!
//! The lock is the OS's (`flock` on Unix, `LockFileEx` on Windows via
//! `File::try_lock`), so it is atomic and released automatically when the
//! holding process exits or crashes; no stale-PID guessing. The file itself
//! persists; while held it contains the holder's PID, for display only.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub struct RunLock {
    file: File,
    path: PathBuf,
}

impl RunLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                // Record who holds it (informational).
                file.set_len(0)?;
                file.rewind()?;
                writeln!(file, "{}", std::process::id())?;
                file.flush()?;
                Ok(Self {
                    file,
                    path: path.to_path_buf(),
                })
            }
            Err(TryLockError::WouldBlock) => {
                let who = read_pid(path).map(|p| format!(" (pid {p})")).unwrap_or_default();
                bail!("another refresh is already running{who} — apps are refreshed one at a time; wait for it to finish")
            }
            Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
        let _ = self.file.unlock();
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    let mut s = String::new();
    File::open(path).ok()?.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

/// Is the lock held right now? Returns the holder's PID when it can be read
/// (0 when held but unreadable, e.g. Windows denies reading a locked file).
/// Every refresh takes this lock, so this answers "is an app being built or
/// installed right now?".
pub fn holder(path: &Path) -> Option<u32> {
    let file = OpenOptions::new().read(true).write(true).open(path).ok()?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(TryLockError::WouldBlock) => Some(read_pid(path).unwrap_or(0)),
        Err(TryLockError::Error(_)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_and_released_on_drop() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("lock");
        let a = RunLock::acquire(&p).unwrap();
        let err = RunLock::acquire(&p).err().unwrap().to_string();
        assert!(err.contains("another refresh is already running"), "{err}");
        assert!(err.contains(&format!("pid {}", std::process::id())), "{err}");
        drop(a);
        assert!(RunLock::acquire(&p).is_ok());
    }

    #[test]
    fn holder_reports_only_a_held_lock() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("lock");
        assert_eq!(holder(&p), None, "no file");
        let lock = RunLock::acquire(&p).unwrap();
        assert_eq!(holder(&p), Some(std::process::id()));
        drop(lock);
        assert_eq!(holder(&p), None, "released");
        // A leftover file with someone's PID but no OS lock is not "held"
        // (e.g. after a crash, or a PID reused by another program).
        std::fs::write(&p, "1\n").unwrap();
        assert_eq!(holder(&p), None);
    }

    #[test]
    fn leftover_or_garbage_file_does_not_block() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("lock");
        std::fs::write(&p, "not a pid").unwrap();
        assert!(RunLock::acquire(&p).is_ok());
    }

    #[test]
    fn creates_missing_parent_dir() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("a/b/lock");
        assert!(RunLock::acquire(&p).is_ok());
    }

    /// Regression (CR-05/SEC-002): with the old create-then-write-PID scheme,
    /// a racer could read the empty file, treat it as stale and also "win".
    #[test]
    fn concurrent_acquirers_get_exactly_one_lock() {
        use std::sync::{Arc, Barrier};
        for _ in 0..50 {
            let t = tempfile::tempdir().unwrap();
            let p = Arc::new(t.path().join("lock"));
            let n = 8;
            let barrier = Arc::new(Barrier::new(n));
            let handles: Vec<_> = (0..n)
                .map(|_| {
                    let (p, b) = (p.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        // Hold briefly so every racer overlaps with the winner.
                        RunLock::acquire(&p).ok().map(|l| {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            drop(l);
                        })
                    })
                })
                .collect();
            let winners = handles.into_iter().filter_map(|h| h.join().unwrap()).count();
            assert_eq!(winners, 1);
        }
    }
}
