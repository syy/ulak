//! Local per-workspace locks; not a claim on the remote workspace (its manifest UUID is).

use std::fs::{File, OpenOptions};
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::ui;

pub struct WorkspaceLock {
    file: File,
}

pub struct ServiceLock {
    file: File,
}

impl ServiceLock {
    pub fn try_acquire() -> Result<Option<ServiceLock>> {
        let dir = crate::invocation::state_dir_required()?.join("service");
        crate::invocation::private_dir(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join("instance.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot create service lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ServiceLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }
}

impl Drop for ServiceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl WorkspaceLock {
    pub fn acquire(path_hash: &str) -> Result<WorkspaceLock> {
        let path = lock_path(path_hash)?;
        let file = File::create(&path)
            .with_context(|| format!("cannot create lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                ui::info(
                    "another Ulak process is working on this workspace — waiting for it to finish",
                );
                file.lock()
                    .with_context(|| format!("cannot wait on lock {}", path.display()))?;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
        Ok(WorkspaceLock { file })
    }

    // The service's only door: it never queues behind a person, it skips the tick.
    pub fn try_acquire(path_hash: &str) -> Result<Option<WorkspaceLock>> {
        let path = lock_path(path_hash)?;
        let file = File::create(&path)
            .with_context(|| format!("cannot create lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(WorkspaceLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn lock_path(path_hash: &str) -> Result<PathBuf> {
    // Via the one state root: a different XDG_STATE_HOME must not yield a different lock.
    let dir = crate::invocation::state_dir_required()?.join("locks");
    crate::invocation::private_dir(&dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir.join(format!("{path_hash}.lock")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_holder_waits_until_release() {
        let hash = format!("test-{}", std::process::id());
        let first = WorkspaceLock::acquire(&hash).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let h2 = hash.clone();
        let t = std::thread::spawn(move || {
            let _second = WorkspaceLock::acquire(&h2).unwrap();
            tx.send(()).unwrap();
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "second lock acquired while first was held"
        );
        drop(first);
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(),
            "second lock never acquired after release"
        );
        t.join().unwrap();
    }

    #[test]
    fn the_service_door_never_waits() {
        let hash = format!("try-{}", std::process::id());
        let held = WorkspaceLock::acquire(&hash).unwrap();

        let started = std::time::Instant::now();
        assert!(
            WorkspaceLock::try_acquire(&hash).unwrap().is_none(),
            "try_acquire must refuse a held lock"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "try_acquire waited {:?} — it must not wait at all",
            started.elapsed()
        );

        drop(held);
        assert!(
            WorkspaceLock::try_acquire(&hash).unwrap().is_some(),
            "a free lock must be taken"
        );
    }

    #[test]
    fn only_one_service_can_own_the_machine() {
        let first = ServiceLock::try_acquire()
            .unwrap()
            .expect("the first service must take the machine");
        assert!(
            ServiceLock::try_acquire().unwrap().is_none(),
            "a second service must leave while the first one is alive"
        );
        drop(first);
        assert!(
            ServiceLock::try_acquire().unwrap().is_some(),
            "the OS lock must become available when the service exits"
        );
    }
}
