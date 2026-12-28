//! One device-local sign-in slot. Only the worker holding the lock may use it.
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

#[cfg(target_os = "android")]
mod android;
#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

pub(crate) struct Vault {
    lock: File,
    #[cfg(target_os = "android")]
    directory: PathBuf,
}

// Keep the lock file: unlinking it would let two owners lock different inodes.
// Its length is a nonsecret tombstone, not a credential. If logout races a
// locked vault or the process dies mid-rotation, never restore its old value.
fn lock(directory: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(directory.join("app.cloudstorage.gui.session.lock"))?;
    anyhow::ensure!(file.metadata()?.is_file(), "Invalid sign-in lock");
    file.try_lock()?;
    Ok(file)
}

impl Vault {
    pub(crate) fn acquire() -> Result<Self> {
        let directory = Self::directory().map_err(|_| unavailable())?;
        let lock = lock(&directory).map_err(|_| {
            anyhow!("Cannot lock saved sign-in. Close other Cloud Storage windows and try again.")
        })?;
        Ok(Self {
            lock,
            #[cfg(target_os = "android")]
            directory,
        })
    }

    // Never let OS, D-Bus, JNI or decoding diagnostics escape to the caller.
    pub(crate) fn read(&self) -> Result<Option<String>> {
        if self.lock.metadata().map_err(|_| unavailable())?.len() != 0 {
            self.remove().map_err(|_| unavailable())?;
            return Ok(None);
        }
        self.load().map_err(|_| unavailable())
    }

    pub(crate) fn write(&self, value: &str) -> Result<()> {
        self.store(value.as_bytes()).map_err(|_| unavailable())?;
        mark(&self.lock, false)
    }

    pub(crate) fn clear(&self) -> Result<()> {
        // Even if the disk is full, still attempt to delete the credential.
        let invalidated = mark(&self.lock, true);
        self.remove().map_err(|_| unavailable())?;
        invalidated
    }
}

fn mark(file: &File, invalid: bool) -> Result<()> {
    file.set_len(u64::from(invalid))
        .and_then(|_| file.sync_all())
        .map_err(|_| unavailable())
}

fn unavailable() -> anyhow::Error {
    anyhow!("Secure storage is locked or unavailable on this device.")
}

#[cfg(not(any(
    windows,
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android"
)))]
impl Vault {
    fn directory() -> Result<PathBuf> {
        Err(unavailable())
    }
    fn load(&self) -> Result<Option<String>> {
        Err(unavailable())
    }
    fn store(&self, _: &[u8]) -> Result<()> {
        Err(unavailable())
    }
    fn remove(&self) -> Result<()> {
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_marker_survives_owner_exit_until_replacement_is_committed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        mark(&lock(dir.path())?, true)?;
        let reopened = lock(dir.path())?;
        assert_ne!(reopened.metadata()?.len(), 0);
        mark(&reopened, false)?;
        drop(reopened);
        assert_eq!(lock(dir.path())?.metadata()?.len(), 0);
        Ok(())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn session_slot_remains_exclusive_until_owner_exits() -> Result<()> {
        const PROBE: &str = "CLOUD_STORAGE_TEST_VAULT_LOCK_DIR";
        if let Some(directory) = std::env::var_os(PROBE) {
            let directory = Path::new(&directory);
            assert!(lock(directory).is_err());
            std::fs::write(directory.join("contended"), [])?;
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let first = lock(dir.path())?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("session_slot_remains_exclusive_until_owner_exits")
            .env(PROBE, dir.path())
            .status()?;
        assert!(status.success() && dir.path().join("contended").exists());
        drop(first);
        let _next = lock(dir.path())?;
        assert!(lock(dir.path()).is_err());
        Ok(())
    }
}
